//! Microphone capture via AVAudioEngine.
//!
//! A dedicated capture path, independent of the screen-capture SCStream.
//! Toggling the microphone start/stops this engine; screen and system-audio
//! capture are never touched. See CHR-103.
//!
//! The engine's input-node tap delivers the device's *native* format, which is
//! hardware-dependent (e.g. 44.1 kHz on some mics). The encoder and
//! `SegmentAccumulator` require exactly 48 kHz mono f32, so an
//! `AVAudioConverter` normalizes every tap buffer to that target format. When
//! the device already delivers 48 kHz mono f32 this is an identity passthrough.
//! Otherwise it resamples, selects a channel, or both: a stereo device is not
//! mixed down, because with no `channelMap` set the converter selects channel 0.
//! The converter's input block signals `NoDataNow` (not `EndOfStream`) between
//! tap buffers, so it keeps its resampler state across them — a non-48 kHz mic
//! is resampled as one continuous stream rather than one isolated resample per
//! buffer.

use std::cell::Cell;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::SyncSender;
use std::time::{SystemTime, UNIX_EPOCH};

use block2::RcBlock;
use objc2::AnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2_avf_audio::{
    AVAudioBuffer, AVAudioCommonFormat, AVAudioConverter, AVAudioConverterInputStatus,
    AVAudioConverterOutputStatus, AVAudioEngine, AVAudioFormat, AVAudioPCMBuffer, AVAudioTime,
};

use crate::device::{InputDevice, render_fields};
use crate::handler::{AudioBuffer, AudioMessage};
use crate::{AudioDropCounters, AudioError, AudioSource, CHANNEL_COUNT, Result, SAMPLE_RATE};

/// Extra frames added to the output buffer capacity when resampling.
///
/// A resampler can produce a few more frames than the scaled input count due to
/// its internal state (filter delay, polyphase rounding). This headroom ensures
/// the output `AVAudioPCMBuffer` is large enough to hold those extra frames.
/// 4096 is comfortably above any real resampler's leading/trailing frame count,
/// and over-allocating the output buffer only wastes a little memory.
const RESAMPLER_HEADROOM_FRAMES: u32 = 4096;

/// What one converter call produced for one tap buffer. A held-back filter
/// tail happens on most calls and is not a failure; only `Failed` counts in
/// `mic_convert_failed`, so the two are told apart here.
#[derive(Debug, Clone, PartialEq)]
enum ConversionOutcome {
    Produced(Vec<f32>),
    /// Empty input, or the converter kept the whole input as its tail. Benign.
    HeldTail,
    /// Allocation failed, the converter returned `Error`, or the output had no
    /// float channel data. Counted once in `mic_convert_failed`.
    Failed,
}

impl ConversionOutcome {
    fn into_produced(self) -> Option<Vec<f32>> {
        match self {
            Self::Produced(samples) => Some(samples),
            Self::HeldTail | Self::Failed => None,
        }
    }
}

/// Copy one deinterleaved f32 channel into an owned `Vec<f32>`.
///
/// `channel` is a slice of f32 PCM samples for a single channel — the layout
/// `AVAudioPCMBuffer::floatChannelData` exposes for channel zero of a
/// non-interleaved buffer. `frame_count` is the number of valid sample frames
/// (`AVAudioPCMBuffer::frameLength`); a `frame_count` larger than the slice is
/// clamped so the copy never reads past the buffer.
///
/// The returned vector holds at most `frame_count` samples. The converter has
/// already reduced the signal to one channel before this point, so channel zero
/// is the whole signal.
fn mono_samples(channel: &[f32], frame_count: usize) -> Vec<f32> {
    channel[..frame_count.min(channel.len())].to_vec()
}

/// Name an `AVAudioCommonFormat` for the tap-install log.
///
/// `AVAudioCommonFormat`'s derived `Debug` prints the raw discriminant —
/// `AVAudioCommonFormat(1)` — which needs a lookup table to read. This name is
/// what separates two devices with the same channel count in the log, such as
/// an Int16 stereo microphone and an f32 stereo one.
///
/// Values from `objc2-avf-audio`'s `AVAudioFormat.rs`. An unrecognized value
/// prints as `unknown(N)` rather than being silently dropped — a format
/// AVFoundation adds later is exactly the case worth seeing.
fn common_format_name(format: AVAudioCommonFormat) -> String {
    match format {
        AVAudioCommonFormat::OtherFormat => "other".into(),
        AVAudioCommonFormat::PCMFormatFloat32 => "f32".into(),
        AVAudioCommonFormat::PCMFormatFloat64 => "f64".into(),
        AVAudioCommonFormat::PCMFormatInt16 => "i16".into(),
        AVAudioCommonFormat::PCMFormatInt32 => "i32".into(),
        other => format!("unknown({})", other.0),
    }
}

/// Microphone capture driven by an `AVAudioEngine` input-node tap.
///
/// Construction installs the tap and prepares the engine but does not start
/// it, so no audio is captured until [`start`]. Construction does read the
/// input node, which TCC checks. The tap normalizes each buffer to
/// mono/48 kHz/f32 and forwards it over the encoding channel as
/// [`AudioMessage::Buffer`].
///
/// Dropping `MicrophoneCapture` releases the `AVAudioEngine`, which tears the
/// input-node tap down with it — there is no explicit `removeTapOnBus`.
///
/// [`start`]: Self::start
pub struct MicrophoneCapture {
    /// The capture engine. `start`/`stop`/`is_running` drive it directly.
    engine: Retained<AVAudioEngine>,
    /// The shared format converter — the same one the tap block uses.
    /// Held here so [`stop`] can `reset()` it after the engine stops, which
    /// drops the converter's held-back filter tail and keeps the previous
    /// session's audio from leaking into the next one.
    ///
    /// [`stop`]: Self::stop
    converter: Retained<AVAudioConverter>,
    /// The installed tap block. `installTapOnBus` copies the block, so the
    /// engine owns its own retained copy; this field also keeps the Rust-side
    /// `RcBlock` alive for the struct's lifetime.
    _tap_block: TapBlock,
    /// The counters the tap writes into. The tap block owns its own clone;
    /// this one exists so the pipeline's tests can assert both reach the same
    /// allocation — handing the tap a fresh set compiles cleanly and silently
    /// counts where the reporter never looks.
    ///
    /// Only the `#[cfg(test)]` accessor reads it, so a non-test build sees a
    /// dead field.
    #[cfg_attr(not(test), allow(dead_code))]
    counters: Arc<AudioDropCounters>,
}

impl MicrophoneCapture {
    /// Production capture: builds the engine, installs the input-node tap and
    /// `prepare()`s it. The tap forwards mono 48 kHz buffers on `buffer_tx`.
    ///
    /// Does **not** start capture. It does read the input node, which raises
    /// the TCC prompt when permission is undetermined and the app carries the
    /// audio-input entitlement, so callers must build it only after a grant. Any
    /// AVFoundation setup failure returns [`AudioError`] rather than panicking
    /// so callers can treat a microphone-setup failure as soft.
    ///
    /// `counters` is shared with the daemon's drop reporter, which does all
    /// the logging for the drops the tap records. ADR-013 forbids a logger on
    /// this path, including a throttled one.
    pub fn new(
        buffer_tx: SyncSender<AudioMessage>,
        counters: Arc<AudioDropCounters>,
    ) -> Result<Self> {
        autoreleasepool(|_| {
            // SAFETY: AVAudioEngine::new builds a fresh engine connected to
            // the default audio device. No preconditions.
            let engine = unsafe { AVAudioEngine::new() };

            // SAFETY: inputNode is the engine's singleton input node. Reading
            // it before start does not engage the microphone hardware, but it
            // is the call TCC checks.
            let input = unsafe { engine.inputNode() };

            // The device's native input format. Hardware-dependent — may be
            // 44.1 kHz, may be multi-channel.
            // SAFETY: bus 0 is the input node's sole output bus.
            let native_format = unsafe { input.outputFormatForBus(0) };

            // Read what the device actually delivers. Logged once, after the
            // tap is installed (below), rather than per callback: the tap
            // block runs on a real-time audio thread, and ADR-013 wants no
            // logger there at all.
            // SAFETY: all four are plain property reads on a valid format.
            let native_channels = unsafe { native_format.channelCount() };
            let native_rate = unsafe { native_format.sampleRate() };
            let native_common = unsafe { native_format.commonFormat() };
            let native_interleaved = unsafe { native_format.isInterleaved() };
            let native_format_name = common_format_name(native_common);

            // The format the encoder requires: 48 kHz, mono, f32. The
            // "standard" initializer yields deinterleaved f32, so channel
            // zero of a converted buffer is the whole mono signal.
            // SAFETY: alloc yields a fresh, uninitialized AVAudioFormat object.
            // initStandardFormatWithSampleRate_channels: consumes it and
            // returns nil on failure, which is handled by the .ok_or_else
            // below. No other preconditions apply.
            let target_format = unsafe {
                AVAudioFormat::initStandardFormatWithSampleRate_channels(
                    AVAudioFormat::alloc(),
                    SAMPLE_RATE as f64,
                    CHANNEL_COUNT,
                )
            }
            .ok_or_else(|| {
                AudioError::Microphone("failed to build 48kHz mono target format".into())
            })?;

            // One converter, native -> target. Used on every tap buffer; an
            // identity passthrough when native already matches the target.
            //
            // With no channelMap set, a 2-to-1 conversion selects channel 0 and
            // discards channel 1. CHR-24 measured the output as bit-identical
            // to native channel 0 on two devices; on a Blue Yeti that costs
            // 7.7-7.9 dB, because channel 0 is the quieter capsule.
            // SAFETY: both formats are valid PCM formats.
            let converter = unsafe {
                AVAudioConverter::initFromFormat_toFormat(
                    AVAudioConverter::alloc(),
                    &native_format,
                    &target_format,
                )
            }
            .ok_or_else(|| {
                AudioError::Microphone("failed to build microphone format converter".into())
            })?;

            // The tap block runs the converter on every input buffer; we
            // also keep an owned reference on `Self` so `stop()` can reset
            // it. `Retained::clone` just bumps the ObjC retain count.
            let tap_block = make_tap_block(
                converter.clone(),
                target_format,
                buffer_tx,
                Arc::clone(&counters),
            );

            // Install a nil-format tap. nil means "deliver the native
            // hardware format" — installing an explicit non-native format on
            // an input-node tap risks an uncatchable ObjC exception, so the
            // converter above does the normalization instead. The buffer size
            // is only a hint.
            // SAFETY: bus 0 is valid; the block pointer comes from a live
            // RcBlock kept in `_tap_block`; nil format is permitted.
            unsafe {
                input.installTapOnBus_bufferSize_format_block(
                    0,
                    4096,
                    None,
                    &*tap_block as *const _ as *mut _,
                );
            }

            // Allocate hardware-render resources up front so `start` is fast.
            // SAFETY: no preconditions.
            unsafe { engine.prepare() };

            // Sits beside the log line it feeds, per Architectural Decision 2 —
            // not because the unit is uninitialised before here, which
            // `outputFormatForBus` above already disproves. May name a different
            // CoreAudio object than the format fields do: those come from
            // whatever the node bound, this from the selected input device.
            let device = crate::device::describe(&input);

            // The tap is installed and the engine prepared, so this really is
            // a tap-install record. Logged here rather than where the format
            // was read because the converter (above) and the tap install can
            // both fail — a line emitted earlier would claim an install that
            // never happened.
            //
            // This is `info!`, which the daemon's default filter
            // (`warn,chronicle=info`) admits — so it appears in a normal run
            // with no `RUST_LOG` set. It fires once per tap install, not per
            // callback, which is why a logger is allowed here at all: ADR-013
            // forbids one on the tap block itself. A repeat of the last
            // install's line goes to debug, since a flapping permission
            // helper restarts the mic on every answered read (ADR-029).
            let message = tap_installed_message(
                &device,
                native_channels,
                native_rate,
                native_interleaved,
                &native_format_name,
            );
            if tap_is_new(&LAST_TAP, &message) {
                log::info!("{message}");
            } else {
                log::debug!("{message}");
            }

            Ok(Self {
                engine,
                converter,
                _tap_block: tap_block,
                counters,
            })
        })
    }

    /// The drop counters this tap writes into. See the field's doc comment.
    #[cfg(test)]
    pub(crate) fn counters(&self) -> &Arc<AudioDropCounters> {
        &self.counters
    }

    /// Start capture. Fast — the engine is already prepared. Microphone on.
    ///
    /// This is the call that engages the microphone hardware. The TCC prompt
    /// comes earlier, from `new`.
    pub fn start(&self) -> Result<()> {
        autoreleasepool(|_| {
            // SAFETY: the engine was prepared in `new`. startAndReturnError
            // returns the NSError as a Rust Result.
            unsafe { self.engine.startAndReturnError() }.map_err(|err| {
                AudioError::Microphone(format!("failed to start microphone engine: {err}"))
            })
        })
    }

    /// Stop capture. Releases the OS microphone. Microphone off.
    ///
    /// Also resets the shared `AVAudioConverter` after stopping the engine.
    /// The converter holds back a small filter tail under `NoDataNow` (see
    /// `convert_to_mono_samples`); resetting it on stop drops that tail
    /// so it does not leak into the next capture session as stale audio
    /// timestamped to the new session.
    pub fn stop(&self) -> Result<()> {
        autoreleasepool(|_| {
            // SAFETY: stop is safe to call whether or not the engine is
            // running; it releases the resources allocated by prepare.
            unsafe { self.engine.stop() };
            // After the engine stops, no further tap callbacks fire, so it
            // is safe to reset the converter without racing the tap block.
            // SAFETY: reset has no preconditions beyond &self.
            unsafe { self.converter.reset() };
        });
        Ok(())
    }

    /// Whether the engine is currently capturing.
    ///
    /// Read live from `AVAudioEngine.isRunning`, not a stored flag.
    pub fn is_running(&self) -> bool {
        // SAFETY: isRunning is a plain property read, safe in any state.
        unsafe { self.engine.isRunning() }
    }
}

/// The input-node tap block.
type TapBlock = RcBlock<dyn Fn(NonNull<AVAudioPCMBuffer>, NonNull<AVAudioTime>)>;

/// Build the input-node tap block.
///
/// The block captures the converter, the target format, a clone of the
/// encoding-channel sender, and a clone of the drop counters. It runs on an audio thread, so it wraps its ObjC
/// work in an `autoreleasepool` and uses `try_send` — never blocking the
/// audio thread (the Structured Backpressure pattern).
fn make_tap_block(
    converter: Retained<AVAudioConverter>,
    target_format: Retained<AVAudioFormat>,
    buffer_tx: SyncSender<AudioMessage>,
    counters: Arc<AudioDropCounters>,
) -> TapBlock {
    RcBlock::new(
        move |input_buffer: NonNull<AVAudioPCMBuffer>, _when: NonNull<AVAudioTime>| {
            autoreleasepool(|_| {
                // SAFETY: the engine hands the tap a valid PCM buffer that
                // lives for the duration of this callback.
                let input_buffer = unsafe { input_buffer.as_ref() };

                let Some(samples) =
                    convert_to_mono_samples(&converter, &target_format, input_buffer, &counters)
                        .into_produced()
                else {
                    return;
                };

                // Wall-clock timestamp, matching AudioOutputHandler. PTS-to-
                // epoch conversion is fragile and unnecessary for 30-second
                // segment boundaries.
                let timestamp_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;

                let message = AudioMessage::Buffer(AudioBuffer {
                    samples,
                    timestamp_ms,
                    source: AudioSource::Microphone,
                });

                // Best-effort send. Never block the audio thread: drop the
                // buffer and count it if the channel is full (downstream slow)
                // or closed (downstream gone). ADR-013 forbids a logger here —
                // including a throttled one — so the daemon's drop reporter
                // does the logging off-thread.
                crate::drops::send_audio(
                    &buffer_tx,
                    message,
                    &counters,
                    crate::drops::AudioSourceKind::Microphone,
                );
            });
        },
    )
}

/// Convert one native-format tap buffer to mono/48 kHz/f32 samples.
///
/// Runs the converter into a freshly allocated target-format buffer, then
/// copies channel zero out as an owned `Vec<f32>`. Every exit is named by
/// [`ConversionOutcome`]; a `Failed` is counted in `mic_convert_failed` here,
/// in one place, so callers never count.
///
/// The converter is shared across tap buffers and keeps its resampler state
/// between calls: the input block signals `NoDataNow`, not `EndOfStream`, so
/// successive tap buffers resample as one continuous stream.
///
/// Under `NoDataNow`, each call returns slightly fewer frames than the
/// converter could ideally produce: it keeps the trailing partial block of
/// its internal packetization (~700 frames, ~15 ms at 48 kHz) buffered for
/// the next call. The next tap buffer flushes that tail, so within a
/// capture session the stream is continuous. To prevent the buffered tail
/// from carrying into the next capture session, [`MicrophoneCapture::stop`]
/// calls `reset()` on the shared converter after stopping the engine, so
/// each new session starts with a clean resampler.
///
/// The output is always a single (mono) channel, so the `AudioBuffer.samples`
/// contract — "interleaved f32" — is trivially satisfied: for one channel,
/// interleaved and deinterleaved layouts are identical.
fn convert_to_mono_samples(
    converter: &AVAudioConverter,
    target_format: &AVAudioFormat,
    input_buffer: &AVAudioPCMBuffer,
    counters: &AudioDropCounters,
) -> ConversionOutcome {
    let outcome = convert_uncounted(converter, target_format, input_buffer);
    if outcome == ConversionOutcome::Failed {
        counters.mic_convert_failed.fetch_add(1, Ordering::Relaxed);
    }
    outcome
}

/// Split from [`convert_to_mono_samples`] so one line counts every `Failed`.
fn convert_uncounted(
    converter: &AVAudioConverter,
    target_format: &AVAudioFormat,
    input_buffer: &AVAudioPCMBuffer,
) -> ConversionOutcome {
    // SAFETY: frameLength is a plain property read.
    let input_frames = unsafe { input_buffer.frameLength() };
    if input_frames == 0 {
        return ConversionOutcome::HeldTail;
    }

    // Sample-rate conversion can expand the frame count. Size the output
    // buffer by the sample-rate ratio plus headroom for the resampler's
    // leading/trailing frames.
    // SAFETY: sampleRate is a plain property read.
    let input_rate = unsafe { input_buffer.format().sampleRate() };
    let ratio = if input_rate > 0.0 {
        SAMPLE_RATE as f64 / input_rate
    } else {
        1.0
    };
    let output_capacity =
        ((input_frames as f64 * ratio).ceil() as u32).saturating_add(RESAMPLER_HEADROOM_FRAMES);

    // SAFETY: target_format is a valid PCM format; output_capacity is a
    // non-zero frame count.
    let Some(output_buffer) = (unsafe {
        AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
            AVAudioPCMBuffer::alloc(),
            target_format,
            output_capacity,
        )
    }) else {
        return ConversionOutcome::Failed;
    };

    // The converter's input block hands the whole input buffer over on its
    // first call, then signals `NoDataNow` — not `EndOfStream` — so the
    // converter keeps its resampler state for the next tap buffer instead of
    // draining and resetting. `provided` guards the single hand-off so a
    // second call does not re-feed the same buffer. A `Cell` gives the
    // interior mutability an ObjC block (a `Fn`, not `FnMut`) requires; the
    // block runs synchronously on this thread, so the lack of thread-safety
    // is fine.
    let provided = Cell::new(false);
    let input_ptr: *const AVAudioPCMBuffer = input_buffer;
    let input_block = RcBlock::new(
        move |_packets: u32, status: NonNull<AVAudioConverterInputStatus>| -> *mut AVAudioBuffer {
            // The converter gives a valid out-status pointer; writing through
            // it below is the unsafe part, guarded at each write.
            let status = status.as_ptr();
            if provided.get() {
                // This tap buffer was already handed over. Signal NoDataNow,
                // not EndOfStream, so the converter returns `InputRanDry` with
                // its resampler state intact for the next tap buffer.
                // SAFETY: status points to a writable AVAudioConverterInputStatus.
                unsafe { *status = AVAudioConverterInputStatus::NoDataNow };
                std::ptr::null_mut()
            } else {
                provided.set(true);
                // SAFETY: status points to a writable AVAudioConverterInputStatus.
                unsafe { *status = AVAudioConverterInputStatus::HaveData };
                // The converter wants an `*mut AVAudioBuffer`; AVAudioPCMBuffer
                // is a subclass. The buffer outlives this callback.
                input_ptr as *mut AVAudioBuffer
            }
        },
    );

    // SAFETY: output_buffer is a fresh target-format buffer; the input block
    // pointer comes from a live RcBlock held until this call returns.
    let status = unsafe {
        converter.convertToBuffer_error_withInputFromBlock(
            output_buffer.as_ref(),
            None,
            &*input_block as *const _ as *mut _,
        )
    };

    // With the input block signaling NoDataNow, the converter returns
    // `InputRanDry` once it has consumed the tap buffer — the expected status
    // here. Only `Error` indicates a real failure.
    if status == AVAudioConverterOutputStatus::Error {
        return ConversionOutcome::Failed;
    }

    // SAFETY: frameLength reflects how many frames the converter produced.
    let output_frames = unsafe { output_buffer.frameLength() } as usize;
    if output_frames == 0 {
        return ConversionOutcome::HeldTail;
    }

    // SAFETY: the target format is 32-bit float, so floatChannelData is
    // non-nil and points to `channelCount` pointers, each to `frameLength`
    // samples. The target format is mono, so channel zero is the whole signal.
    let channel_data = unsafe { output_buffer.floatChannelData() };
    let Some(channel_ptr) = NonNull::new(channel_data) else {
        return ConversionOutcome::Failed;
    };
    // SAFETY: channel_ptr points to at least one channel pointer.
    let channel_zero = unsafe { channel_ptr.as_ptr().read() };
    // SAFETY: channel_zero points to `output_frames` valid f32 samples; the
    // standard mono format is non-interleaved with stride 1.
    let channel_slice = unsafe { std::slice::from_raw_parts(channel_zero.as_ptr(), output_frames) };

    ConversionOutcome::Produced(mono_samples(channel_slice, output_frames))
}

/// The last tap-install line logged at info.
static LAST_TAP: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Returns whether `message` differs from the last line stored in `last`, and
/// stores it.
fn tap_is_new(last: &std::sync::Mutex<Option<String>>, message: &str) -> bool {
    let mut last = last
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.as_deref() == Some(message) {
        return false;
    }
    *last = Some(message.to_owned());
    true
}

/// Builds the tap-install log line.
///
/// Separate from the `log::info!` call so the whole line is testable. Renderer
/// tests alone pass even when the call site never uses the renderer. Per
/// Architectural Decision 9.
fn tap_installed_message(
    device: &InputDevice,
    channels: u32,
    rate: f64,
    interleaved: bool,
    format_name: &str,
) -> String {
    format!(
        "microphone tap installed (capture starts on mic-on): {}, \
         {channels} ch, {rate} Hz, interleaved={interleaved}, format={format_name}",
        render_fields(device)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_format_names_are_distinct_and_stable() {
        // This name separates two devices with the same channel count in the
        // log, such as an Int16 stereo microphone and an f32 stereo one. A
        // swapped arm would ship silently.
        assert_eq!(
            common_format_name(AVAudioCommonFormat::PCMFormatFloat32),
            "f32"
        );
        assert_eq!(
            common_format_name(AVAudioCommonFormat::PCMFormatFloat64),
            "f64"
        );
        assert_eq!(
            common_format_name(AVAudioCommonFormat::PCMFormatInt16),
            "i16"
        );
        assert_eq!(
            common_format_name(AVAudioCommonFormat::PCMFormatInt32),
            "i32"
        );
        assert_eq!(
            common_format_name(AVAudioCommonFormat::OtherFormat),
            "other"
        );
    }

    #[test]
    fn common_format_name_surfaces_unknown_values() {
        // A format AVFoundation adds later is the case worth seeing, so it
        // prints the discriminant rather than being folded into "other".
        assert_eq!(common_format_name(AVAudioCommonFormat(99)), "unknown(99)");
    }

    #[test]
    fn mono_samples_copies_channel_zero() {
        let channel = [0.1_f32, -0.2, 0.3, -0.4, 0.5];
        let result = mono_samples(&channel, 5);

        assert_eq!(result, vec![0.1_f32, -0.2, 0.3, -0.4, 0.5]);
    }

    #[test]
    fn mono_samples_respects_frame_count() {
        // The engine may hand back a buffer whose capacity exceeds the valid
        // frame count; only `frame_count` samples are real audio.
        let channel = [1.0_f32, 2.0, 3.0, 0.0, 0.0, 0.0];
        let result = mono_samples(&channel, 3);

        assert_eq!(result, vec![1.0_f32, 2.0, 3.0]);
    }

    #[test]
    fn mono_samples_clamps_overlong_frame_count() {
        // A frame count larger than the slice must not panic — clamp it.
        let channel = [1.0_f32, 2.0];
        let result = mono_samples(&channel, 99);

        assert_eq!(result, vec![1.0_f32, 2.0]);
    }

    #[test]
    fn mono_samples_empty_channel_gives_empty_vec() {
        let result = mono_samples(&[], 0);
        assert!(result.is_empty());
    }

    /// Run a synthetic 44.1 kHz mono buffer through `convert_to_mono_samples`
    /// with a real `AVAudioConverter`. Building an `AVAudioPCMBuffer` and an
    /// `AVAudioConverter` touches no hardware and triggers no TCC prompt —
    /// only an `AVAudioEngine`'s input node does — so this is a regular test.
    #[cfg(target_os = "macos")]
    #[test]
    fn convert_resamples_44100_to_48000() {
        autoreleasepool(|_| {
            let input_rate = 44_100u32;
            let input_frames = 4_410u32; // 0.1 s at 44.1 kHz

            // Synthetic 44.1 kHz mono f32 input format.
            // SAFETY: alloc yields a fresh AVAudioFormat; the standard
            // initializer returns nil only on failure, unwrapped below.
            let input_format = unsafe {
                AVAudioFormat::initStandardFormatWithSampleRate_channels(
                    AVAudioFormat::alloc(),
                    input_rate as f64,
                    CHANNEL_COUNT,
                )
            }
            .expect("44.1 kHz mono format should build");

            // Input buffer sized to hold exactly input_frames.
            // SAFETY: input_format is a valid PCM format; input_frames is a
            // non-zero frame count.
            let input_buffer = unsafe {
                AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
                    AVAudioPCMBuffer::alloc(),
                    &input_format,
                    input_frames,
                )
            }
            .expect("input buffer should allocate");

            // frameLength defaults to 0; the converter only reads frameLength
            // frames, so it must be set to the count of real samples.
            // SAFETY: input_frames <= frameCapacity.
            unsafe { input_buffer.setFrameLength(input_frames) };

            // Fill channel zero with a known constant.
            // SAFETY: the format is 32-bit float, so floatChannelData is
            // non-nil and points to one channel pointer (mono) to
            // frameLength f32 samples with stride 1.
            let channel = unsafe { input_buffer.floatChannelData() };
            let channel_zero = NonNull::new(channel)
                .expect("float channel data should be non-nil for an f32 format");
            // SAFETY: channel_zero points to at least one channel pointer.
            let samples_ptr = unsafe { channel_zero.as_ptr().read() };
            // SAFETY: samples_ptr points to input_frames valid, writable f32s.
            let samples = unsafe {
                std::slice::from_raw_parts_mut(samples_ptr.as_ptr(), input_frames as usize)
            };
            samples.fill(0.25_f32);

            // 48 kHz mono f32 target — the same target the production path uses.
            // SAFETY: alloc yields a fresh AVAudioFormat; unwrapped below.
            let target_format = unsafe {
                AVAudioFormat::initStandardFormatWithSampleRate_channels(
                    AVAudioFormat::alloc(),
                    SAMPLE_RATE as f64,
                    CHANNEL_COUNT,
                )
            }
            .expect("48 kHz mono format should build");

            // SAFETY: both formats are valid PCM formats.
            let converter = unsafe {
                AVAudioConverter::initFromFormat_toFormat(
                    AVAudioConverter::alloc(),
                    &input_format,
                    &target_format,
                )
            }
            .expect("44.1 -> 48 kHz converter should build");

            let out = convert_to_mono_samples(
                &converter,
                &target_format,
                &input_buffer,
                &AudioDropCounters::default(),
            )
            .into_produced()
            .expect("conversion should yield samples");

            assert!(!out.is_empty(), "converted output must not be empty");

            // A resampler is not exact frame-for-frame, so allow a tolerance
            // around the ideal scaled length.
            let expected = (input_frames as u64 * SAMPLE_RATE as u64 / input_rate as u64) as usize;
            let tolerance = expected / 10 + 64;
            assert!(
                out.len().abs_diff(expected) <= tolerance,
                "output length {} should be near {expected} (tolerance {tolerance})",
                out.len(),
            );
        });
    }

    /// `frameLength == 0` is the benign no-output case and must not count.
    #[cfg(target_os = "macos")]
    #[test]
    fn convert_reports_held_tail_for_a_zero_frame_buffer() {
        autoreleasepool(|_| {
            // SAFETY: alloc yields a fresh AVAudioFormat; unwrapped below.
            let format = unsafe {
                AVAudioFormat::initStandardFormatWithSampleRate_channels(
                    AVAudioFormat::alloc(),
                    SAMPLE_RATE as f64,
                    CHANNEL_COUNT,
                )
            }
            .expect("48 kHz mono format should build");
            // SAFETY: format is valid; 16 is a non-zero capacity.
            let input = unsafe {
                AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
                    AVAudioPCMBuffer::alloc(),
                    &format,
                    16,
                )
            }
            .expect("buffer should allocate");
            // Deliberately no setFrameLength — frameLength stays 0.
            // SAFETY: both formats are valid PCM formats.
            let converter = unsafe {
                AVAudioConverter::initFromFormat_toFormat(
                    AVAudioConverter::alloc(),
                    &format,
                    &format,
                )
            }
            .expect("identity converter should build");
            let counters = AudioDropCounters::default();

            let outcome = convert_to_mono_samples(&converter, &format, &input, &counters);

            assert_eq!(outcome, ConversionOutcome::HeldTail);
            assert_eq!(
                counters.snapshot().mic_convert_failed,
                0,
                "a zero-frame buffer is not a conversion failure"
            );
        });
    }

    #[test]
    fn into_produced_keeps_only_samples() {
        assert_eq!(
            ConversionOutcome::Produced(vec![0.5]).into_produced(),
            Some(vec![0.5])
        );
        assert_eq!(ConversionOutcome::HeldTail.into_produced(), None);
        assert_eq!(ConversionOutcome::Failed.into_produced(), None);
    }

    /// Build a mono f32 buffer of `frames` samples of a 997 Hz sine wave, at
    /// `format`'s sample rate, where sample `n` carries the wave value for
    /// absolute frame index `first_frame + n`. Building chunks from one
    /// contiguous waveform this way lets a test feed the same signal whole or in
    /// pieces.
    #[cfg(target_os = "macos")]
    fn make_sine_buffer(
        format: &AVAudioFormat,
        frames: u32,
        first_frame: u32,
    ) -> Retained<AVAudioPCMBuffer> {
        assert!(
            frames > 0,
            "make_sine_buffer requires a non-zero frame count"
        );

        // SAFETY: format is a valid PCM format; frames is a non-zero count.
        let buffer = unsafe {
            AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
                AVAudioPCMBuffer::alloc(),
                format,
                frames,
            )
        }
        .expect("buffer should allocate");

        // SAFETY: frames <= frameCapacity.
        unsafe { buffer.setFrameLength(frames) };

        // SAFETY: a 32-bit float format, so floatChannelData is non-nil and points
        // to one channel pointer (mono) to `frames` writable f32 samples.
        let channel = unsafe { buffer.floatChannelData() };
        let channel_zero =
            NonNull::new(channel).expect("float channel data should be non-nil for an f32 format");
        // SAFETY: channel_zero points to at least one channel pointer.
        let samples_ptr = unsafe { channel_zero.as_ptr().read() };
        // SAFETY: samples_ptr points to `frames` valid, writable f32 samples.
        let samples =
            unsafe { std::slice::from_raw_parts_mut(samples_ptr.as_ptr(), frames as usize) };

        // SAFETY: sampleRate is a plain property read.
        let rate = unsafe { format.sampleRate() } as f32;
        for (n, sample) in samples.iter_mut().enumerate() {
            let frame = (first_frame as usize + n) as f32;
            *sample = (2.0 * std::f32::consts::PI * 997.0 * frame / rate).sin() * 0.5;
        }

        buffer
    }

    /// Feeds one sine wave through `convert_to_mono_samples` two ways — as a
    /// single 44.1 kHz buffer, and as two chunks through one shared converter —
    /// and asserts the results match. Under the old per-buffer `EndOfStream` the
    /// chunked path restarts resampling at the chunk boundary and the outputs
    /// diverge at the seam; with `NoDataNow` the shared converter keeps its
    /// resampler state and the two paths agree.
    ///
    /// The probe is 997 Hz: not a divisor of the 4410-frame chunk length, so the
    /// chunk seam never lands on a cycle boundary and the whole waveform stays
    /// diagnostic.
    ///
    /// Builds only `AVAudioPCMBuffer`/`AVAudioConverter` objects — no
    /// `AVAudioEngine` — so it touches no hardware and triggers no TCC prompt.
    #[cfg(target_os = "macos")]
    #[test]
    fn convert_resamples_continuously_across_chunks() {
        autoreleasepool(|_| {
            const CHUNK: u32 = 4_410; // 0.1 s at 44.1 kHz
            const TOTAL: u32 = CHUNK * 2; // 0.2 s

            // 44.1 kHz mono f32 input format and the 48 kHz mono f32 target.
            // SAFETY: alloc yields a fresh AVAudioFormat; the standard
            // initializer returns nil only on failure, unwrapped below.
            let input_format = unsafe {
                AVAudioFormat::initStandardFormatWithSampleRate_channels(
                    AVAudioFormat::alloc(),
                    44_100.0,
                    CHANNEL_COUNT,
                )
            }
            .expect("44.1 kHz mono format should build");
            // SAFETY: as above.
            let target_format = unsafe {
                AVAudioFormat::initStandardFormatWithSampleRate_channels(
                    AVAudioFormat::alloc(),
                    SAMPLE_RATE as f64,
                    CHANNEL_COUNT,
                )
            }
            .expect("48 kHz mono format should build");

            // Single-shot: the whole signal through one fresh converter.
            let full = make_sine_buffer(&input_format, TOTAL, 0);
            // SAFETY: both formats are valid PCM formats.
            let single_converter = unsafe {
                AVAudioConverter::initFromFormat_toFormat(
                    AVAudioConverter::alloc(),
                    &input_format,
                    &target_format,
                )
            }
            .expect("converter should build");
            let single = convert_to_mono_samples(
                &single_converter,
                &target_format,
                &full,
                &AudioDropCounters::default(),
            )
            .into_produced()
            .expect("single-shot conversion should yield samples");

            // Chunked: the same signal in two halves through ONE shared converter.
            let chunk0 = make_sine_buffer(&input_format, CHUNK, 0);
            let chunk1 = make_sine_buffer(&input_format, CHUNK, CHUNK);
            // SAFETY: both formats are valid PCM formats.
            let chunk_converter = unsafe {
                AVAudioConverter::initFromFormat_toFormat(
                    AVAudioConverter::alloc(),
                    &input_format,
                    &target_format,
                )
            }
            .expect("converter should build");
            let mut chunked = convert_to_mono_samples(
                &chunk_converter,
                &target_format,
                &chunk0,
                &AudioDropCounters::default(),
            )
            .into_produced()
            .expect("chunk 0 conversion should yield samples");
            chunked.extend(
                convert_to_mono_samples(
                    &chunk_converter,
                    &target_format,
                    &chunk1,
                    &AudioDropCounters::default(),
                )
                .into_produced()
                .expect("chunk 1 conversion should yield samples"),
            );

            // Continuity at the API level means: every frame the chunked path
            // emits matches the single-shot path's same frame index. We compare
            // on `chunked.len()` because the chunked path emits fewer total
            // frames — each `convertToBuffer:` call under `NoDataNow` keeps a
            // larger filter tail inside the converter than the single-shot path
            // does. That tail is not lost: in production the next tap buffer
            // flushes it. The API-level continuity claim is an identical
            // overlap, not matching totals.
            assert!(
                !chunked.is_empty(),
                "chunked path produced no samples — the second tap buffer was rejected",
            );
            assert!(
                chunked.len() <= single.len(),
                "chunked ({}) emitted more frames than single ({}) — unexpected",
                chunked.len(),
                single.len(),
            );

            for i in 0..chunked.len() {
                let diff = (single[i] - chunked[i]).abs();
                assert!(
                    diff < 1e-5,
                    "single-shot and chunked output diverge at frame {i} \
                     (single={}, chunked={}, diff={diff}) — the resampler \
                     restarted at the chunk seam",
                    single[i],
                    chunked[i],
                );
            }

            // Sanity bound on the converter's held-back tail. Single-shot holds
            // back ~18 frames; the chunked path holds back roughly two calls'
            // worth (the last call's tail plus residue carried across the first
            // call's NoDataNow), so it is the larger of the two. Bound it
            // loosely so a regression that drops a lot more is still caught.
            let ideal = (TOTAL as u64 * SAMPLE_RATE as u64 / 44_100) as usize;
            let single_shortfall = ideal.saturating_sub(single.len());
            let chunked_shortfall = ideal.saturating_sub(chunked.len());
            println!(
                "continuity test: single shortfall = {single_shortfall}, \
                 chunked shortfall = {chunked_shortfall} frames",
            );
            assert!(
                chunked_shortfall < 1024,
                "chunked path held back {chunked_shortfall} frames — far more than \
                 the expected cross-chunk filter tail",
            );
        });
    }

    /// Runs a 48 kHz mono f32 signal through `convert_to_mono_samples` with a
    /// 48 kHz→48 kHz converter — the identity passthrough a 48 kHz microphone
    /// hits. The converter does no resampling, so the output must equal the input.
    /// Guards that the `NoDataNow` input-block signal does not regress the
    /// passthrough path (requirement R2).
    ///
    /// Builds only `AVAudioPCMBuffer`/`AVAudioConverter` objects — no
    /// `AVAudioEngine` — so it touches no hardware and triggers no TCC prompt.
    #[cfg(target_os = "macos")]
    #[test]
    fn convert_passes_48000_through_unchanged() {
        autoreleasepool(|_| {
            const FRAMES: u32 = 4_800; // 0.1 s at 48 kHz

            // 48 kHz mono f32 — both the input and the target. An AVAudioConverter
            // between identical formats is an identity passthrough.
            // SAFETY: alloc yields a fresh AVAudioFormat; the standard initializer
            // returns nil only on failure, unwrapped below.
            let format = unsafe {
                AVAudioFormat::initStandardFormatWithSampleRate_channels(
                    AVAudioFormat::alloc(),
                    SAMPLE_RATE as f64,
                    CHANNEL_COUNT,
                )
            }
            .expect("48 kHz mono format should build");

            let input = make_sine_buffer(&format, FRAMES, 0);

            // Read the input samples back for comparison before converting.
            // SAFETY: a 32-bit float format — floatChannelData is non-nil, one
            // channel pointer to FRAMES f32 samples.
            let channel = unsafe { input.floatChannelData() };
            let channel_zero = NonNull::new(channel).expect("float channel data should be non-nil");
            // SAFETY: channel_zero points to at least one channel pointer.
            let samples_ptr = unsafe { channel_zero.as_ptr().read() };
            // SAFETY: samples_ptr points to FRAMES valid f32 samples.
            let expected: Vec<f32> =
                unsafe { std::slice::from_raw_parts(samples_ptr.as_ptr(), FRAMES as usize) }
                    .to_vec();

            // SAFETY: both formats are valid PCM formats.
            let converter = unsafe {
                AVAudioConverter::initFromFormat_toFormat(
                    AVAudioConverter::alloc(),
                    &format,
                    &format,
                )
            }
            .expect("identity converter should build");

            let out =
                convert_to_mono_samples(&converter, &format, &input, &AudioDropCounters::default())
                    .into_produced()
                    .expect("identity conversion should yield samples");

            // The converter holds back its internal-block tail under NoDataNow
            // (same behavior as the resampling case — see the continuity test).
            // A single call never emits more than the input length; the held-back
            // remainder flushes on the next tap buffer in production. The
            // API-level identity claim is: every emitted sample matches the
            // corresponding input sample exactly.
            assert!(!out.is_empty(), "identity passthrough produced no samples",);
            assert!(
                out.len() <= FRAMES as usize,
                "identity passthrough emitted {} frames, more than the {FRAMES} input",
                out.len(),
            );
            let shortfall = (FRAMES as usize).saturating_sub(out.len());
            println!("identity passthrough: held-back tail = {shortfall} frames");
            assert!(
                shortfall < 1024,
                "identity passthrough held back {shortfall} frames — far more than \
                 the expected single-call filter tail",
            );
            for (i, (got, want)) in out.iter().zip(expected.iter()).enumerate() {
                assert!(
                    (got - want).abs() < 1e-6,
                    "identity passthrough changed frame {i}: got {got}, want {want}",
                );
            }
        });
    }

    /// Runs a 48 kHz **stereo** f32 buffer through `convert_to_mono_samples`
    /// and asserts the output is channel 0 verbatim — not an average of the two
    /// channels. This pins the claim the module doc makes about `AVAudioConverter`
    /// with no `channelMap` set, which CHR-24 measured on real hardware.
    ///
    /// The channels carry distinct constants, so all three plausible behaviours
    /// are distinguishable: channel 0 selection yields `CH0`, channel 1 selection
    /// yields `CH1`, and a downmix yields their mean. Both constants are exact in
    /// f32, so the comparison is exact.
    ///
    /// This pins the deinterleaved-f32 stereo case, which is what the device in
    /// the guide's sample log delivers. Interleaved and Int16 stereo take a
    /// different converter configuration; CHR-24 covered those on real hardware.
    ///
    /// Builds only `AVAudioPCMBuffer`/`AVAudioConverter` objects — no
    /// `AVAudioEngine` — so it touches no hardware and triggers no TCC prompt.
    #[cfg(target_os = "macos")]
    #[test]
    fn convert_selects_channel_zero_from_stereo() {
        autoreleasepool(|_| {
            const FRAMES: u32 = 4_800; // 0.1 s at 48 kHz
            const CH0: f32 = 0.25;
            const CH1: f32 = -0.75;
            const MEAN: f32 = (CH0 + CH1) / 2.0;

            // SAFETY: alloc yields a fresh AVAudioFormat; the standard initializer
            // returns nil only on failure, unwrapped below.
            let input_format = unsafe {
                AVAudioFormat::initStandardFormatWithSampleRate_channels(
                    AVAudioFormat::alloc(),
                    SAMPLE_RATE as f64,
                    2,
                )
            }
            .expect("48 kHz stereo format should build");

            // The plane writes below index floatChannelData directly, which is
            // only valid for a deinterleaved f32 layout. That is what the
            // standard initializer documents and what production relies on at
            // the converter's target format, but assert it rather than trust
            // it: a layout change would corrupt memory instead of failing.
            // SAFETY: the three unsafe reads below are plain property reads on
            // a valid format.
            assert_eq!(
                unsafe { input_format.commonFormat() },
                AVAudioCommonFormat::PCMFormatFloat32,
                "stereo input must be f32 for the floatChannelData writes",
            );
            assert!(
                !unsafe { input_format.isInterleaved() },
                "stereo input must be deinterleaved — one plane per channel",
            );
            assert_eq!(
                unsafe { input_format.channelCount() },
                2,
                "input format must be stereo",
            );

            // The production target: 48 kHz mono, same rate as the input, so the
            // converter does no resampling and only reduces channels.
            // SAFETY: alloc yields a fresh AVAudioFormat; the standard
            // initializer returns nil only on failure, unwrapped below.
            let target_format = unsafe {
                AVAudioFormat::initStandardFormatWithSampleRate_channels(
                    AVAudioFormat::alloc(),
                    SAMPLE_RATE as f64,
                    CHANNEL_COUNT,
                )
            }
            .expect("48 kHz mono format should build");

            // SAFETY: input_format is valid; FRAMES is non-zero.
            let input = unsafe {
                AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
                    AVAudioPCMBuffer::alloc(),
                    &input_format,
                    FRAMES,
                )
            }
            .expect("stereo buffer should allocate");
            // SAFETY: FRAMES <= frameCapacity.
            unsafe { input.setFrameLength(FRAMES) };

            // SAFETY: an f32 format, so floatChannelData is non-nil and points to
            // two channel pointers, each to FRAMES writable samples.
            let data = unsafe { input.floatChannelData() };
            let planes = NonNull::new(data).expect("float channel data should be non-nil");
            for (channel, value) in [(0usize, CH0), (1, CH1)] {
                // SAFETY: channel < channelCount; the plane holds FRAMES f32s.
                let plane = unsafe { planes.as_ptr().add(channel).read() };
                // SAFETY: plane points to FRAMES valid, writable f32 samples.
                let samples =
                    unsafe { std::slice::from_raw_parts_mut(plane.as_ptr(), FRAMES as usize) };
                samples.fill(value);
            }

            // SAFETY: both formats are valid PCM formats.
            let converter = unsafe {
                AVAudioConverter::initFromFormat_toFormat(
                    AVAudioConverter::alloc(),
                    &input_format,
                    &target_format,
                )
            }
            .expect("stereo-to-mono converter should build");

            let out = convert_to_mono_samples(
                &converter,
                &target_format,
                &input,
                &AudioDropCounters::default(),
            )
            .into_produced()
            .expect("stereo-to-mono conversion should yield samples");

            // into_produced() already rejects a zero-frame result, so the real
            // risk is a truncated one: both channels are DC constants, so a
            // single emitted frame would satisfy every value assertion below.
            // Same rate in and out, so only the converter's filter tail is held
            // back — the same bound the identity passthrough test uses.
            assert!(
                out.len() <= FRAMES as usize,
                "stereo conversion emitted {} frames, more than the {FRAMES} input",
                out.len(),
            );
            let shortfall = (FRAMES as usize).saturating_sub(out.len());
            assert!(
                shortfall < 1024,
                "stereo conversion emitted {} of {FRAMES} frames — held back \
                 {shortfall}, far more than the expected filter tail",
                out.len(),
            );
            for (i, got) in out.iter().enumerate() {
                assert_eq!(
                    *got, CH0,
                    "frame {i}: expected channel 0 ({CH0}) verbatim, got {got} \
                     (channel 1 is {CH1}, their mean is {MEAN})",
                );
            }
        });
    }

    /// Constructs `MicrophoneCapture`, starts and stops it, and checks that
    /// `is_running` tracks the engine state. Needs a real Mac microphone, so
    /// it is `#[ignore]`d — run manually with
    /// `cargo test -p chronicle-audio mic_capture -- --ignored`.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires a real microphone; run manually"]
    fn mic_capture_start_stop() {
        let (tx, _rx) = std::sync::mpsc::sync_channel::<AudioMessage>(64);
        let mic = MicrophoneCapture::new(tx, Arc::new(AudioDropCounters::default()))
            .expect("microphone setup should succeed");

        assert!(!mic.is_running(), "engine should not run before start()");

        mic.start().expect("start should succeed");
        assert!(mic.is_running(), "engine should run after start()");

        mic.stop().expect("stop should succeed");
        assert!(!mic.is_running(), "engine should not run after stop()");
    }
    #[test]
    fn tap_installed_message_puts_device_before_format() {
        let device = InputDevice {
            name: Some("Yeti".to_string()),
            uid: Some("U1".to_string()),
        };
        let message = tap_installed_message(&device, 2, 48000.0, false, "f32");
        let device_at = message.find("device_name=").expect("device fields");
        let channels_at = message.find("2 ch").expect("channel count");
        assert!(
            device_at < channels_at,
            "device fields must precede the format fields: {message}"
        );
    }

    #[test]
    fn tap_installed_message_keeps_format_fields_when_the_lookup_failed() {
        let device = InputDevice {
            name: None,
            uid: None,
        };
        let message = tap_installed_message(&device, 1, 44100.0, true, "i16");
        assert!(message.contains(r#"device_name="unknown""#), "{message}");
        assert!(message.contains("1 ch"), "{message}");
        assert!(message.contains("44100 Hz"), "{message}");
        assert!(message.contains("interleaved=true"), "{message}");
        assert!(message.contains("format=i16"), "{message}");
    }

    #[test]
    fn a_repeat_tap_line_is_not_new() {
        let last = std::sync::Mutex::new(None);
        assert!(tap_is_new(&last, "tap a"));
        assert!(!tap_is_new(&last, "tap a"));
        assert!(tap_is_new(&last, "tap b"));
        assert!(tap_is_new(&last, "tap a"));
    }

    #[test]
    fn tap_installed_message_matches_the_expected_line() {
        let device = InputDevice {
            name: Some("Yeti".to_string()),
            uid: Some("U1".to_string()),
        };
        assert_eq!(
            tap_installed_message(&device, 2, 48000.0, false, "f32"),
            "microphone tap installed (capture starts on mic-on): \
             device_name=\"Yeti\" device_uid=\"U1\", \
             2 ch, 48000 Hz, interleaved=false, format=f32"
        );
    }
}
