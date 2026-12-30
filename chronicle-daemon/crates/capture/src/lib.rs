//! Screen capture engine for Chronicle.
//!
//! Uses ScreenCaptureKit to capture all connected displays with adaptive
//! frame rates based on screen activity and input events.

#![allow(
    clippy::disallowed_macros,
    reason = "the guard covers the daemon only; a library crate limits its own per-item lines (ADR-029)"
)]

use std::fmt;
use std::sync::Arc;

use objc2::rc::Retained;
use objc2_core_media::CMSampleBuffer;

/// Frame-drop counters, shared across every engine the daemon builds.
mod drops;

/// Error types for capture operations.
pub mod error;

pub(crate) mod deps;

/// Capture engine managing per-display SCStreams.
pub mod engine;

/// Frame handler bridging SCK callbacks to the exclusion gate.
pub(crate) mod handler;

/// Stream delegate that reports SCK stopping a stream.
pub(crate) mod delegate;

/// HEIF encoding for captured frames.
pub mod encoder;

/// App metadata extraction — foreground app and window title.
pub mod metadata;

/// CoreVideo pixel buffer FFI.
pub(crate) mod pixel_buffer;

/// Mapping processes to apps, for app exclusion.
pub mod exclusion;

/// Window list and process lookups for app exclusion.
pub mod windows;

pub use delegate::{StopCause, StreamStopped, stop_cause};
pub use drops::{CaptureDropCounters, CaptureDropSnapshot};
pub use encoder::encode_heif;
pub use engine::{
    CaptureEngine, DisplayBuffers, EngineState, EngineStatusProbe, EngineStatusSnapshot,
};
pub use error::{CaptureError, Result};
pub use metadata::{AppMetadata, get_frontmost_app};

/// Thread-safe wrapper around `Retained<CMSampleBuffer>`.
///
/// Apple documents CMSampleBuffer as immutable and thread-safe once created.
/// The objc2 crate doesn't mark it `Send` because it can't verify this
/// generically, but for our use case (passing captured frames from the SCK
/// callback thread to a tokio task) this is safe.
pub struct SendableSampleBuffer(pub Retained<CMSampleBuffer>);

// SAFETY: CMSampleBuffer is immutable after creation and documented as
// thread-safe by Apple. We only read from it (HEIF encoding, pixel access).
unsafe impl Send for SendableSampleBuffer {}

// SAFETY: Same rationale — CMSampleBuffer is immutable. Shared references
// (&SendableSampleBuffer) across await points in tokio::spawn are safe.
unsafe impl Sync for SendableSampleBuffer {}

impl SendableSampleBuffer {
    /// Borrow the inner CMSampleBuffer.
    pub fn inner(&self) -> &CMSampleBuffer {
        &self.0
    }
}

/// Configuration for the capture engine.
pub struct CaptureConfig<'a> {
    /// Minimum time between frames in seconds. Default: 2.0
    pub frame_interval_secs: f64,
    /// Backpressure buffer size for the frame channel. Default: 32
    pub channel_buffer_size: usize,
    /// Optional audio token borrowed from an active `AudioPipeline`.
    ///
    /// While the token is held inside this config, the originating
    /// `AudioPipeline` cannot be mutably borrowed. The borrow ends when
    /// `CaptureEngine::start` returns.
    pub audio: Option<chronicle_audio::AudioHandlerToken<'a>>,
    /// Drop counters shared across every engine the daemon builds.
    ///
    /// `Default` hands out a fresh set, which is what tests want; the daemon
    /// passes its own so counts survive the engine rebuild that pause/resume
    /// performs.
    pub drop_counters: Arc<CaptureDropCounters>,
    /// A start counter the caller picks, copied into every stop notice.
    /// Default: 0
    pub run: u64,
    /// Where each stream delegate sends its stop notice. `None` registers no
    /// delegate. Default: `None`
    pub stop_notices: Option<tokio::sync::mpsc::Sender<StreamStopped>>,
    /// Hold the start's progress lines until the start ends, and log them at
    /// debug if it fails. The daemon sets it for the retries StartRetry makes
    /// after its backoff. Default: false
    pub quiet: bool,
    /// The excluded list and every stream's filter coverage. `Default` builds
    /// one with an empty list.
    pub exclusion: Arc<exclusion::ExclusionState>,
}

/// Seconds between captured frames. Named so a caller that wants only the
/// scalar defaults need not build a whole `CaptureConfig` — `Default` allocates
/// a fresh counter set, which a caller supplying its own would discard.
pub const DEFAULT_FRAME_INTERVAL_SECS: f64 = 2.0;

/// Frames buffered before the capture channel sheds. See `DEFAULT_FRAME_INTERVAL_SECS`
/// for why this is a constant rather than something read off `Default`.
pub const DEFAULT_CHANNEL_BUFFER_SIZE: usize = 32;

impl<'a> Default for CaptureConfig<'a> {
    fn default() -> Self {
        Self {
            frame_interval_secs: DEFAULT_FRAME_INTERVAL_SECS,
            channel_buffer_size: DEFAULT_CHANNEL_BUFFER_SIZE,
            audio: None,
            drop_counters: Arc::new(CaptureDropCounters::default()),
            run: 0,
            stop_notices: None,
            quiet: false,
            exclusion: Arc::new(exclusion::ExclusionState::new(Arc::new(
                windows::MacWindows,
            ))),
        }
    }
}

impl fmt::Debug for CaptureConfig<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaptureConfig")
            .field("frame_interval_secs", &self.frame_interval_secs)
            .field("channel_buffer_size", &self.channel_buffer_size)
            .field("audio", &self.audio.as_ref().map(|_| "Some(token)"))
            .field("drop_counters", &self.drop_counters.snapshot())
            .field("run", &self.run)
            .field("stop_notices", &self.stop_notices.is_some())
            .field("excluded", &self.exclusion.excluded().len())
            .finish()
    }
}

/// A captured frame delivered over the channel.
///
/// Does not derive `Debug` because `CMSampleBuffer` does not implement `Debug`.
/// Use the metadata fields for logging.
pub struct CapturedFrame {
    /// Raw sample buffer from ScreenCaptureKit.
    pub sample_buffer: SendableSampleBuffer,
    /// macOS display identifier (CGDirectDisplayID).
    pub display_id: u32,
    /// Unix timestamp in milliseconds.
    pub timestamp: i64,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Retina scale factor (1.0 or 2.0).
    pub scale_factor: f64,
}

/// Health snapshot of the capture engine.
#[derive(Debug, Clone)]
pub struct CaptureStatus {
    /// Number of displays currently being captured.
    pub active_displays: usize,
    /// Total frames that passed the exclusion gate and were sent to the
    /// channel.
    pub total_frames_captured: u64,
    /// Total frames dropped because the gate queue or the channel was full or
    /// closed. Exclusion drops are not counted here.
    pub total_frames_dropped: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_config_defaults() {
        let config = CaptureConfig::default();
        assert!((config.frame_interval_secs - 2.0).abs() < f64::EPSILON);
        assert_eq!(config.channel_buffer_size, 32);
    }

    #[test]
    fn capture_config_defaults_no_audio() {
        let config = CaptureConfig::default();
        assert!(config.audio.is_none());
    }

    #[test]
    fn capture_config_defaults_register_no_delegate() {
        let config = CaptureConfig::default();
        assert_eq!(config.run, 0);
        assert!(config.stop_notices.is_none());
    }

    #[test]
    fn capture_config_accepts_lifetime_parameter() {
        fn _takes_config<'a>(_: CaptureConfig<'a>) {}
        let cfg: CaptureConfig<'_> = CaptureConfig::default();
        _takes_config(cfg);
    }
}
