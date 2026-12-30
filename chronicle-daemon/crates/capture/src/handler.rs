//! Frame handler bridging ScreenCaptureKit callbacks to the exclusion gate.
//!
//! `CaptureOutputHandler` is an Objective-C class (defined via `define_class!`)
//! that conforms to the `SCStreamOutput` protocol. Each callback extracts frame
//! metadata, wraps the raw sample buffer into a `CapturedFrame`, and queues it
//! for the gate thread with `try_send`, so the SCK callback thread never
//! blocks. The gate thread forwards safe frames to the frame channel.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::time::{SystemTime, UNIX_EPOCH};

use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, Message, define_class};
use objc2_core_media::{CMClock, CMSampleBuffer, CMSyncConvertTime, CMTimeFlags};
use objc2_screen_capture_kit::{SCStream, SCStreamOutput, SCStreamOutputType};

use crate::exclusion::{FrameTime, HostNs, StreamId, host_ns};
use crate::pixel_buffer;
use crate::{CapturedFrame, SendableSampleBuffer};

/// Frames one stream may have waiting for the gate (design section 1.5).
pub(crate) const GATE_SLOTS_PER_STREAM: usize = 2;

/// One frame waiting for the gate. It holds its stream's slot until the gate
/// forwards or drops it.
pub(crate) struct GateItem<T> {
    pub frame: T,
    pub stream_id: StreamId,
    pub display_id: u32,
    /// `None` when the frame's time couldn't be put on the host clock.
    pub host_ns: Option<HostNs>,
    /// When the handler stamped the frame.
    pub at: FrameTime,
    pub slot: Arc<AtomicUsize>,
}

impl<T> GateItem<T> {
    pub(crate) fn release(&self) {
        Self::release_slot(&self.slot);
    }

    /// Free one of a stream's slots, once its frame is forwarded or dropped.
    pub(crate) fn release_slot(slot: &AtomicUsize) {
        slot.fetch_sub(1, Ordering::AcqRel);
    }
}

/// One stream's way into the gate queue, with its slot count.
pub(crate) struct GateSender<T> {
    tx: SyncSender<GateItem<T>>,
    stream_id: StreamId,
    display_id: u32,
    slot: Arc<AtomicUsize>,
}

impl<T> GateSender<T> {
    pub(crate) fn new(tx: SyncSender<GateItem<T>>, stream_id: StreamId, display_id: u32) -> Self {
        Self {
            tx,
            stream_id,
            display_id,
            slot: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.slot.load(Ordering::Acquire)
    }
}

/// Queue one frame for the gate, never blocking. A frame whose stream already
/// has its slots taken, or that the queue refuses, is dropped and counted.
pub(crate) fn queue_frame<T>(
    gate: &GateSender<T>,
    frame: T,
    host_ns: Option<HostNs>,
    at: FrameTime,
    dropped: &AtomicU64,
    drops: &crate::CaptureDropCounters,
) -> bool {
    let refuse = || {
        dropped.fetch_add(1, Ordering::Relaxed);
        drops.gate_queue_full.fetch_add(1, Ordering::Relaxed);
        false
    };
    if gate.slot.fetch_add(1, Ordering::AcqRel) >= GATE_SLOTS_PER_STREAM {
        gate.slot.fetch_sub(1, Ordering::AcqRel);
        return refuse();
    }
    let item = GateItem {
        frame,
        stream_id: gate.stream_id,
        display_id: gate.display_id,
        host_ns,
        at,
        slot: Arc::clone(&gate.slot),
    };
    match gate.tx.try_send(item) {
        Ok(()) => true,
        Err(TrySendError::Full(item) | TrySendError::Disconnected(item)) => {
            item.release();
            refuse()
        }
    }
}

/// The frame's presentation time on the host clock. SCK stamps frames on the
/// stream's synchronization clock, which spike S2 found is the host clock, but
/// the conversion holds either way.
fn frame_host_ns(stream: &SCStream, sample_buffer: &CMSampleBuffer) -> Option<HostNs> {
    // SAFETY: both objects are live for this callback, and the clock getters
    // return retained objects or null.
    unsafe {
        let pts = sample_buffer.presentation_time_stamp();
        let clock = stream.synchronizationClock()?;
        let host = CMClock::host_time_clock();
        let t = CMSyncConvertTime(pts, &clock, &host);
        host_ns(t.flags.contains(CMTimeFlags::Valid), t.value, t.timescale)
    }
}

/// Ivars for the `CaptureOutputHandler` ObjC class.
pub(crate) struct CaptureOutputHandlerIvars {
    gate: GateSender<CapturedFrame>,
    display_id: u32,
    scale_factor: f64,
    frames_dropped: Arc<AtomicU64>,
    /// Every screen buffer for this display, imageless ones included. The
    /// engine hands it out on its probe's `display_buffers`.
    buffers: Arc<AtomicU64>,
    /// Process-lifetime drop counters, shared across every engine the daemon
    /// builds. Distinct from `frames_dropped`, which stays per-engine because
    /// `CaptureStats` reports it over IPC.
    drop_counters: Arc<crate::CaptureDropCounters>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements. We don't implement Drop.
    #[unsafe(super(NSObject))]
    #[ivars = CaptureOutputHandlerIvars]
    pub(crate) struct CaptureOutputHandler;

    // SAFETY: NSObjectProtocol has no extra requirements.
    unsafe impl NSObjectProtocol for CaptureOutputHandler {}

    // SAFETY: We implement the optional SCStreamOutput callback method. The
    // method signature matches the protocol definition. We only read from the
    // sample buffer and never store references to ObjC objects past the callback.
    unsafe impl SCStreamOutput for CaptureOutputHandler {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn stream_did_output_sample_buffer_of_type(
            &self,
            stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            r#type: SCStreamOutputType,
        ) {
            if r#type != SCStreamOutputType::Screen {
                return;
            }

            let ivars = self.ivars();
            ivars.buffers.fetch_add(1, Ordering::Relaxed);

            // SCK sends one buffer per frame interval. Imageless buffers are
            // steady state, and almost all have status Idle: the screen didn't
            // change. One with status Stopped was seen just before a -3815.
            // Skip them so the pipeline doesn't log an encode error and bump
            // frames_failed (CHR-60).
            let Some(px_buf) = pixel_buffer::get_image_buffer(sample_buffer) else {
                return;
            };
            let width = pixel_buffer::width(px_buf) as u32;
            let height = pixel_buffer::height(px_buf) as u32;

            // Retain the sample buffer so it lives beyond this callback.
            let retained: Retained<CMSampleBuffer> = sample_buffer.retain();

            // i64 to match chronicle-storage's timestamp convention (SQLite INTEGER).
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            let at = FrameTime {
                wall_ms: timestamp,
                uptime: std::time::Instant::now(),
            };

            let frame = CapturedFrame {
                sample_buffer: SendableSampleBuffer(retained),
                display_id: ivars.display_id,
                timestamp,
                width,
                height,
                scale_factor: ivars.scale_factor,
            };

            // No logger here: pipeline.md flags this delivery thread as
            // latency-sensitive, and the drop reporter logs off-thread instead.
            // The queueing lives in `queue_frame` so a test can drive it.
            queue_frame(
                &ivars.gate,
                frame,
                frame_host_ns(stream, sample_buffer),
                at,
                &ivars.frames_dropped,
                &ivars.drop_counters,
            );
        }
    }
);

impl CaptureOutputHandler {
    /// Create a new handler for a specific display.
    ///
    /// * `gate`            -- this stream's way into the exclusion gate queue
    /// * `display_id`      -- macOS CGDirectDisplayID
    /// * `scale_factor`    -- retina scale (1.0 or 2.0)
    /// * `frames_dropped`  -- shared counter incremented when the gate queue
    ///   refuses a frame
    /// * `drop_counters`   -- process-lifetime counters read by the daemon's
    ///   drop reporter, which does all the logging for these drops
    /// * `buffers`         -- per-display count of every screen buffer
    pub(crate) fn new(
        gate: GateSender<CapturedFrame>,
        display_id: u32,
        scale_factor: f64,
        frames_dropped: Arc<AtomicU64>,
        drop_counters: Arc<crate::CaptureDropCounters>,
        buffers: Arc<AtomicU64>,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(CaptureOutputHandlerIvars {
            gate,
            display_id,
            scale_factor,
            frames_dropped,
            buffers,
            drop_counters,
        });
        unsafe { objc2::msg_send![super(this), init] }
    }

    /// Build the handler for one display, taking the drop counters from the
    /// config.
    ///
    /// The `Arc::clone` of `config.drop_counters` lives here rather than at
    /// the `engine.rs` call site so a plain unit test can reach it: that call
    /// site sits past `SCShareableContent`, which needs Screen Recording TCC,
    /// so everything downstream of it is `#[ignore]`d. A one-token slip there
    /// — `Arc::clone` to `Arc::new` — used to pass the entire suite.
    pub(crate) fn for_display(
        config: &crate::CaptureConfig<'_>,
        gate: GateSender<CapturedFrame>,
        display_id: u32,
        scale_factor: f64,
        frames_dropped: Arc<AtomicU64>,
        buffers: Arc<AtomicU64>,
    ) -> Retained<Self> {
        Self::new(
            gate,
            display_id,
            scale_factor,
            frames_dropped,
            Arc::clone(&config.drop_counters),
            buffers,
        )
    }

    /// Get a reference suitable for passing to `SCStream::addStreamOutput`.
    pub(crate) fn as_protocol_object(&self) -> &ProtocolObject<dyn SCStreamOutput> {
        ProtocolObject::from_ref(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handler_class_registers_with_runtime() {
        // Verifies that the ObjC class created by define_class! is valid
        // and can be instantiated.
        let (tx, _rx) = std::sync::mpsc::sync_channel(4);
        let tx = GateSender::new(tx, 1, 1);
        let frames_dropped = Arc::new(AtomicU64::new(0));

        let handler = CaptureOutputHandler::new(
            tx,
            1,   // display_id
            2.0, // scale_factor
            frames_dropped,
            Arc::new(crate::CaptureDropCounters::default()),
            Arc::new(AtomicU64::new(0)),
        );

        // The handler should be usable as an SCStreamOutput protocol object.
        let _protocol_obj = handler.as_protocol_object();
    }

    #[test]
    fn handler_writes_into_the_counters_it_was_given() {
        // A handler wired to its own fresh set compiles cleanly and counts
        // where the reporter never looks — assert it shares the caller's.
        let (tx, _rx) = std::sync::mpsc::sync_channel(4);
        let tx = GateSender::new(tx, 1, 1);
        let drops = Arc::new(crate::CaptureDropCounters::default());
        let handler = CaptureOutputHandler::new(
            tx,
            42,
            2.0,
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&drops),
            Arc::new(AtomicU64::new(0)),
        );

        assert!(Arc::ptr_eq(&drops, &handler.ivars().drop_counters));
    }

    #[test]
    fn for_display_takes_the_counters_from_the_config() {
        // Covers the hop that engine.rs used to own, where a fresh set
        // instead of a clone passed the whole workspace suite.
        let (tx, _rx) = std::sync::mpsc::sync_channel(4);
        let tx = GateSender::new(tx, 1, 1);
        let config = crate::CaptureConfig::default();
        let handler = CaptureOutputHandler::for_display(
            &config,
            tx,
            7,
            1.0,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        );

        assert!(
            Arc::ptr_eq(&config.drop_counters, &handler.ivars().drop_counters),
            "handler must share the config's counters, not a fresh set"
        );
    }

    #[test]
    fn for_display_counts_into_the_engine_counter() {
        // The mutation this pins: `new` storing a fresh counter instead of
        // the one passed in. The handler would then count where the engine
        // probe never looks.
        let (tx, _rx) = std::sync::mpsc::sync_channel(4);
        let tx = GateSender::new(tx, 1, 1);
        let buffers = Arc::new(AtomicU64::new(0));
        let handler = CaptureOutputHandler::for_display(
            &crate::CaptureConfig::default(),
            tx,
            7,
            1.0,
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&buffers),
        );
        assert!(Arc::ptr_eq(&buffers, &handler.ivars().buffers));
    }

    #[test]
    fn handler_ivars_are_accessible() {
        let (tx, _rx) = std::sync::mpsc::sync_channel(4);
        let tx = GateSender::new(tx, 1, 1);
        let frames_dropped = Arc::new(AtomicU64::new(0));

        let handler = CaptureOutputHandler::new(
            tx,
            42,
            2.0,
            Arc::clone(&frames_dropped),
            Arc::new(crate::CaptureDropCounters::default()),
            Arc::new(AtomicU64::new(0)),
        );

        let ivars = handler.ivars();
        assert_eq!(ivars.display_id, 42);
        assert!((ivars.scale_factor - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn queue_frame_only_queues_and_counts() {
        let (tx, rx) = std::sync::mpsc::sync_channel(8);
        let gate = GateSender::new(tx, 7, 3);
        let drops = crate::CaptureDropCounters::default();
        let dropped = AtomicU64::new(0);
        assert!(queue_frame(
            &gate,
            1u8,
            Some(42),
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops
        ));
        assert!(queue_frame(
            &gate,
            2u8,
            None,
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops
        ));
        assert!(!queue_frame(
            &gate,
            3u8,
            Some(43),
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops
        ));
        assert_eq!(drops.snapshot().gate_queue_full, 1);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert_eq!(drops.snapshot().full, 0);
        let first = rx.try_recv().unwrap();
        assert_eq!(
            (
                first.frame,
                first.stream_id,
                first.display_id,
                first.host_ns
            ),
            (1, 7, 3, Some(42))
        );
        let second = rx.try_recv().unwrap();
        assert_eq!((second.frame, second.host_ns), (2, None));
        assert!(rx.try_recv().is_err());
    }
}
