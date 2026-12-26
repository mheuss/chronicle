//! macOS TCC permission checks for the daemon.
//!
//! The boot read sets the initial Screen Recording gate. After boot, every
//! decision uses a fresh helper read (`--permission-status`, ADR-022).
//! A running process keeps its first answer. Neither read ever stops the
//! daemon.

use objc2_foundation::NSString;

use crate::limited_log::LimitedLog;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// Screen recording permission status.
///
/// `CGPreflightScreenCaptureAccess` returns `false` for both "denied" and
/// "not yet determined", so we collapse them into `Denied`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenRecordingStatus {
    Authorized,
    Denied,
}

/// Microphone authorization status from AVFoundation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicrophoneStatus {
    /// User has granted access.
    Authorized,
    /// User has explicitly denied access.
    Denied,
    /// Never prompted — can be requested later by the UI.
    NotDetermined,
    /// System-level restriction (parental controls, MDM).
    Restricted,
}

// ---------------------------------------------------------------------------
// FFI
// ---------------------------------------------------------------------------

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
}

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {
    static AVMediaTypeAudio: &'static NSString;
}

// ---------------------------------------------------------------------------
// Checks
// ---------------------------------------------------------------------------

pub(crate) fn check_screen_recording() -> ScreenRecordingStatus {
    let authorized = unsafe { CGPreflightScreenCaptureAccess() };
    if authorized {
        ScreenRecordingStatus::Authorized
    } else {
        ScreenRecordingStatus::Denied
    }
}

pub(crate) fn check_microphone() -> MicrophoneStatus {
    let status: isize = unsafe {
        objc2::msg_send![
            objc2::class!(AVCaptureDevice),
            authorizationStatusForMediaType: AVMediaTypeAudio
        ]
    };
    match status {
        0 => MicrophoneStatus::NotDetermined, // AVAuthorizationStatusNotDetermined
        1 => MicrophoneStatus::Restricted,    // AVAuthorizationStatusRestricted
        2 => MicrophoneStatus::Denied,        // AVAuthorizationStatusDenied
        3 => MicrophoneStatus::Authorized,    // AVAuthorizationStatusAuthorized
        _ => {
            #[expect(
                clippy::disallowed_macros,
                reason = "only the one-shot permission helper process reads it, and that process exits before a logger is set up"
            )]
            {
                log::warn!("Unknown AVAuthorizationStatus value: {status}");
            }
            MicrophoneStatus::Denied
        }
    }
}

/// One permission read taken through the helper process (design §1.3).
/// `Unavailable` means the read failed, and no caller treats it as a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionRead {
    Authorized,
    NotDetermined,
    Denied,
    Restricted,
    Unavailable,
}

impl PermissionRead {
    /// Parse one helper output word. Anything else is `Unavailable`.
    pub(crate) fn from_word(word: &str) -> Self {
        match word.trim() {
            "authorized" => Self::Authorized,
            "denied" => Self::Denied,
            "not_determined" => Self::NotDetermined,
            "restricted" => Self::Restricted,
            _ => Self::Unavailable,
        }
    }

    /// The helper's output word, the inverse of `from_word`.
    pub(crate) fn as_word(self) -> &'static str {
        match self {
            Self::Authorized => "authorized",
            Self::Denied => "denied",
            Self::NotDetermined => "not_determined",
            Self::Restricted => "restricted",
            Self::Unavailable => "unavailable",
        }
    }
}

impl From<MicrophoneStatus> for PermissionRead {
    fn from(status: MicrophoneStatus) -> Self {
        match status {
            MicrophoneStatus::Authorized => Self::Authorized,
            MicrophoneStatus::Denied => Self::Denied,
            MicrophoneStatus::NotDetermined => Self::NotDetermined,
            MicrophoneStatus::Restricted => Self::Restricted,
        }
    }
}

impl From<ScreenRecordingStatus> for PermissionRead {
    fn from(status: ScreenRecordingStatus) -> Self {
        match status {
            ScreenRecordingStatus::Authorized => Self::Authorized,
            ScreenRecordingStatus::Denied => Self::Denied,
        }
    }
}

/// The helper's name for the Screen Recording permission.
pub(crate) const SCREEN_RECORDING: &str = "screen-recording";

/// The helper's name for the microphone permission.
pub(crate) const MICROPHONE: &str = "microphone";

/// The helper flag. A process spawned with it reads its permission fresh,
/// and TCC attributes the read to the process that spawned it.
pub(crate) const STATUS_FLAG: &str = "--permission-status";

/// Handle `--permission-status <name>`. Returns `None` when the flag is
/// absent, so the daemon starts as usual. Otherwise returns the exit code:
/// 0 after printing one word, 1 when the word could not be written, and 2 for
/// a missing or unknown name or any extra argument.
pub(crate) fn run_status_command<I, W>(
    args: I,
    out: &mut W,
    read_microphone: impl FnOnce() -> MicrophoneStatus,
    read_screen_recording: impl FnOnce() -> ScreenRecordingStatus,
) -> Option<u8>
where
    I: IntoIterator<Item = String>,
    W: std::io::Write,
{
    let mut args = args.into_iter();
    if args.next().as_deref() != Some(STATUS_FLAG) {
        return None;
    }
    let (Some(name), None) = (args.next(), args.next()) else {
        return Some(2);
    };
    let read = match name.as_str() {
        MICROPHONE => PermissionRead::from(read_microphone()),
        SCREEN_RECORDING => PermissionRead::from(read_screen_recording()),
        _ => return Some(2),
    };
    match writeln!(out, "{}", read.as_word()).and_then(|()| out.flush()) {
        Ok(()) => Some(0),
        Err(_) => Some(1),
    }
}

/// Longest wait for one helper read (design N9).
pub(crate) const HELPER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// The microphone permission as a fresh helper process reads it. A running
/// process's own read goes stale (design §1.3), so every gate input comes
/// from here.
pub(crate) fn fresh_microphone_status() -> PermissionRead {
    fresh_status(MICROPHONE, &MICROPHONE_HELPER)
}

/// The Screen Recording permission as a fresh helper process reads it (design §2).
/// `CGPreflightScreenCaptureAccess` keeps its first answer in a running process.
/// The daemon never decides on its own read after boot.
pub(crate) fn fresh_screen_recording_status() -> PermissionRead {
    fresh_status(SCREEN_RECORDING, &SCREEN_RECORDING_HELPER)
}

/// Each permission's helper lines share one limiter for the process (ADR-029).
static MICROPHONE_HELPER: LimitedLog = LimitedLog::new(module_path!());
static SCREEN_RECORDING_HELPER: LimitedLog = LimitedLog::new(module_path!());

fn fresh_status(name: &str, limit: &LimitedLog) -> PermissionRead {
    match std::env::current_exe() {
        Ok(exe) => fresh_status_with(&exe, name, &run_helper, limit),
        Err(e) => {
            limit.failed(
                log::Level::Warn,
                format_args!("permission helper: current_exe failed: {e}"),
            );
            PermissionRead::Unavailable
        }
    }
}

/// Why a helper read failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum HelperError {
    #[error("it didn't launch: {0}")]
    Launch(std::io::Error),
    #[error("it was still running after {0:?}")]
    Timeout(std::time::Duration),
    #[error("it ended with {0}")]
    BadExit(std::process::ExitStatus),
    #[error("its exit or output couldn't be read: {0}")]
    Unreadable(std::io::Error),
    #[error("its output wasn't a permission word")]
    UnexpectedOutput,
}

/// Spawns the helper and returns its stdout.
/// `run_helper` is the production runner; tests pass a stub.
pub(crate) type HelperRunner<'a> =
    dyn Fn(&std::path::Path, &[&str], std::time::Duration) -> Result<String, HelperError> + 'a;

/// Run the helper through `run` and parse its answer. Any failure is
/// `Unavailable`.
pub(crate) fn fresh_status_with(
    exe: &std::path::Path,
    name: &str,
    run: &HelperRunner<'_>,
    limit: &LimitedLog,
) -> PermissionRead {
    match helper_read(exe, name, run) {
        Ok(read) => {
            limit.recovered(format_args!("permission helper answers again for {name}"));
            read
        }
        Err(e) => {
            limit.failed(
                log::Level::Warn,
                format_args!("permission helper: no answer for {name}: {e}"),
            );
            PermissionRead::Unavailable
        }
    }
}

fn helper_read(
    exe: &std::path::Path,
    name: &str,
    run: &HelperRunner<'_>,
) -> Result<PermissionRead, HelperError> {
    let out = run(exe, &[STATUS_FLAG, name], HELPER_TIMEOUT)?;
    match PermissionRead::from_word(&out) {
        PermissionRead::Unavailable => Err(HelperError::UnexpectedOutput),
        read => Ok(read),
    }
}

/// Spawn `exe` with `args` and return its stdout after a zero exit. A child
/// still running at `timeout` is killed and reaped.
/// `timeout` bounds the child's exit only, so `exe` must start no children of
/// its own and write little output, as `--permission-status` does.
pub(crate) fn run_helper(
    exe: &std::path::Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> Result<String, HelperError> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut child = crate::child_process::spawn(
        Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .map_err(HelperError::Launch)?;
    let deadline = std::time::Instant::now() + timeout;
    let failure = loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let mut out = String::new();
                let mut stdout = child.stdout.take().expect("stdout is piped");
                stdout
                    .read_to_string(&mut out)
                    .map_err(HelperError::Unreadable)?;
                return Ok(out);
            }
            Ok(Some(status)) => return Err(HelperError::BadExit(status)),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => break HelperError::Timeout(timeout),
            Err(e) => break HelperError::Unreadable(e),
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    Err(failure)
}

// ---------------------------------------------------------------------------
// Preflight
// ---------------------------------------------------------------------------

/// What the daemon read at boot (ADR-022). Only `screen` sets a gate.
/// `mic` is logged and seeds the first `Status`.
pub struct BootPermissions {
    /// In-process read. Fresh, because the process has just started.
    pub screen: ScreenRecordingStatus,
    /// Helper read, the same source as the mic gate, so the first `Status`
    /// agrees with it.
    pub mic: PermissionRead,
}

/// Read both permissions at boot and log them. Never fails: a missing
/// Screen Recording grant gates capture instead of stopping the daemon
/// (design AD1).
pub fn preflight() -> BootPermissions {
    preflight_with(check_screen_recording, fresh_microphone_status)
}

fn preflight_with(
    read_screen: impl FnOnce() -> ScreenRecordingStatus,
    read_mic: impl FnOnce() -> PermissionRead,
) -> BootPermissions {
    let screen = read_screen();
    let mic = read_mic();
    #[expect(clippy::disallowed_macros, reason = "once, at startup preflight")]
    {
        log::info!("Microphone permission: {mic:?}");
    }
    match screen {
        ScreenRecordingStatus::Authorized => {
            #[expect(clippy::disallowed_macros, reason = "once, at startup preflight")]
            {
                log::info!("Screen recording permission: Authorized");
            }
        }
        ScreenRecordingStatus::Denied => {
            #[expect(clippy::disallowed_macros, reason = "once, at startup preflight")]
            {
                log::warn!(
                    "Screen recording permission: Denied — capture stays off until it is granted"
                );
            }
        }
    }
    BootPermissions { screen, mic }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::{Duration, Instant};

    #[test]
    fn a_lasting_helper_failure_logs_once_then_its_recovery() {
        let limit = LimitedLog::new(module_path!());
        let fails = |_: &Path, _: &[&str], _: Duration| Err(HelperError::UnexpectedOutput);
        let answers = |_: &Path, _: &[&str], _: Duration| Ok("authorized\n".to_string());
        let log = crate::test_log::start();
        for _ in 0..200 {
            fresh_status_with(Path::new("/unused"), "microphone", &fails, &limit);
        }
        fresh_status_with(Path::new("/unused"), "microphone", &answers, &limit);
        let lines = log.take();
        let warns = crate::test_log::matching(&lines, log::Level::Warn, "permission helper");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert_eq!(
            warns[0].text,
            "permission helper: no answer for microphone: its output wasn't a permission word"
        );
        let infos =
            crate::test_log::matching(&lines, log::Level::Info, "permission helper answers again");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(
            infos[0].text,
            "permission helper answers again for microphone after 200 failures"
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[test]
    fn preflight_takes_the_mic_from_the_fresh_reader() {
        let boot = preflight_with(
            || ScreenRecordingStatus::Denied,
            || PermissionRead::NotDetermined,
        );
        assert_eq!(boot.screen, ScreenRecordingStatus::Denied);
        assert_eq!(boot.mic, PermissionRead::NotDetermined);
    }

    fn answer(
        out: Option<&'static str>,
    ) -> impl Fn(&Path, &[&str], Duration) -> Result<String, HelperError> {
        move |_, _, timeout| out.map(str::to_string).ok_or(HelperError::Timeout(timeout))
    }

    #[test]
    fn fresh_status_parses_each_word() {
        let exe = Path::new("/unused");
        assert_eq!(
            fresh_status_with(
                exe,
                "microphone",
                &answer(Some("authorized\n")),
                &LimitedLog::new(module_path!())
            ),
            PermissionRead::Authorized
        );
        assert_eq!(
            fresh_status_with(
                exe,
                "microphone",
                &answer(Some("denied\n")),
                &LimitedLog::new(module_path!())
            ),
            PermissionRead::Denied
        );
        assert_eq!(
            fresh_status_with(
                exe,
                "microphone",
                &answer(Some("not_determined\n")),
                &LimitedLog::new(module_path!())
            ),
            PermissionRead::NotDetermined
        );
        assert_eq!(
            fresh_status_with(
                exe,
                "microphone",
                &answer(Some("restricted\n")),
                &LimitedLog::new(module_path!())
            ),
            PermissionRead::Restricted
        );
    }

    #[test]
    fn fresh_status_fails_closed() {
        let exe = Path::new("/unused");
        // No answer (spawn error, timeout, non-zero exit) and unknown output
        // are both Unavailable. Neither falls back to the in-process read.
        assert_eq!(
            fresh_status_with(
                exe,
                "microphone",
                &answer(None),
                &LimitedLog::new(module_path!())
            ),
            PermissionRead::Unavailable
        );
        assert_eq!(
            fresh_status_with(
                exe,
                "microphone",
                &answer(Some("yes\n")),
                &LimitedLog::new(module_path!())
            ),
            PermissionRead::Unavailable
        );
    }

    #[test]
    fn fresh_status_passes_the_flag_and_name() {
        let seen = std::cell::RefCell::new(Vec::new());
        let run = |_: &Path, args: &[&str], timeout: Duration| {
            seen.borrow_mut().extend(args.iter().map(|s| s.to_string()));
            assert_eq!(timeout, HELPER_TIMEOUT);
            Ok("authorized".to_string())
        };
        fresh_status_with(
            Path::new("/unused"),
            "microphone",
            &run,
            &LimitedLog::new(module_path!()),
        );
        assert_eq!(*seen.borrow(), vec!["--permission-status", "microphone"]);
    }

    #[test]
    fn run_helper_returns_stdout_on_success() {
        let out = run_helper(
            Path::new("/bin/echo"),
            &["authorized"],
            Duration::from_secs(30),
        );
        assert_eq!(out.unwrap(), "authorized\n");
    }

    #[test]
    fn run_helper_names_a_launch_error() {
        let missing = Path::new("/no/such/helper");
        let e = run_helper(missing, &[], Duration::from_secs(1)).unwrap_err();
        assert!(matches!(e, HelperError::Launch(_)), "{e:?}");
        assert!(e.to_string().starts_with("it didn't launch: "), "{e}");
    }

    #[test]
    fn run_helper_names_a_nonzero_exit() {
        let fails = Path::new("/usr/bin/false");
        let e = run_helper(fails, &[], Duration::from_secs(30)).unwrap_err();
        assert!(matches!(e, HelperError::BadExit(_)), "{e:?}");
        assert_eq!(e.to_string(), "it ended with exit status: 1");
    }

    #[test]
    fn run_helper_names_unreadable_output() {
        let printf = Path::new("/usr/bin/printf");
        let e = run_helper(printf, &["secret\\377"], Duration::from_secs(30)).unwrap_err();
        assert!(matches!(e, HelperError::Unreadable(_)), "{e:?}");
        assert!(!format!("{e} {e:?}").contains("secret"), "{e:?}");
    }

    #[test]
    fn helper_read_names_unexpected_output() {
        for word in ["", "yes\n", "unavailable\n"] {
            let e = helper_read(Path::new("/unused"), "microphone", &answer(Some(word)));
            let e = e.unwrap_err();
            assert!(matches!(e, HelperError::UnexpectedOutput), "{word:?}");
            assert_eq!(e.to_string(), "its output wasn't a permission word");
        }
    }

    #[test]
    fn run_helper_kills_a_slow_helper_at_the_timeout() {
        let start = Instant::now();
        let e = run_helper(Path::new("/bin/sleep"), &["60"], Duration::from_millis(100));
        let e = e.unwrap_err();
        assert!(matches!(e, HelperError::Timeout(_)), "{e:?}");
        assert_eq!(e.to_string(), "it was still running after 100ms");
        assert!(start.elapsed() < Duration::from_secs(30));
    }

    fn run(args: &[&str]) -> (Option<u8>, String) {
        run_with(args, MicrophoneStatus::Authorized)
    }

    fn run_with(args: &[&str], status: MicrophoneStatus) -> (Option<u8>, String) {
        let mut out = Vec::new();
        let code = run_status_command(
            args.iter().map(|s| s.to_string()),
            &mut out,
            || status,
            || ScreenRecordingStatus::Denied,
        );
        (code, String::from_utf8(out).unwrap())
    }

    #[test]
    fn status_command_screen_recording_prints_the_reader_word() {
        assert_eq!(
            run(&["--permission-status", "screen-recording"]),
            (Some(0), "denied\n".to_string())
        );
    }

    #[test]
    fn screen_recording_status_maps_to_its_read() {
        assert_eq!(
            PermissionRead::from(ScreenRecordingStatus::Authorized),
            PermissionRead::Authorized
        );
        assert_eq!(
            PermissionRead::from(ScreenRecordingStatus::Denied),
            PermissionRead::Denied
        );
    }

    #[test]
    fn fresh_screen_status_uses_its_own_name() {
        let seen = std::cell::RefCell::new(Vec::new());
        let run = |_: &Path, args: &[&str], _: Duration| {
            seen.borrow_mut().extend(args.iter().map(|s| s.to_string()));
            Ok("denied\n".to_string())
        };
        let read = fresh_status_with(
            Path::new("/unused"),
            SCREEN_RECORDING,
            &run,
            &LimitedLog::new(module_path!()),
        );
        assert_eq!(read, PermissionRead::Denied);
        assert_eq!(
            *seen.borrow(),
            vec!["--permission-status", "screen-recording"]
        );
    }

    #[test]
    fn status_command_absent_flag_returns_none() {
        assert_eq!(run(&[]).0, None);
        assert_eq!(run(&["--other"]).0, None);
    }

    #[test]
    fn status_command_unknown_name_exits_2_with_no_output() {
        assert_eq!(
            run(&["--permission-status", "camera"]),
            (Some(2), String::new())
        );
        assert_eq!(run(&["--permission-status"]), (Some(2), String::new()));
    }

    #[test]
    fn status_command_prints_each_status_word() {
        for (status, line) in [
            (MicrophoneStatus::Authorized, "authorized\n"),
            (MicrophoneStatus::Denied, "denied\n"),
            (MicrophoneStatus::NotDetermined, "not_determined\n"),
            (MicrophoneStatus::Restricted, "restricted\n"),
        ] {
            let got = run_with(&["--permission-status", "microphone"], status);
            assert_eq!(got, (Some(0), line.to_string()), "{status:?}");
        }
    }

    #[test]
    fn status_command_reads_only_for_a_known_name() {
        let mut out = Vec::new();
        let args = ["--permission-status", "camera"].map(String::from);
        let code = run_status_command(
            args,
            &mut out,
            || panic!("read for an unknown name"),
            || panic!("read for an unknown name"),
        );
        assert_eq!(code, Some(2));
    }

    #[test]
    fn words_round_trip_for_every_read() {
        for read in [
            PermissionRead::Authorized,
            PermissionRead::Denied,
            PermissionRead::NotDetermined,
            PermissionRead::Restricted,
            PermissionRead::Unavailable,
        ] {
            assert_eq!(PermissionRead::from_word(read.as_word()), read);
        }
    }

    #[test]
    fn status_command_rejects_a_trailing_argument() {
        let got = run(&["--permission-status", "microphone", "extra"]);
        assert_eq!(got, (Some(2), String::new()));
    }

    #[test]
    fn status_command_exits_1_when_the_word_cannot_be_written() {
        struct Closed;
        impl std::io::Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let args = ["--permission-status", "microphone"].map(String::from);
        let code = run_status_command(
            args,
            &mut Closed,
            || MicrophoneStatus::Authorized,
            || ScreenRecordingStatus::Denied,
        );
        assert_eq!(code, Some(1));
    }

    #[test]
    fn unknown_word_reads_as_unavailable() {
        assert_eq!(PermissionRead::from_word(""), PermissionRead::Unavailable);
        assert_eq!(
            PermissionRead::from_word("granted"),
            PermissionRead::Unavailable
        );
    }

    #[test]
    fn from_word_ignores_surrounding_whitespace() {
        assert_eq!(
            PermissionRead::from_word("denied\n"),
            PermissionRead::Denied
        );
    }
}
