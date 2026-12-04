//! Capture-engine test seam.
//!
//! `EngineDeps` is a zero-cost (fn-pointer) abstraction over the four SCK
//! helpers the engine calls. Production builds use `EngineDeps::default()`,
//! which binds the real helpers. Unit tests in `engine.rs` construct a custom
//! `EngineDeps` to simulate failures without a real SCK runtime.
//!
//! Note: `stop_stream` returns `Result<(), String>` rather than the design
//! doc's `Result<()>`, matching the production helper. The engine wraps the
//! string into `CaptureError::ScreenCaptureKit` at the call site. `start_stream`
//! returns `StartStreamError` so the engine can tell a failed start from one
//! SCK never confirmed.

use objc2_screen_capture_kit::SCStream;

use crate::error::Result;

/// Function-pointer seams for SCK operations the engine performs.
///
/// All four are `fn` (not `Fn` closures) to keep the struct `Copy`-able and
/// avoid heap allocation. Tests substitute alternate implementations; the
/// default implementation binds to the real SCK helpers.
#[derive(Clone, Copy)]
pub(crate) struct EngineDeps {
    pub enumerate_shareable: fn() -> Result<crate::engine::Shareable>,
    /// The shorter lookup a running engine's exclusion refresh uses.
    pub refresh_shareable: fn() -> Result<crate::engine::Shareable>,
    pub start_stream: fn(&SCStream) -> std::result::Result<(), crate::engine::StartStreamError>,
    pub stop_stream: fn(&SCStream) -> std::result::Result<(), String>,
}

impl Default for EngineDeps {
    fn default() -> Self {
        Self {
            enumerate_shareable: crate::engine::enumerate_shareable,
            refresh_shareable: crate::engine::refresh_shareable,
            start_stream: crate::engine::start_stream,
            stop_stream: crate::engine::stop_stream,
        }
    }
}
