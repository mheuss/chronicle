//! Chooses the daemon's log backend: unified logging when
//! `CHRONICLE_LOG_BACKEND=oslog`, otherwise env_logger on stderr.

#![allow(clippy::disallowed_macros, reason = "the logger's own fatal path")]

const LOG_BACKEND_ENV: &str = "CHRONICLE_LOG_BACKEND";
const OSLOG_SUBSYSTEM: &str = "dev.heuss.chronicle";
const FATAL_TARGET: &str = "chronicle_daemon";

static FATAL_FILTER: std::sync::OnceLock<env_filter::Filter> = std::sync::OnceLock::new();
static FATAL_SINK: std::sync::OnceLock<oslog::OsLog> = std::sync::OnceLock::new();

#[derive(Debug, PartialEq, Eq)]
enum Backend {
    Stderr,
    OsLog,
}

fn backend(value: Option<&str>) -> Backend {
    match value {
        Some("oslog") => Backend::OsLog,
        _ => Backend::Stderr,
    }
}

/// Installs the global logger. `RUST_LOG` overrides `default_filter` on both
/// backends.
pub fn init(default_filter: &str) {
    init_backend(
        backend(std::env::var(LOG_BACKEND_ENV).ok().as_deref()),
        std::env::var("RUST_LOG").ok().as_deref(),
        default_filter,
    );
}

fn init_backend(backend: Backend, rust_log: Option<&str>, default_filter: &str) {
    let _ = FATAL_FILTER.set(build_filter(rust_log, default_filter));
    match backend {
        Backend::Stderr => env_logger::Builder::from_env(
            env_logger::Env::default().default_filter_or(default_filter),
        )
        .init(),
        Backend::OsLog => {
            let logger = oslog_logger(build_filter(rust_log, default_filter));
            // set_boxed_logger leaves the global maximum level at Off.
            log::set_max_level(logger.filter.filter());
            let _ = log::set_boxed_logger(Box::new(logger));
        }
    }
}

/// The oslog backend's logger, set up but not installed, so a test can check
/// the setup.
fn oslog_logger(filter: env_filter::Filter) -> Filtered<oslog::OsLogger> {
    prepare_oslog();
    Filtered {
        filter,
        inner: oslog::OsLogger::new(OSLOG_SUBSYSTEM),
    }
}

/// The oslog backend's setup apart from the logger: device identity is
/// redacted, and panics and fatal lines get a direct unified-logging sink.
fn prepare_oslog() {
    chronicle_audio::set_device_identity_in_logs(false);
    // Not the `log` facade: OsLogger formats under a lock, so a panic in
    // a Display impl would deadlock a hook that logged through it.
    let handle = FATAL_SINK.get_or_init(|| oslog::OsLog::new(OSLOG_SUBSYSTEM, FATAL_TARGET));
    install_panic_hook(move |line| handle.with_level(oslog::Level::Fault, line));
}

/// Passes each panic to `sink`, then runs the previous hook. Under launchd the
/// sink's line is the panic's only record, because launchd discards stderr.
fn install_panic_hook(sink: impl Fn(&str) + Send + Sync + 'static) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        sink(&panic_line(info));
        previous(info);
    }));
}

fn panic_line(info: &std::panic::PanicHookInfo<'_>) -> String {
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("<unnamed>");
    let message = info.payload_as_str().unwrap_or("Box<dyn Any>");
    match info.location() {
        Some(location) => format!("panic on thread '{name}' at {location}: {message}"),
        None => format!("panic on thread '{name}': {message}"),
    }
}

/// Logs a message that ends the process. When the filter would drop it, the
/// message goes to stderr, so the process never exits silently.
pub fn fatal(message: &str) {
    let admitted = FATAL_FILTER.get().is_some_and(|filter| {
        filter.matches(
            &log::Record::builder()
                .level(log::Level::Error)
                .target(FATAL_TARGET)
                .args(format_args!("{message}"))
                .build(),
        )
    });
    if admitted {
        log::error!(target: FATAL_TARGET, "{message}");
    } else {
        eprintln!("{message}");
    }
}

/// Logs the last message before the process exits, without the `log` facade.
/// Under unified logging it writes at Fault level through its own handle, so
/// no `RUST_LOG` filter drops it and no logger lock can block it. Otherwise it
/// goes to stderr. Watchdogs use it, since they must exit even when the logger
/// is stuck.
pub fn fatal_direct(message: &str) {
    route_fatal(
        message,
        FATAL_SINK
            .get()
            .map(|handle| move |line: &str| handle.with_level(oslog::Level::Fault, line)),
        write_stderr,
    );
}

/// How long a watchdog waits for its stderr line before it exits anyway.
/// Only the stderr backend uses it. Under launchd the line goes to unified
/// logging, so it does not count against `ExitTimeOut`.
const STDERR_WRITE_LIMIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Writes straight to fd 2 on a helper thread. A full pipe or a stopped
/// terminal can block that write, so the caller waits at most
/// `STDERR_WRITE_LIMIT`. No stderr lock and no write error can stop a
/// watchdog from reaching its exit.
fn write_stderr(line: &str) {
    let bytes = format!("{line}\n").into_bytes();
    run_bounded(
        move || {
            // SAFETY: the pointer and length come from a Vec the closure owns.
            let _ = unsafe { libc::write(libc::STDERR_FILENO, bytes.as_ptr().cast(), bytes.len()) };
        },
        STDERR_WRITE_LIMIT,
    );
}

/// Runs `write` on its own thread and returns when it finishes or `limit`
/// passes, whichever comes first. If the thread can't start, the write is
/// skipped.
fn run_bounded(write: impl FnOnce() + Send + 'static, limit: std::time::Duration) {
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let spawned = std::thread::Builder::new()
        .name("fatal-stderr".into())
        .spawn(move || {
            write();
            let _ = done_tx.send(());
        });
    if spawned.is_ok() {
        let _ = done_rx.recv_timeout(limit);
    }
}

fn route_fatal(message: &str, oslog: Option<impl FnOnce(&str)>, stderr: impl FnOnce(&str)) {
    match oslog {
        Some(sink) => sink(message),
        None => stderr(message),
    }
}

fn build_filter(rust_log: Option<&str>, default_filter: &str) -> env_filter::Filter {
    env_filter::Builder::new()
        .parse(rust_log.unwrap_or(default_filter))
        .build()
}

/// `oslog` filters by level only, so this applies the env_logger rules first.
struct Filtered<L: log::Log> {
    filter: env_filter::Filter,
    inner: L,
}

/// whisper's Debug lines can hold decoded speech. oslog never stores them,
/// whatever `RUST_LOG` says (ADR-030).
fn whisper_debug(metadata: &log::Metadata<'_>) -> bool {
    metadata.target() == chronicle_transcription::WHISPER_TARGET
        && metadata.level() >= log::Level::Debug
}

impl<L: log::Log> log::Log for Filtered<L> {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        !whisper_debug(metadata) && self.filter.enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
        if !whisper_debug(record.metadata()) && self.filter.matches(record) {
            self.inner.log(record);
        }
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn send_at(logger: &impl log::Log, target: &str, level: log::Level) {
        logger.log(
            &log::Record::builder()
                .level(level)
                .target(target)
                .args(format_args!("message"))
                .build(),
        );
    }

    #[derive(Default)]
    struct Levels(Mutex<Vec<log::Level>>);

    impl log::Log for Levels {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, record: &log::Record) {
            self.0.lock().unwrap().push(record.level());
        }
        fn flush(&self) {}
    }

    fn whisper_levels_kept(rust_log: Option<&str>) -> Vec<log::Level> {
        let logger = Filtered {
            filter: build_filter(rust_log, crate::DEFAULT_LOG_FILTER),
            inner: Levels::default(),
        };
        for level in [
            log::Level::Error,
            log::Level::Warn,
            log::Level::Info,
            log::Level::Debug,
            log::Level::Trace,
        ] {
            send_at(&logger, chronicle_transcription::WHISPER_TARGET, level);
        }
        logger.inner.0.lock().unwrap().clone()
    }

    #[test]
    fn oslog_never_stores_whisper_debug_lines() {
        use log::Level::{Error, Info, Warn};
        assert_eq!(whisper_levels_kept(None), [Error, Warn]);
        assert_eq!(whisper_levels_kept(Some("error")), [Error]);
        for rust_log in ["whisper_cpp=debug", "debug", "trace"] {
            assert_eq!(
                whisper_levels_kept(Some(rust_log)),
                [Error, Warn, Info],
                "{rust_log}"
            );
        }
        let logger = Filtered {
            filter: build_filter(Some("debug"), crate::DEFAULT_LOG_FILTER),
            inner: Levels::default(),
        };
        let at = |level| {
            log::Metadata::builder()
                .level(level)
                .target(chronicle_transcription::WHISPER_TARGET)
                .build()
        };
        assert!(!log::Log::enabled(&logger, &at(log::Level::Debug)));
        assert!(log::Log::enabled(&logger, &at(log::Level::Info)));
    }

    #[test]
    fn the_unwrapped_filter_obeys_rust_log_for_whisper() {
        let enabled = |rust_log: Option<&str>, level: log::Level| {
            build_filter(rust_log, crate::DEFAULT_LOG_FILTER).enabled(
                &log::Metadata::builder()
                    .level(level)
                    .target(chronicle_transcription::WHISPER_TARGET)
                    .build(),
            )
        };
        assert!(enabled(None, log::Level::Warn));
        assert!(!enabled(None, log::Level::Info));
        assert!(!enabled(Some("error"), log::Level::Warn));
        assert!(enabled(Some("error"), log::Level::Error));
        assert!(enabled(Some("whisper_cpp=debug"), log::Level::Info));
        assert!(enabled(Some("whisper_cpp=debug"), log::Level::Debug));
    }

    #[test]
    fn run_bounded_returns_at_the_limit_when_the_write_never_finishes() {
        let started = std::time::Instant::now();
        run_bounded(
            || std::thread::sleep(std::time::Duration::from_secs(20)),
            std::time::Duration::from_millis(100),
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn run_bounded_runs_a_quick_write_to_completion() {
        let (tx, rx) = std::sync::mpsc::channel();
        run_bounded(
            move || tx.send(()).unwrap(),
            std::time::Duration::from_secs(5),
        );
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn route_fatal_prefers_the_direct_oslog_sink_and_falls_back_to_stderr() {
        let oslog = Mutex::new(Vec::<String>::new());
        let stderr = Mutex::new(Vec::<String>::new());
        route_fatal(
            "one",
            Some(|line: &str| oslog.lock().unwrap().push(line.to_string())),
            |line| stderr.lock().unwrap().push(line.to_string()),
        );
        route_fatal("two", None::<fn(&str)>, |line| {
            stderr.lock().unwrap().push(line.to_string())
        });
        assert_eq!(*oslog.lock().unwrap(), vec!["one".to_string()]);
        assert_eq!(*stderr.lock().unwrap(), vec!["two".to_string()]);
    }

    #[derive(Default)]
    struct Recording(Mutex<Vec<String>>);

    impl log::Log for Recording {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, record: &log::Record) {
            self.0.lock().unwrap().push(record.target().to_string());
        }
        fn flush(&self) {}
    }

    fn send(logger: &impl log::Log, target: &str) {
        logger.log(
            &log::Record::builder()
                .level(log::Level::Info)
                .target(target)
                .args(format_args!("message"))
                .build(),
        );
    }

    #[test]
    fn backend_chooses_oslog_only_for_the_exact_value() {
        assert_eq!(backend(None), Backend::Stderr);
        assert_eq!(backend(Some("oslog")), Backend::OsLog);
        assert_eq!(backend(Some("OSLOG")), Backend::Stderr);
        assert_eq!(backend(Some("stderr")), Backend::Stderr);
    }

    /// Serializes the tests that replace the process-wide panic hook.
    static HOOK_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn oslog_backend_redacts_device_identity() {
        let _hook = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(chronicle_audio::device_identity_in_logs());
        let _logger = oslog_logger(build_filter(None, crate::DEFAULT_LOG_FILTER));
        assert!(
            FATAL_SINK.get().is_some(),
            "the oslog backend sets the direct fatal sink"
        );
        drop(std::panic::take_hook());
        assert!(!chronicle_audio::device_identity_in_logs());
    }

    #[test]
    fn filtered_forwards_only_admitted_records() {
        let logger = Filtered {
            filter: build_filter(None, crate::DEFAULT_LOG_FILTER),
            inner: Recording::default(),
        };
        send(&logger, "chronicle_daemon");
        send(&logger, "hyper::client");
        assert_eq!(
            *logger.inner.0.lock().unwrap(),
            vec!["chronicle_daemon".to_string()]
        );
    }

    #[test]
    fn panic_hook_logs_message_and_location_then_runs_the_previous_hook() {
        static SINK: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static PREVIOUS: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let _hook = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::panic::set_hook(Box::new(|info| {
            PREVIOUS.lock().unwrap().push(panic_line(info));
        }));
        install_panic_hook(|line| SINK.lock().unwrap().push(line.to_string()));
        let panic_line_number = line!() + 1;
        let _ = std::panic::catch_unwind(|| panic!("hook probe {}", 42));
        drop(std::panic::take_hook());

        let expected_location = format!("{}:{panic_line_number}:", file!());
        let probe = |l: &String| l.contains("hook probe 42") && l.contains(&expected_location);
        let sink = SINK.lock().unwrap().clone();
        let previous = PREVIOUS.lock().unwrap().clone();
        assert!(sink.iter().any(probe), "sink: {sink:?}");
        assert!(previous.iter().any(probe), "previous: {previous:?}");
    }

    #[test]
    fn filtered_honors_a_rust_log_override() {
        let logger = Filtered {
            filter: build_filter(Some("warn"), crate::DEFAULT_LOG_FILTER),
            inner: Recording::default(),
        };
        send(&logger, "chronicle_daemon");
        send(&logger, "hyper::client");
        assert!(logger.inner.0.lock().unwrap().is_empty());
    }
}
