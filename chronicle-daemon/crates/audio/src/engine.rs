//! AudioPipeline — encoding pipeline for audio capture.
//!
//! Spawns an encoding thread and delivers completed Opus segments over an
//! mpsc channel. System audio arrives through an ObjC handler the caller
//! registers on an externally managed ScreenCaptureKit stream; the
//! microphone arrives through a dedicated `AVAudioEngine` capture path that
//! the pipeline owns and toggles via [`set_microphone_enabled`]. The
//! pipeline does not manage SCStream lifecycle.
//!
//! [`set_microphone_enabled`]: AudioPipeline::set_microphone_enabled

use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_screen_capture_kit::SCStreamOutput;

use crate::accumulator::SegmentAccumulator;
use crate::device::{DefaultInput, default_input};
use crate::handler::{AudioMessage, AudioOutputHandler};
use crate::microphone::MicrophoneCapture;
use crate::{AudioConfig, AudioDropCounters, AudioError, AudioSource, CompletedSegment, Result};

/// Outcome of a microphone toggle. The microphone is a soft feature — a
/// failure never breaks the encoding pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicToggleOutcome {
    Enabled,
    Disabled,
    /// No input device is connected, so nothing was built.
    NoDevice,
    Failed {
        reason: String,
    },
}

/// The microphone calls the pipeline makes, so tests can use a fake.
trait MicPath {
    fn start(&self) -> Result<()>;
    fn stop(&self) -> Result<()>;
    fn is_running(&self) -> bool;
    #[cfg(test)]
    fn counters(&self) -> &Arc<AudioDropCounters>;
}

impl MicPath for MicrophoneCapture {
    fn start(&self) -> Result<()> {
        MicrophoneCapture::start(self)
    }

    fn stop(&self) -> Result<()> {
        MicrophoneCapture::stop(self)
    }

    fn is_running(&self) -> bool {
        MicrophoneCapture::is_running(self)
    }

    #[cfg(test)]
    fn counters(&self) -> &Arc<AudioDropCounters> {
        MicrophoneCapture::counters(self)
    }
}

type MicSlot = Option<Box<dyn MicPath>>;

/// Builds a microphone path from an encoding-channel sender and the shared
/// drop counters. Production uses `MicrophoneCapture::new`.
type MicFactory =
    Box<dyn Fn(mpsc::SyncSender<AudioMessage>, Arc<AudioDropCounters>) -> Result<Box<dyn MicPath>>>;

/// Reads the default input device. Production uses `default_input`.
type InputRead = Box<dyn Fn() -> DefaultInput>;

/// Audio encoding pipeline.
///
/// Owns the ObjC handler, dispatch queue, microphone capture path, and
/// encoding thread. External callers register the handler on an `SCStream`
/// via a borrowed [`AudioHandlerToken`] obtained from [`token()`](Self::token).
/// The encoding thread converts raw PCM into Opus segments and sends them
/// over a channel.
///
/// The encoding channel has up to three senders — the ObjC handler (system
/// audio), the [`MicrophoneCapture`] tap while one is built, and `flush_tx`.
/// Calling `stop()` drops all three, which closes the channel and lets the
/// encoding thread flush and exit. The borrow checker prevents `stop()` from
/// being called while an `AudioHandlerToken` is outstanding.
pub struct AudioPipeline {
    handler: Option<Retained<AudioOutputHandler>>,
    queue: Retained<DispatchQueue>,
    encoding_thread: Option<JoinHandle<()>>,
    /// Empty until the first enable builds it, and again after
    /// [`drop_microphone`](Self::drop_microphone) or an enable that didn't start
    /// it. No method may lock it while it already holds a guard.
    microphone: Mutex<MicSlot>,
    mic_factory: MicFactory,
    input_read: InputRead,
    /// A clone of the encoding-channel sender, kept so the pipeline can
    /// send flush messages. `None` after `stop()`.
    flush_tx: Option<mpsc::SyncSender<AudioMessage>>,
    /// Buffers the SCK audio handler and the microphone tap discarded.
    /// Created here and never rebuilt, so the counts are monotonic for the
    /// life of the process.
    drop_counters: Arc<AudioDropCounters>,
}

/// Borrow-based handle for registering audio output on an `SCStream`.
///
/// Carries the handler, dispatch queue, and audio settings needed by
/// `chronicle-capture::CaptureEngine::start`. The token borrows from
/// `AudioPipeline`, so the pipeline cannot be mutably accessed (including
/// `stop()`) while a token is outstanding. The borrow checker enforces
/// handler-outlives-streams as a compile-time invariant.
pub struct AudioHandlerToken<'p> {
    handler: &'p Retained<AudioOutputHandler>,
    queue: &'p Retained<DispatchQueue>,
    pub sample_rate: u32,
    pub channel_count: u32,
}

impl<'p> AudioHandlerToken<'p> {
    /// Protocol-erased clone of the handler, suitable for
    /// `addStreamOutput_type_sampleHandlerQueue_error`.
    pub fn handler_clone(&self) -> Retained<ProtocolObject<dyn SCStreamOutput>> {
        ProtocolObject::from_retained(self.handler.clone())
    }

    /// Borrow of the dispatch queue shared with `SCStream`.
    pub fn queue(&self) -> &Retained<DispatchQueue> {
        self.queue
    }
}

impl AudioPipeline {
    /// Shared handle to the real-time drop counters.
    ///
    /// Cloneable so the daemon's reporter can keep reading after the pipeline
    /// is stopped and dropped — the final shutdown report depends on that.
    pub fn drop_counters(&self) -> Arc<AudioDropCounters> {
        Arc::clone(&self.drop_counters)
    }

    /// Create a new audio pipeline.
    ///
    /// Spawns the encoding thread immediately. Returns the pipeline and
    /// a receiver for completed Opus segments. The caller obtains a
    /// borrow-based `AudioHandlerToken` via `token()` and passes it to
    /// `chronicle-capture::CaptureEngine::start` for SCStream registration.
    pub fn create(config: AudioConfig) -> Result<(Self, mpsc::Receiver<CompletedSegment>)> {
        let mic_factory: MicFactory =
            Box::new(|tx, counters| Ok(Box::new(MicrophoneCapture::new(tx, counters)?)));
        Self::create_with_mic(config, mic_factory, Box::new(default_input))
    }

    fn create_with_mic(
        config: AudioConfig,
        mic_factory: MicFactory,
        input_read: InputRead,
    ) -> Result<(Self, mpsc::Receiver<CompletedSegment>)> {
        let (segment_tx, segment_rx) = mpsc::channel::<CompletedSegment>();
        let (buffer_tx, buffer_rx) = mpsc::sync_channel::<AudioMessage>(64);

        let encoding_thread = spawn_encoding_thread(buffer_rx, segment_tx, config);

        let drop_counters = Arc::new(AudioDropCounters::default());

        // Clone one sender for the handler and keep the original as
        // `flush_tx`. The microphone tap gets its clone when it is built.
        let handler = AudioOutputHandler::new(buffer_tx.clone(), Arc::clone(&drop_counters));

        // DispatchQueue::new returns dispatch2::Queue, .into() converts to
        // Retained<DispatchQueue> for objc2 interop.
        let queue: Retained<DispatchQueue> =
            DispatchQueue::new("com.chronicle.audio.samples", None).into();

        let pipeline = Self {
            handler: Some(handler),
            queue,
            encoding_thread: Some(encoding_thread),
            microphone: Mutex::new(None),
            mic_factory,
            input_read,
            flush_tx: Some(buffer_tx),
            drop_counters,
        };

        Ok((pipeline, segment_rx))
    }

    /// Borrow a token bundle for SCStream registration.
    ///
    /// Returns `None` after `stop()`. While the returned token is alive,
    /// `stop()` cannot be called — the borrow checker prevents it.
    pub fn token(&self, sample_rate: u32, channel_count: u32) -> Option<AudioHandlerToken<'_>> {
        let handler = self.handler.as_ref()?;
        Some(AudioHandlerToken {
            handler,
            queue: &self.queue,
            sample_rate,
            channel_count,
        })
    }

    /// Toggle microphone capture. Takes `&self` (not `&mut self`): a running
    /// `CaptureEngine` holds an `AudioHandlerToken` that immutably borrows this
    /// pipeline for its whole life, so a `&mut self` method would not compile.
    /// An enable on a stopped mic returns early if there is no input device.
    /// Otherwise it builds the engine if the slot is empty. The build reads the
    /// input node, the call TCC checks.
    pub fn set_microphone_enabled(&self, enabled: bool) -> MicToggleOutcome {
        let mut slot = self.mic_slot();
        // Idempotent — single fact: the engine is running or it is not.
        let running = slot.as_deref().filter(|mic| mic.is_running());
        match (enabled, running) {
            (true, Some(_)) => MicToggleOutcome::Enabled,
            (true, None) => self.start_mic(&mut slot),
            (false, Some(mic)) => self.stop_mic(mic),
            (false, None) => MicToggleOutcome::Disabled,
        }
    }

    /// Start the microphone, building it if `slot` is empty. Anything but a
    /// successful start leaves `slot` empty, so the next enable builds again.
    fn start_mic(&self, slot: &mut MicSlot) -> MicToggleOutcome {
        // A kept engine can have stopped by itself, with its last partial
        // segment still open. That segment belongs to the earlier run.
        if slot.is_some()
            && let Err(reason) = self.flush_mic_segment()
        {
            *slot = None;
            return MicToggleOutcome::Failed { reason };
        }
        match (self.input_read)() {
            DefaultInput::Absent => {
                *slot = None;
                return MicToggleOutcome::NoDevice;
            }
            DefaultInput::Unreadable { status, size } => {
                log::warn!(
                    "default input device read failed (OSStatus {status}, {size} bytes); \
                     starting the microphone anyway"
                );
            }
            DefaultInput::Present(_) => {}
        }
        let started = self
            .fill_mic_slot(slot)
            .and_then(|mic| mic.start().map_err(|e| e.to_string()));
        match started {
            Ok(()) => MicToggleOutcome::Enabled,
            Err(reason) => {
                *slot = None;
                MicToggleOutcome::Failed { reason }
            }
        }
    }

    /// Stop the microphone, then drop its engine under the same lock, so the
    /// next enable builds a new one (design §1.1). Returns the stop's outcome.
    pub fn drop_microphone(&self) -> MicToggleOutcome {
        let mut slot = self.mic_slot();
        let outcome = match slot.as_deref() {
            Some(mic) => self.stop_mic(mic),
            None => MicToggleOutcome::Disabled,
        };
        *slot = None;
        outcome
    }

    /// Stop `mic` and finalize its partial segment.
    fn stop_mic(&self, mic: &dyn MicPath) -> MicToggleOutcome {
        let stopped = mic
            .stop()
            .map_err(|e| e.to_string())
            .and_then(|()| self.flush_mic_segment());
        match stopped {
            Ok(()) => MicToggleOutcome::Disabled,
            Err(reason) => MicToggleOutcome::Failed { reason },
        }
    }

    /// Finalize the partial mic segment, so the next run does not produce one
    /// segment spanning the off-period.
    ///
    /// Blocking send — `FlushMic` is a control message that must not be dropped
    /// under backpressure. A send error means the encoding channel is closed,
    /// which is a genuine failure. `Ok` no-op after `stop()`.
    fn flush_mic_segment(&self) -> std::result::Result<(), String> {
        let Some(tx) = &self.flush_tx else {
            return Ok(());
        };
        tx.send(AudioMessage::FlushMic)
            .map_err(|e| format!("failed to finalize microphone segment: {e}"))
    }

    fn mic_slot(&self) -> MutexGuard<'_, MicSlot> {
        self.microphone
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Build the microphone path into `slot` if it is empty, and return it.
    /// Fails after `stop()`, when no encoding-channel sender is left to hand it.
    fn fill_mic_slot<'s>(
        &self,
        slot: &'s mut MicSlot,
    ) -> std::result::Result<&'s dyn MicPath, String> {
        let mic = match slot.take() {
            Some(mic) => mic,
            None => {
                let tx = self
                    .flush_tx
                    .as_ref()
                    .ok_or_else(|| "audio pipeline is stopped".to_string())?
                    .clone();
                (self.mic_factory)(tx, Arc::clone(&self.drop_counters))
                    .map_err(|e| e.to_string())?
            }
        };
        Ok(&**slot.insert(mic))
    }

    /// Finalize the system accumulator's partial segment now. Sent when capture
    /// stops (system sleep, a screen lock, an IPC pause or a stream stop) so a
    /// later restart does not
    /// produce one segment spanning the off-period. Symmetric with
    /// `flush_mic_segment`.
    ///
    /// Blocking send — `FlushSystem` is a control message that must not be
    /// dropped under backpressure. A send error means the encoding channel is
    /// closed, which is a genuine failure. `Ok` no-op after `stop()`.
    pub fn flush_system_segment(&self) -> Result<()> {
        if let Some(tx) = &self.flush_tx {
            tx.send(AudioMessage::FlushSystem).map_err(|_| {
                AudioError::EncodingChannelClosed("failed to flush system segment".into())
            })?;
        }
        Ok(())
    }

    /// Stop the encoding pipeline.
    ///
    /// Stops the microphone first so the OS releases it synchronously, then
    /// drops every encoding-channel sender — the microphone tap, `flush_tx`,
    /// and the handler — so the encoding thread's `recv()` returns `Err`,
    /// which triggers a flush of any remaining samples. Blocks until the
    /// encoding thread exits.
    ///
    /// While an [`AudioHandlerToken`] is outstanding, this method cannot be
    /// called; the borrow checker enforces it.
    pub fn stop(&mut self) -> Result<()> {
        // Stop the microphone engine so the OS microphone is released
        // synchronously. Best-effort — a stop error must not block shutdown.
        let slot = self
            .microphone
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(mic) = slot.as_ref() {
            let _ = mic.stop();
        }

        // Drop every encoding-channel sender so the encoding thread can exit.
        // If any sender survived, `recv()` would never return `Err`.
        *slot = None;
        self.flush_tx = None;
        self.handler = None;

        if let Some(thread) = self.encoding_thread.take() {
            thread
                .join()
                .map_err(|_| AudioError::Encoding("encoding thread panicked".into()))?;
        }

        Ok(())
    }
}

impl Drop for AudioPipeline {
    fn drop(&mut self) {
        if self.handler.is_some() || self.encoding_thread.is_some() {
            log::warn!("AudioPipeline dropped without calling stop() — stopping now");
            if let Err(e) = self.stop() {
                log::error!("AudioPipeline::stop() failed in drop: {e}");
            }
        }
    }
}

/// Spawn the encoding thread that reads AudioMessages and dispatches
/// them to the appropriate SegmentAccumulator.
fn spawn_encoding_thread(
    buffer_rx: mpsc::Receiver<AudioMessage>,
    segment_tx: mpsc::Sender<CompletedSegment>,
    config: AudioConfig,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("audio-encoder".into())
        .spawn(move || {
            run_encoding_loop(buffer_rx, segment_tx, &config);
        })
        .expect("failed to spawn audio encoding thread")
}

/// The encoding loop. Reads messages, dispatches buffers to accumulators,
/// handles flush requests, and flushes on shutdown.
fn run_encoding_loop(
    buffer_rx: mpsc::Receiver<AudioMessage>,
    segment_tx: mpsc::Sender<CompletedSegment>,
    config: &AudioConfig,
) {
    let mut mic_acc = SegmentAccumulator::new(
        AudioSource::Microphone,
        crate::SAMPLE_RATE,
        config.segment_duration_secs,
        config.bitrate,
        opus::Application::Voip, // Speech-optimized for mic
        &config.output_dir,
        segment_tx.clone(),
    );

    let mut sys_acc = SegmentAccumulator::new(
        AudioSource::System,
        crate::SAMPLE_RATE,
        config.segment_duration_secs,
        config.bitrate,
        opus::Application::Audio, // General audio for system output
        &config.output_dir,
        segment_tx,
    );

    let mut mic_failing = false;
    let mut sys_failing = false;
    // Process messages until the channel disconnects.
    while let Ok(msg) = buffer_rx.recv() {
        match msg {
            AudioMessage::Buffer(buf) => {
                let (acc, failing) = match buf.source {
                    AudioSource::Microphone => (&mut mic_acc, &mut mic_failing),
                    AudioSource::System => (&mut sys_acc, &mut sys_failing),
                };
                let result = acc.push(&buf.samples, buf.timestamp_ms);
                note_encoding(failing, buf.source, &result);
            }
            AudioMessage::FlushMic => {
                let result = mic_acc.flush();
                note_encoding(&mut mic_failing, AudioSource::Microphone, &result);
            }
            AudioMessage::FlushSystem => {
                let result = sys_acc.flush();
                note_encoding(&mut sys_failing, AudioSource::System, &result);
            }
        }
    }

    // Flush remaining samples from both accumulators.
    if let Err(e) = mic_acc.flush() {
        log::error!("failed to flush mic accumulator: {e}");
    }
    if let Err(e) = sys_acc.flush() {
        log::error!("failed to flush system accumulator: {e}");
    }
}

/// Logs when a source's encoding starts or stops failing. Returns whether it
/// logged.
fn note_encoding(failing: &mut bool, source: AudioSource, result: &crate::Result<usize>) -> bool {
    match result {
        Err(e) if !*failing => {
            *failing = true;
            log::error!(
                "encoding error for {}: {e}; this line isn't logged again until a segment encodes",
                source.as_str()
            );
            true
        }
        Ok(sent) if *sent > 0 && *failing => {
            *failing = false;
            log::info!("encoding works again for {}", source.as_str());
            true
        }
        Err(e) => {
            log::debug!("encoding error for {}: {e}", source.as_str());
            false
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handler::AudioBuffer;

    #[test]
    fn encoding_logs_when_a_run_starts_and_when_it_ends() {
        let mut failing = false;
        let err = || Err(crate::AudioError::Encoding("disk full".into()));
        assert!(note_encoding(&mut failing, AudioSource::System, &err()));
        assert!(!note_encoding(&mut failing, AudioSource::System, &err()));
        assert!(!note_encoding(&mut failing, AudioSource::System, &Ok(0)));
        assert!(note_encoding(&mut failing, AudioSource::System, &Ok(1)));
        assert!(!note_encoding(&mut failing, AudioSource::System, &Ok(1)));
        assert!(note_encoding(&mut failing, AudioSource::System, &err()));
    }
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn drop_counters_handle_shares_one_allocation() {
        let dir = tempfile::tempdir().unwrap();
        let config = AudioConfig {
            segment_duration_secs: 30,
            bitrate: 64_000,
            output_dir: dir.path().to_path_buf(),
        };
        let (pipeline, _rx) = AudioPipeline::create(config).unwrap();

        // Every handle must reach the same counters, or the reporter would
        // read a set nothing writes to.
        let counters = pipeline.drop_counters();
        counters
            .system_full
            .fetch_add(2, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(pipeline.drop_counters().snapshot().system_full, 2);
        assert!(Arc::ptr_eq(&counters, &pipeline.drop_counters()));

        // And the handler must be writing into that same allocation — handing
        // it a fresh set compiles fine and counts somewhere nobody reads.
        let handler_counters = pipeline.handler.as_ref().unwrap().counters();
        assert!(
            Arc::ptr_eq(&counters, handler_counters),
            "handler must share the pipeline's counters, not its own"
        );

        // Same for the microphone tap. Without this, a fresh set handed to
        // MicrophoneCapture compiles and counts where nothing reads — which
        // would silently lose exactly the mic drop burst CHR-53 reports.
        //
        // Build the microphone the way the first enable would, minus the device
        // check. Conditional, because a build failure is soft and leaves the
        // slot empty. In a macOS 27.2 VM with no input device, `new` succeeded
        // and only the start failed.
        //
        // Skipping the assertion there costs nothing: an `Err` means no
        // `MicrophoneCapture`, so no tap block was constructed and there is no
        // wrong-capture bug for the skip to hide. The count below is what keeps
        // this honest on every host where the build succeeds.
        let mut slot = pipeline.mic_slot();
        let _ = pipeline.fill_mic_slot(&mut slot);
        if let Some(mic) = slot.as_ref() {
            assert!(
                Arc::ptr_eq(&counters, mic.counters()),
                "mic tap must share the pipeline's counters, not its own"
            );
        }

        // `ptr_eq` on the struct field says nothing about what the tap block's
        // `move` closure captured — a fresh Arc passed to `make_tap_block`
        // leaves the field correct and the block counting into nothing. That
        // is the "wrong capture compiles and silently counts nothing" failure
        // this task exists to prevent, and strong_count is the only cheap
        // signal that reaches inside the block.
        //
        // Three holders always: this local, the pipeline field, the handler
        // ivars. The mic adds exactly two more — the `MicrophoneCapture` field
        // and the tap block's capture — so the expected count is derived from
        // whether the mic exists rather than hardcoded. That keeps this running
        // by DEFAULT on every dev machine, where it is the only assertion that
        // reaches inside the tap block, while staying green where the build
        // fails.
        // Do not replace this with a bare `5` and do not move it behind
        // `#[ignore]`: both were tried, and both stop it catching the mutation
        // it exists for on the machines that actually run the suite.
        let expected = 3 + 2 * usize::from(slot.is_some());
        assert_eq!(
            Arc::strong_count(&counters),
            expected,
            "expected {expected} holders of the counters; a lower count means \
             something (most likely the tap block) was handed a different \
             allocation"
        );
        drop(slot);
    }

    #[test]
    fn create_returns_pipeline_and_segment_receiver() {
        let dir = tempfile::tempdir().unwrap();
        let config = AudioConfig {
            segment_duration_secs: 30,
            bitrate: 64_000,
            output_dir: dir.path().to_path_buf(),
        };
        let (pipeline, _segment_rx) = AudioPipeline::create(config).unwrap();
        let _token = pipeline
            .token(48_000, 1)
            .expect("token available before stop");
    }

    #[test]
    fn encoding_loop_dispatches_buffers_to_correct_accumulator() {
        let dir = tempfile::tempdir().unwrap();
        let config = AudioConfig {
            segment_duration_secs: 1,
            bitrate: 64_000,
            output_dir: dir.path().to_path_buf(),
        };

        let (segment_tx, segment_rx) = mpsc::channel::<CompletedSegment>();
        let (buffer_tx, buffer_rx) = mpsc::sync_channel::<AudioMessage>(64);

        // Spawn the encoding loop in a thread.
        let config_clone = config.clone();
        let handle = thread::spawn(move || {
            run_encoding_loop(buffer_rx, segment_tx, &config_clone);
        });

        let timestamp = 1_700_000_000_000_i64;

        // Send enough mic samples for one full segment (1 second at 48kHz).
        let mic_samples = vec![0.0_f32; 48_000];
        buffer_tx
            .send(AudioMessage::Buffer(AudioBuffer {
                samples: mic_samples,
                timestamp_ms: timestamp,
                source: AudioSource::Microphone,
            }))
            .unwrap();

        // Send enough system samples for one full segment.
        let sys_samples = vec![0.0_f32; 48_000];
        buffer_tx
            .send(AudioMessage::Buffer(AudioBuffer {
                samples: sys_samples,
                timestamp_ms: timestamp,
                source: AudioSource::System,
            }))
            .unwrap();

        // Drop sender to signal shutdown.
        drop(buffer_tx);

        // Wait for the encoding thread to finish.
        handle.join().unwrap();

        // Collect all completed segments.
        let mut mic_segments = Vec::new();
        let mut sys_segments = Vec::new();
        while let Ok(seg) = segment_rx.try_recv() {
            match seg.source {
                AudioSource::Microphone => mic_segments.push(seg),
                AudioSource::System => sys_segments.push(seg),
            }
        }

        assert_eq!(mic_segments.len(), 1, "expected 1 mic segment");
        assert_eq!(sys_segments.len(), 1, "expected 1 system segment");

        // Verify file paths exist.
        assert!(
            mic_segments[0].path.exists(),
            "mic segment file should exist"
        );
        assert!(
            sys_segments[0].path.exists(),
            "system segment file should exist"
        );
    }

    #[test]
    fn encoding_loop_flushes_partial_segments_on_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let config = AudioConfig {
            segment_duration_secs: 1,
            bitrate: 64_000,
            output_dir: dir.path().to_path_buf(),
        };

        let (segment_tx, segment_rx) = mpsc::channel::<CompletedSegment>();
        let (buffer_tx, buffer_rx) = mpsc::sync_channel::<AudioMessage>(64);

        let config_clone = config.clone();
        let handle = thread::spawn(move || {
            run_encoding_loop(buffer_rx, segment_tx, &config_clone);
        });

        let timestamp = 1_700_000_000_000_i64;

        // Send half a segment of mic samples.
        let half_samples = vec![0.0_f32; 24_000];
        buffer_tx
            .send(AudioMessage::Buffer(AudioBuffer {
                samples: half_samples,
                timestamp_ms: timestamp,
                source: AudioSource::Microphone,
            }))
            .unwrap();

        // Drop sender to trigger shutdown + flush.
        drop(buffer_tx);
        handle.join().unwrap();

        let mut segments: Vec<CompletedSegment> = Vec::new();
        while let Ok(seg) = segment_rx.try_recv() {
            segments.push(seg);
        }

        assert_eq!(segments.len(), 1, "expected 1 partial segment from flush");
        assert_eq!(segments[0].source, AudioSource::Microphone);
        assert!(segments[0].path.exists(), "flushed file should exist");
    }

    #[test]
    fn flush_request_finalizes_partial_mic_segment() {
        let dir = tempfile::tempdir().unwrap();
        let config = AudioConfig {
            segment_duration_secs: 30,
            bitrate: 64_000,
            output_dir: dir.path().to_path_buf(),
        };

        let (segment_tx, segment_rx) = mpsc::channel::<CompletedSegment>();
        let (buffer_tx, buffer_rx) = mpsc::sync_channel::<AudioMessage>(64);

        let config_clone = config.clone();
        let handle = thread::spawn(move || {
            run_encoding_loop(buffer_rx, segment_tx, &config_clone);
        });

        let timestamp = 1_700_000_000_000_i64;

        // Send half a second of mic samples — well below the 30s boundary.
        let partial_samples = vec![0.0_f32; 24_000];
        buffer_tx
            .send(AudioMessage::Buffer(AudioBuffer {
                samples: partial_samples,
                timestamp_ms: timestamp,
                source: AudioSource::Microphone,
            }))
            .unwrap();

        // Request a mic flush. This must finalize the partial segment now,
        // ordered after the buffer above.
        buffer_tx.send(AudioMessage::FlushMic).unwrap();

        // Assert the segment arrives while the sender is still alive, so a
        // channel-close shutdown flush cannot be the cause.
        let segment = segment_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("FlushMic should finalize the partial mic segment");
        assert_eq!(segment.source, AudioSource::Microphone);
        assert_eq!(segment.start_timestamp, timestamp);
        assert_eq!(segment.end_timestamp, timestamp + 500);
        assert!(segment.path.exists(), "flushed mic file should exist");

        // Now drop the sender and join the encoding thread.
        drop(buffer_tx);
        handle.join().unwrap();

        // No further segments — the buffer was fully drained by FlushMic.
        assert!(
            segment_rx.try_recv().is_err(),
            "no extra segment expected from shutdown flush"
        );
    }

    #[test]
    fn flush_request_finalizes_partial_system_segment() {
        let dir = tempfile::tempdir().unwrap();
        let config = AudioConfig {
            segment_duration_secs: 30,
            bitrate: 64_000,
            output_dir: dir.path().to_path_buf(),
        };

        let (segment_tx, segment_rx) = mpsc::channel::<CompletedSegment>();
        let (buffer_tx, buffer_rx) = mpsc::sync_channel::<AudioMessage>(64);

        let config_clone = config.clone();
        let handle = thread::spawn(move || {
            run_encoding_loop(buffer_rx, segment_tx, &config_clone);
        });

        let timestamp = 1_700_000_000_000_i64;

        // Send half a second of system samples — well below the 30s boundary.
        let partial_samples = vec![0.0_f32; 24_000];
        buffer_tx
            .send(AudioMessage::Buffer(AudioBuffer {
                samples: partial_samples,
                timestamp_ms: timestamp,
                source: AudioSource::System,
            }))
            .unwrap();

        // Request a system flush. This must finalize the partial segment now,
        // ordered after the buffer above.
        buffer_tx.send(AudioMessage::FlushSystem).unwrap();

        // Assert the segment arrives while the sender is still alive, so a
        // channel-close shutdown flush cannot be the cause.
        let segment = segment_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("FlushSystem should finalize the partial system segment");
        assert_eq!(segment.source, AudioSource::System);
        assert_eq!(segment.start_timestamp, timestamp);
        assert_eq!(segment.end_timestamp, timestamp + 500);
        assert!(segment.path.exists(), "flushed system file should exist");

        // Now drop the sender and join the encoding thread.
        drop(buffer_tx);
        handle.join().unwrap();

        // No further segments — the buffer was fully drained by FlushSystem.
        assert!(
            segment_rx.try_recv().is_err(),
            "no extra segment expected from shutdown flush"
        );
    }

    #[test]
    fn encoding_loop_exits_cleanly_with_no_buffers() {
        let dir = tempfile::tempdir().unwrap();
        let config = AudioConfig {
            segment_duration_secs: 1,
            bitrate: 64_000,
            output_dir: dir.path().to_path_buf(),
        };

        let (segment_tx, segment_rx) = mpsc::channel::<CompletedSegment>();
        let (buffer_tx, buffer_rx) = mpsc::sync_channel::<AudioMessage>(64);

        let config_clone = config.clone();
        let handle = thread::spawn(move || {
            run_encoding_loop(buffer_rx, segment_tx, &config_clone);
        });

        // Drop sender immediately — no buffers sent.
        drop(buffer_tx);
        handle.join().unwrap();

        // No segments should have been produced.
        assert!(
            segment_rx.try_recv().is_err(),
            "no segments expected when no buffers sent"
        );
    }

    #[test]
    fn stop_shuts_down_encoding_thread() {
        let dir = tempfile::tempdir().unwrap();
        let config = AudioConfig {
            segment_duration_secs: 30,
            bitrate: 64_000,
            output_dir: dir.path().to_path_buf(),
        };
        let (mut pipeline, _segment_rx) = AudioPipeline::create(config).unwrap();

        // Stopping should cleanly shut down the encoding thread.
        let result = pipeline.stop();
        assert!(result.is_ok());
    }

    #[test]
    fn token_exposes_audio_settings() {
        let dir = tempfile::tempdir().unwrap();
        let config = AudioConfig {
            segment_duration_secs: 30,
            bitrate: 64_000,
            output_dir: dir.path().to_path_buf(),
        };
        let (pipeline, _rx) = AudioPipeline::create(config).unwrap();
        let token = pipeline.token(48_000, 1).expect("token available");
        assert_eq!(token.sample_rate, 48_000);
        assert_eq!(token.channel_count, 1);
    }

    #[test]
    fn token_is_none_after_stop() {
        let dir = tempfile::tempdir().unwrap();
        let config = AudioConfig {
            segment_duration_secs: 30,
            bitrate: 64_000,
            output_dir: dir.path().to_path_buf(),
        };
        let (mut pipeline, _rx) = AudioPipeline::create(config).unwrap();
        pipeline.stop().unwrap();
        assert!(pipeline.token(48_000, 1).is_none());
    }

    /// A pipeline whose microphone factory always fails and counts its calls.
    /// Stands in for a host where `AVAudioEngine` setup fails, without
    /// needing audio hardware.
    fn pipeline_with_failing_mic() -> (AudioPipeline, Arc<AtomicUsize>) {
        let dir = tempfile::tempdir().unwrap();
        let config = AudioConfig {
            segment_duration_secs: 30,
            bitrate: 64_000,
            output_dir: dir.path().to_path_buf(),
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let factory: MicFactory = Box::new(move |_, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            Err(AudioError::Microphone("engine setup failed".into()))
        });
        let input: InputRead = Box::new(|| DefaultInput::Present(1));
        let (pipeline, _rx) = AudioPipeline::create_with_mic(config, factory, input).unwrap();
        (pipeline, calls)
    }

    struct FakeMic {
        counters: Arc<AudioDropCounters>,
        start_fails: Rc<Cell<bool>>,
        running: Cell<bool>,
    }

    impl MicPath for FakeMic {
        fn start(&self) -> Result<()> {
            if self.start_fails.get() {
                return Err(AudioError::Microphone("start failed".into()));
            }
            self.running.set(true);
            Ok(())
        }

        fn stop(&self) -> Result<()> {
            self.running.set(false);
            Ok(())
        }

        fn is_running(&self) -> bool {
            self.running.get()
        }

        fn counters(&self) -> &Arc<AudioDropCounters> {
            &self.counters
        }
    }

    /// A pipeline whose microphone always builds. The caller sets what the
    /// device read answers and whether a start fails. Returns the build count.
    fn pipeline_with_fake_mic(
        input: &Rc<Cell<DefaultInput>>,
        start_fails: &Rc<Cell<bool>>,
    ) -> (AudioPipeline, Arc<AtomicUsize>) {
        let dir = tempfile::tempdir().unwrap();
        let (pipeline, builds, _rx) = fake_mic_pipeline_in(dir.path(), input, start_fails);
        (pipeline, builds)
    }

    /// The same pipeline with the caller's output directory, plus the receiver
    /// for its finished segments.
    fn fake_mic_pipeline_in(
        dir: &std::path::Path,
        input: &Rc<Cell<DefaultInput>>,
        start_fails: &Rc<Cell<bool>>,
    ) -> (
        AudioPipeline,
        Arc<AtomicUsize>,
        mpsc::Receiver<CompletedSegment>,
    ) {
        let config = AudioConfig {
            segment_duration_secs: 30,
            bitrate: 64_000,
            output_dir: dir.to_path_buf(),
        };
        let builds = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&builds);
        let start_fails = Rc::clone(start_fails);
        let factory: MicFactory = Box::new(move |_, counters| {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeMic {
                counters,
                start_fails: Rc::clone(&start_fails),
                running: Cell::new(false),
            }))
        });
        let input = Rc::clone(input);
        let read: InputRead = Box::new(move || input.get());
        let (pipeline, segments) = AudioPipeline::create_with_mic(config, factory, read).unwrap();
        (pipeline, builds, segments)
    }

    /// Records half a second, then runs `act`. Asserts that the half second
    /// arrives as a finished segment, and returns `act`'s outcome.
    fn outcome_after_half_a_second(
        act: impl FnOnce(&AudioPipeline, &Cell<DefaultInput>, &Cell<bool>) -> MicToggleOutcome,
    ) -> MicToggleOutcome {
        let dir = tempfile::tempdir().unwrap();
        let input = Rc::new(Cell::new(DefaultInput::Present(1)));
        let start_fails = Rc::new(Cell::new(false));
        let (mut pipeline, _, segments) = fake_mic_pipeline_in(dir.path(), &input, &start_fails);
        pipeline.set_microphone_enabled(true);
        let timestamp = 1_700_000_000_000_i64;
        let half_second = AudioMessage::Buffer(AudioBuffer {
            samples: vec![0.0_f32; 24_000],
            timestamp_ms: timestamp,
            source: AudioSource::Microphone,
        });
        pipeline
            .flush_tx
            .as_ref()
            .unwrap()
            .send(half_second)
            .unwrap();

        let outcome = act(&pipeline, &input, &start_fails);

        // Before `stop()`, which flushes on its own.
        let segment = segments
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("the partial segment should be finalized");
        assert_eq!(segment.source, AudioSource::Microphone);
        assert_eq!(segment.start_timestamp, timestamp);
        assert_eq!(segment.end_timestamp, timestamp + 500);
        pipeline.stop().unwrap();
        outcome
    }

    /// Lets the microphone stop by itself, applies `change`, then enables again.
    fn enable_after_the_mic_stops_by_itself(
        change: impl FnOnce(&Cell<DefaultInput>, &Cell<bool>),
    ) -> MicToggleOutcome {
        outcome_after_half_a_second(|pipeline, input, start_fails| {
            // Straight to the fake, so the pipeline doesn't see a stop.
            pipeline.mic_slot().as_deref().unwrap().stop().unwrap();
            change(input, start_fails);
            pipeline.set_microphone_enabled(true)
        })
    }

    #[test]
    fn a_disable_finalizes_the_partial_segment() {
        let outcome =
            outcome_after_half_a_second(|pipeline, _, _| pipeline.set_microphone_enabled(false));
        assert_eq!(outcome, MicToggleOutcome::Disabled);
    }

    #[test]
    fn dropping_the_microphone_finalizes_the_partial_segment() {
        let outcome = outcome_after_half_a_second(|pipeline, _, _| pipeline.drop_microphone());
        assert_eq!(outcome, MicToggleOutcome::Disabled);
    }

    #[test]
    fn enable_with_no_device_saves_audio_from_a_mic_that_stopped_by_itself() {
        let outcome =
            enable_after_the_mic_stops_by_itself(|input, _| input.set(DefaultInput::Absent));
        assert_eq!(outcome, MicToggleOutcome::NoDevice);
    }

    #[test]
    fn a_failed_restart_saves_audio_from_a_mic_that_stopped_by_itself() {
        let outcome = enable_after_the_mic_stops_by_itself(|_, start_fails| start_fails.set(true));
        assert!(matches!(outcome, MicToggleOutcome::Failed { .. }));
    }

    #[test]
    fn a_restart_ends_the_segment_of_a_mic_that_stopped_by_itself() {
        let outcome = enable_after_the_mic_stops_by_itself(|_, _| {});
        assert_eq!(outcome, MicToggleOutcome::Enabled);
    }

    #[test]
    fn a_restart_fails_when_the_encoding_channel_is_closed() {
        let input = Rc::new(Cell::new(DefaultInput::Present(1)));
        let (mut pipeline, _) = pipeline_with_fake_mic(&input, &Rc::default());
        pipeline.set_microphone_enabled(true);
        pipeline.set_microphone_enabled(false);
        let (closed, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        pipeline.flush_tx = Some(closed);
        assert!(matches!(
            pipeline.set_microphone_enabled(true),
            MicToggleOutcome::Failed { .. }
        ));
        assert!(pipeline.mic_slot().is_none());
        pipeline.stop().unwrap();
    }

    #[test]
    fn enable_with_no_device_builds_nothing() {
        let input = Rc::new(Cell::new(DefaultInput::Absent));
        let (mut pipeline, builds) = pipeline_with_fake_mic(&input, &Rc::default());
        assert_eq!(
            pipeline.set_microphone_enabled(true),
            MicToggleOutcome::NoDevice
        );
        assert_eq!(builds.load(Ordering::SeqCst), 0);
        assert!(pipeline.mic_slot().is_none());
        pipeline.stop().unwrap();
    }

    #[test]
    fn enable_with_no_device_drops_a_stopped_engine() {
        let input = Rc::new(Cell::new(DefaultInput::Present(1)));
        let (mut pipeline, builds) = pipeline_with_fake_mic(&input, &Rc::default());
        pipeline.set_microphone_enabled(true);
        pipeline.set_microphone_enabled(false);
        assert!(pipeline.mic_slot().is_some());

        input.set(DefaultInput::Absent);
        assert_eq!(
            pipeline.set_microphone_enabled(true),
            MicToggleOutcome::NoDevice
        );
        assert!(pipeline.mic_slot().is_none());
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        pipeline.stop().unwrap();
    }

    #[test]
    fn enable_after_a_device_appears_starts_the_microphone() {
        let input = Rc::new(Cell::new(DefaultInput::Absent));
        let (mut pipeline, _) = pipeline_with_fake_mic(&input, &Rc::default());
        pipeline.set_microphone_enabled(true);
        input.set(DefaultInput::Present(1));
        assert_eq!(
            pipeline.set_microphone_enabled(true),
            MicToggleOutcome::Enabled
        );
        pipeline.stop().unwrap();
    }

    #[test]
    fn an_unreadable_device_still_starts_the_microphone() {
        let input = Rc::new(Cell::new(DefaultInput::Unreadable {
            status: -1,
            size: 4,
        }));
        let (mut pipeline, _) = pipeline_with_fake_mic(&input, &Rc::default());
        assert_eq!(
            pipeline.set_microphone_enabled(true),
            MicToggleOutcome::Enabled
        );
        pipeline.stop().unwrap();
    }

    #[test]
    fn a_running_microphone_skips_the_device_check() {
        let input = Rc::new(Cell::new(DefaultInput::Present(1)));
        let (mut pipeline, _) = pipeline_with_fake_mic(&input, &Rc::default());
        pipeline.set_microphone_enabled(true);
        input.set(DefaultInput::Absent);
        assert_eq!(
            pipeline.set_microphone_enabled(true),
            MicToggleOutcome::Enabled
        );
        pipeline.stop().unwrap();
    }

    #[test]
    fn a_kept_engine_restarts_without_a_build_and_goes_if_that_fails() {
        let input = Rc::new(Cell::new(DefaultInput::Present(1)));
        let start_fails = Rc::new(Cell::new(false));
        let (mut pipeline, builds) = pipeline_with_fake_mic(&input, &start_fails);
        for _ in 0..2 {
            assert_eq!(
                pipeline.set_microphone_enabled(true),
                MicToggleOutcome::Enabled
            );
            pipeline.set_microphone_enabled(false);
        }
        assert_eq!(builds.load(Ordering::SeqCst), 1);

        start_fails.set(true);
        assert!(matches!(
            pipeline.set_microphone_enabled(true),
            MicToggleOutcome::Failed { .. }
        ));
        assert!(pipeline.mic_slot().is_none());
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        pipeline.stop().unwrap();
    }

    #[test]
    fn a_failed_start_drops_the_engine_and_the_next_enable_builds_again() {
        let input = Rc::new(Cell::new(DefaultInput::Present(1)));
        let (mut pipeline, builds) = pipeline_with_fake_mic(&input, &Rc::new(Cell::new(true)));
        for expected_builds in [1, 2] {
            assert!(matches!(
                pipeline.set_microphone_enabled(true),
                MicToggleOutcome::Failed { .. }
            ));
            assert!(pipeline.mic_slot().is_none());
            assert_eq!(builds.load(Ordering::SeqCst), expected_builds);
        }
        pipeline.stop().unwrap();
    }

    #[test]
    fn create_does_not_build_the_microphone() {
        let (mut pipeline, calls) = pipeline_with_failing_mic();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(pipeline.mic_slot().is_none());
        pipeline.stop().unwrap();
    }

    #[test]
    fn disable_never_builds_the_microphone() {
        let (mut pipeline, calls) = pipeline_with_failing_mic();
        assert_eq!(
            pipeline.set_microphone_enabled(false),
            MicToggleOutcome::Disabled
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        pipeline.stop().unwrap();
    }

    #[test]
    fn failed_build_returns_failed_and_is_retried() {
        let (mut pipeline, calls) = pipeline_with_failing_mic();
        assert!(matches!(
            pipeline.set_microphone_enabled(true),
            MicToggleOutcome::Failed { .. }
        ));
        assert!(matches!(
            pipeline.set_microphone_enabled(true),
            MicToggleOutcome::Failed { .. }
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(pipeline.mic_slot().is_none());
        pipeline.stop().unwrap();
    }

    #[test]
    fn drop_microphone_on_an_empty_slot_is_disabled() {
        let (mut pipeline, calls) = pipeline_with_failing_mic();
        assert_eq!(pipeline.drop_microphone(), MicToggleOutcome::Disabled);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        pipeline.stop().unwrap();
    }

    #[test]
    fn enable_after_stop_fails_without_building() {
        let (mut pipeline, calls) = pipeline_with_failing_mic();
        pipeline.stop().unwrap();
        assert!(matches!(
            pipeline.set_microphone_enabled(true),
            MicToggleOutcome::Failed { .. }
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn flush_system_segment_succeeds_before_and_after_stop() {
        let dir = tempfile::tempdir().unwrap();
        let config = AudioConfig {
            segment_duration_secs: 30,
            bitrate: 64_000,
            output_dir: dir.path().to_path_buf(),
        };
        let (mut pipeline, _segment_rx) = AudioPipeline::create(config).unwrap();

        // Before stop: flush_tx is Some — should succeed.
        assert!(
            pipeline.flush_system_segment().is_ok(),
            "flush_system_segment should return Ok before stop"
        );

        pipeline.stop().unwrap();

        // After stop: flush_tx is None — must be a graceful Ok no-op.
        assert!(
            pipeline.flush_system_segment().is_ok(),
            "flush_system_segment should return Ok after stop"
        );
    }

    /// Exercises the real start/stop/idempotency paths on a live
    /// `AVAudioEngine`. Needs a real Mac microphone, so it is `#[ignore]`d —
    /// run manually with `cargo test -p chronicle-audio set_mic -- --ignored`.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires a real microphone; run manually"]
    fn set_mic_enable_disable_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let config = AudioConfig {
            segment_duration_secs: 30,
            bitrate: 64_000,
            output_dir: dir.path().to_path_buf(),
        };
        let (mut pipeline, _segment_rx) = AudioPipeline::create(config).unwrap();
        assert!(
            pipeline.mic_slot().is_none(),
            "create must not build the mic"
        );

        assert_eq!(
            pipeline.set_microphone_enabled(true),
            MicToggleOutcome::Enabled
        );
        assert!(
            pipeline.mic_slot().as_ref().unwrap().is_running(),
            "mic should run after enable"
        );

        // Enabling again is idempotent — already running, no second start.
        assert_eq!(
            pipeline.set_microphone_enabled(true),
            MicToggleOutcome::Enabled
        );
        assert!(pipeline.mic_slot().as_ref().unwrap().is_running());

        assert_eq!(
            pipeline.set_microphone_enabled(false),
            MicToggleOutcome::Disabled
        );
        assert!(
            !pipeline.mic_slot().as_ref().unwrap().is_running(),
            "mic should not run after disable"
        );

        assert_eq!(pipeline.drop_microphone(), MicToggleOutcome::Disabled);
        assert!(pipeline.mic_slot().is_none(), "drop must empty the slot");

        // The next enable builds a new engine and starts it (design AD 1).
        assert_eq!(
            pipeline.set_microphone_enabled(true),
            MicToggleOutcome::Enabled
        );
        assert!(pipeline.mic_slot().as_ref().unwrap().is_running());
        assert_eq!(pipeline.drop_microphone(), MicToggleOutcome::Disabled);
        assert!(pipeline.mic_slot().is_none());

        pipeline.stop().unwrap();
    }
}
