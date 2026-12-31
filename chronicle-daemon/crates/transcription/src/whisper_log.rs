//! Routes whisper.cpp and ggml log lines into the `log` facade (ADR-030).

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Once, OnceLock};
use std::time::Instant;

/// The `log` target of every whisper.cpp and ggml line.
pub const TARGET: &str = "whisper_cpp";

/// Bytes of whisper text kept per line.
const LINE_CAP: usize = 200;

/// One whisper.cpp or ggml line, at its mapped level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhisperLine {
    pub level: log::Level,
    pub text: String,
}

fn map_level(raw: u32) -> log::Level {
    use whisper_rs::whisper_rs_sys as sys;
    match raw {
        sys::ggml_log_level_GGML_LOG_LEVEL_ERROR => log::Level::Error,
        sys::ggml_log_level_GGML_LOG_LEVEL_WARN => log::Level::Warn,
        sys::ggml_log_level_GGML_LOG_LEVEL_INFO => log::Level::Info,
        _ => log::Level::Debug,
    }
}

#[cfg(test)]
thread_local! {
    static CLEANS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Decodes lossily, trims, and caps at `LINE_CAP` bytes.
fn clean(raw: &CStr) -> String {
    #[cfg(test)]
    CLEANS.with(|n| n.set(n.get() + 1));
    match raw.to_string_lossy() {
        Cow::Borrowed(text) => cut(text.trim(), LINE_CAP).to_owned(),
        Cow::Owned(mut text) => {
            text.truncate(text.trim_end().len());
            text.drain(..text.len() - text.trim_start().len());
            text.truncate(cut(&text, LINE_CAP).len());
            text
        }
    }
}

/// The longest prefix of `s` of at most `max` bytes that ends on a
/// character boundary.
fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// The shortest time between two WARN or ERROR lines on the direct path.
const PERIOD_MS: u64 = 60_000;
const NEVER: u64 = u64::MAX;

/// The direct path's rate limit. Atomics only, so no caller waits on a lock
/// here.
struct Latch {
    last_ms: AtomicU64,
    skipped: AtomicU64,
}

impl Latch {
    const fn new() -> Self {
        Self {
            last_ms: AtomicU64::new(NEVER),
            skipped: AtomicU64::new(0),
        }
    }

    /// Claims the period at `now_ms`. On success, returns and clears the
    /// count of lines skipped since the last claim.
    fn admit(&self, now_ms: u64) -> Option<u64> {
        let last = self.last_ms.load(Ordering::Acquire);
        if last != NEVER && now_ms.saturating_sub(last) < PERIOD_MS {
            return None;
        }
        self.last_ms
            .compare_exchange(last, now_ms, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(self.skipped.swap(0, Ordering::AcqRel))
    }

    fn skip(&self, n: u64) {
        self.skipped.fetch_add(n, Ordering::AcqRel);
    }
}

/// Logs `text` with the count of the lines it stands for, if any.
fn log_counted(level: log::Level, text: &str, n: u64) {
    if n == 0 {
        log::log!(target: TARGET, level, "{text}");
    } else {
        log::log!(target: TARGET, level, "{text} ({n} more whisper lines)");
    }
}

/// Logs one WARN or ERROR line that arrived outside a capture. A line the
/// filter drops by target or level leaves the period unused.
fn direct_one(latch: &Latch, now_ms: u64, line: &WhisperLine) {
    if !log::log_enabled!(target: TARGET, line.level) {
        log::log!(target: TARGET, log::Level::Debug, "{}", line.text);
        return;
    }
    match latch.admit(now_ms) {
        Some(n) => log_counted(line.level, &line.text, n),
        None => {
            latch.skip(1);
            log::log!(target: TARGET, log::Level::Debug, "{}", line.text);
        }
    }
}

/// Logs a closed call's held lines in the order given. The caller puts ERRORs
/// first. The first to pass the filter and claim the period carries the count
/// of the rest of `alerts`.
fn direct_burst(latch: &Latch, now_ms: u64, lines: Vec<WhisperLine>, alerts: u64) {
    let mut tried = false;
    let mut logged = false;
    for line in lines {
        if !tried && log::log_enabled!(target: TARGET, line.level) {
            tried = true;
            if let Some(n) = latch.admit(now_ms) {
                logged = true;
                let others = alerts.saturating_sub(1) + n;
                log_counted(line.level, &line.text, others);
                continue;
            }
        }
        log::log!(target: TARGET, log::Level::Debug, "{}", line.text);
    }
    if tried && !logged {
        latch.skip(alerts);
    }
}

const MAX_ERRORS: usize = 4;
const MAX_CONTEXT: usize = 4;
const MAX_WARNS: usize = 4;

/// A failed call's lines, for the daemon's log sites.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WhisperLines {
    /// Print order: the context lines, then the ERROR lines.
    pub lines: Vec<WhisperLine>,
    /// The call's WARN and ERROR lines that `lines` leaves out.
    pub more: u64,
}

/// Holds a WARN line by index so that it isn't copied.
enum Context {
    Line(WhisperLine),
    Warn(usize),
}

#[derive(Default)]
struct Capture {
    errors: Vec<WhisperLine>,
    context: VecDeque<Context>,
    warns: Vec<WhisperLine>,
    alerts: u64,
    seen_error: bool,
}

impl Capture {
    fn push(&mut self, line: WhisperLine) {
        match line.level {
            log::Level::Error => {
                self.alerts += 1;
                self.seen_error = true;
                if self.errors.len() < MAX_ERRORS {
                    self.errors.push(line);
                }
            }
            log::Level::Warn => {
                self.alerts += 1;
                if self.warns.len() < MAX_WARNS {
                    self.warns.push(line);
                    if !self.seen_error {
                        self.keep_context(Context::Warn(self.warns.len() - 1));
                    }
                } else if !self.seen_error {
                    self.keep_context(Context::Line(line));
                }
            }
            log::Level::Info => {
                if !self.seen_error {
                    self.keep_context(Context::Line(line));
                }
            }
            log::Level::Debug | log::Level::Trace => {}
        }
    }

    fn keep_context(&mut self, entry: Context) {
        if self.context.len() == MAX_CONTEXT {
            self.context.pop_front();
        }
        self.context.push_back(entry);
    }

    fn into_attached(mut self) -> WhisperLines {
        let mut lines = Vec::with_capacity(MAX_CONTEXT + MAX_ERRORS);
        for entry in std::mem::take(&mut self.context) {
            lines.push(match entry {
                Context::Line(line) => line,
                Context::Warn(i) => std::mem::replace(
                    &mut self.warns[i],
                    WhisperLine {
                        level: log::Level::Warn,
                        text: String::new(),
                    },
                ),
            });
        }
        lines.extend(self.errors);
        let attached = lines.iter().filter(|l| l.level <= log::Level::Warn).count() as u64;
        WhisperLines {
            lines,
            more: self.alerts.saturating_sub(attached),
        }
    }

    fn into_direct(self) -> (Vec<WhisperLine>, u64) {
        let mut lines = self.errors;
        lines.extend(self.warns);
        (lines, self.alerts)
    }
}

thread_local! {
    static CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

/// Gives `line` to this thread's open capture. Returns it when there is no
/// capture or the capture is borrowed.
fn hold(line: WhisperLine) -> Option<WhisperLine> {
    let mut line = Some(line);
    let _ = CAPTURE.try_with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut()
            && let Some(capture) = slot.as_mut()
            && let Some(line) = line.take()
        {
            capture.push(line);
        }
    });
    line
}

fn route(line: WhisperLine, latch: &Latch, now_ms: u64) {
    if line.level >= log::Level::Info {
        log::log!(target: TARGET, line.level, "{}", line.text);
        if line.level == log::Level::Info {
            let _ = hold(line);
        }
        return;
    }
    if let Some(line) = hold(line) {
        direct_one(latch, now_ms, &line);
    }
}

/// Runs `f` and swallows its panic, even one from dropping a panic payload.
fn guarded(f: impl FnOnce()) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(f))
        && let Err(again) = catch_unwind(AssertUnwindSafe(move || drop(payload)))
    {
        std::mem::forget(again);
    }
}

fn take_capture() -> Option<Capture> {
    CAPTURE
        .try_with(|cell| cell.try_borrow_mut().ok().and_then(|mut slot| slot.take()))
        .ok()
        .flatten()
}

/// Closes this thread's capture on drop. Not `Send`: dropped on another
/// thread, it would close that thread's capture.
pub(crate) struct CaptureGuard {
    latch: &'static Latch,
    clock: fn() -> u64,
    done: bool,
    _thread_bound: std::marker::PhantomData<*const ()>,
}

fn open_with(latch: &'static Latch, clock: fn() -> u64) -> CaptureGuard {
    let _ = CAPTURE.try_with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = Some(Capture::default());
        }
    });
    CaptureGuard {
        latch,
        clock,
        done: false,
        _thread_bound: std::marker::PhantomData,
    }
}

impl CaptureGuard {
    /// Closes the capture and returns its lines for a failed call's error.
    pub(crate) fn into_attached(mut self) -> WhisperLines {
        self.done = true;
        take_capture()
            .map(Capture::into_attached)
            .unwrap_or_default()
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // Taken out of the thread-local first, so no borrow is held while
        // anything logs.
        let Some(capture) = take_capture() else {
            return;
        };
        let (lines, alerts) = capture.into_direct();
        let (latch, clock) = (self.latch, self.clock);
        if std::thread::panicking() {
            // A second panic during unwinding would abort the process.
            guarded(|| direct_burst(latch, clock(), lines, alerts));
        } else {
            direct_burst(latch, clock(), lines, alerts);
        }
    }
}

static DIRECT: Latch = Latch::new();
static START: OnceLock<Instant> = OnceLock::new();

fn now_ms() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// The whisper.cpp and ggml log callback. Never unwinds into C.
///
/// # Safety
///
/// `text` is null or a NUL-terminated string valid for this call, as
/// whisper.cpp and ggml pass it.
unsafe extern "C" fn on_log(level: u32, text: *const c_char, _user_data: *mut c_void) {
    guarded(|| {
        if text.is_null() {
            return;
        }
        let level = map_level(level);
        if level >= log::Level::Debug && !log::log_enabled!(target: TARGET, level) {
            return;
        }
        // SAFETY: non-null and NUL-terminated per this function's contract.
        // The text is copied into an owned String before this returns.
        let raw = unsafe { CStr::from_ptr(text) };
        let line = WhisperLine {
            level,
            text: clean(raw),
        };
        route(line, &DIRECT, now_ms());
    });
}

/// Installs the callback for whisper.cpp, which also hands it to ggml.
/// Only the daemon and this crate's hook integration test should call this.
/// Call it after the logger starts and before any model load.
/// `whisper_log_set` writes C globals with no lock.
pub fn install_log_hook() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        // SAFETY: `on_log` is a `'static` function that never unwinds and
        // ignores its user-data pointer.
        unsafe { whisper_rs::whisper_rs_sys::whisper_log_set(Some(on_log), std::ptr::null_mut()) };
    });
}

/// Opens a capture for one load or transcribe call on this thread.
pub(crate) fn open() -> CaptureGuard {
    open_with(&DIRECT, now_ms)
}

/// The cap `os/log.h` documents for a stored error or fault entry. The macOS
/// 27.2 test VM stored 400-byte entries whole, so this is a safe bound.
const RECORD_CAP: usize = 256;

/// Logs a failed call's lines as separate records. `site` is the level of
/// the site's own line. If that line wasn't `admitted` at `site`, these go
/// to Debug.
pub fn log_attached(lines: &WhisperLines, site: log::Level, admitted: bool) {
    let last = lines.lines.len().saturating_sub(1);
    for (i, line) in lines.lines.iter().enumerate() {
        let level = if admitted {
            line.level.min(site)
        } else {
            log::Level::Debug
        };
        let more = if i == last { lines.more } else { 0 };
        let prefix_len = "whisper.cpp : ".len() + line.level.as_str().len();
        let suffix_len = if more == 0 {
            0
        } else {
            " ( more whisper lines)".len() + digits(more)
        };
        let room = RECORD_CAP.saturating_sub(prefix_len + suffix_len);
        log::log!(
            target: TARGET,
            level,
            "whisper.cpp {}: {}{}",
            line.level.as_str(),
            cut(&line.text, room),
            More(more)
        );
    }
}

struct More(u64);

impl std::fmt::Display for More {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 == 0 {
            Ok(())
        } else {
            write!(f, " ({} more whisper lines)", self.0)
        }
    }
}

fn digits(n: u64) -> usize {
    n.checked_ilog10().map_or(1, |d| d as usize + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::Level;

    fn warn(text: &str) -> WhisperLine {
        WhisperLine {
            level: Level::Warn,
            text: text.into(),
        }
    }
    fn error(text: &str) -> WhisperLine {
        WhisperLine {
            level: Level::Error,
            text: text.into(),
        }
    }
    fn info(text: &str) -> WhisperLine {
        WhisperLine {
            level: Level::Info,
            text: text.into(),
        }
    }

    #[test]
    fn the_direct_path_logs_one_line_a_minute_and_counts_the_rest() {
        let latch = Latch::new();
        let log = crate::test_log::start(None);
        direct_one(&latch, 0, &warn("a"));
        direct_one(&latch, 1_000, &warn("b"));
        direct_one(&latch, 61_000, &warn("c"));
        let lines = log.take();
        let warns: Vec<_> = lines
            .iter()
            .filter(|l| l.level == Level::Warn)
            .map(|l| l.text.as_str())
            .collect();
        assert_eq!(warns, ["a", "c (1 more whisper lines)"], "{lines:#?}");
        assert_eq!(
            crate::test_log::matching(&lines, Level::Debug, "b").len(),
            1,
            "{lines:#?}"
        );
        assert!(lines.iter().all(|l| l.target == TARGET));
    }

    #[test]
    fn a_filtered_line_leaves_the_period_unused() {
        let latch = Latch::new();
        let log = crate::test_log::start(Some("error"));
        direct_one(&latch, 0, &warn("hidden"));
        direct_one(&latch, 1, &error("shown"));
        let lines = log.take();
        let shown = crate::test_log::matching(&lines, Level::Error, "shown");
        assert_eq!(shown.len(), 1, "{lines:#?}");
        assert_eq!(shown[0].text, "shown", "a filtered line adds no count");
    }

    #[test]
    fn a_burst_the_filter_drops_entirely_adds_no_count() {
        let latch = Latch::new();
        let log = crate::test_log::start(Some("error"));
        direct_burst(&latch, 0, vec![warn("w1"), warn("w2")], 19);
        direct_one(&latch, 1, &error("shown"));
        let lines = log.take();
        let shown = crate::test_log::matching(&lines, Level::Error, "shown");
        assert_eq!(shown.len(), 1, "{lines:#?}");
        assert_eq!(shown[0].text, "shown");
    }

    #[test]
    fn the_period_ends_at_exactly_sixty_seconds() {
        let latch = Latch::new();
        assert_eq!(latch.admit(0), Some(0));
        assert_eq!(latch.admit(PERIOD_MS - 1), None);
        assert_eq!(latch.admit(PERIOD_MS), Some(0));
    }

    #[test]
    fn a_burst_logs_its_first_error_with_the_count_of_the_rest() {
        let latch = Latch::new();
        let log = crate::test_log::start(None);
        direct_burst(&latch, 0, vec![error("e1"), warn("w1"), warn("w2")], 5);
        let lines = log.take();
        let errors = crate::test_log::matching(&lines, Level::Error, "e1");
        assert_eq!(errors.len(), 1, "{lines:#?}");
        assert_eq!(errors[0].text, "e1 (4 more whisper lines)");
        assert_eq!(
            crate::test_log::matching(&lines, Level::Debug, "w").len(),
            2,
            "{lines:#?}"
        );
    }

    #[test]
    fn a_burst_carries_the_count_of_lines_skipped_before_it() {
        let latch = Latch::new();
        let log = crate::test_log::start(None);
        direct_one(&latch, 0, &warn("first"));
        direct_one(&latch, 1, &warn("skipped"));
        direct_burst(&latch, 61_000, vec![error("e1"), warn("w1")], 3);
        let lines = log.take();
        let errors = crate::test_log::matching(&lines, Level::Error, "e1");
        assert_eq!(errors.len(), 1, "{lines:#?}");
        assert_eq!(errors[0].text, "e1 (3 more whisper lines)");
    }

    #[test]
    fn a_burst_inside_the_period_adds_its_count_to_the_next_line() {
        let latch = Latch::new();
        let log = crate::test_log::start(None);
        direct_one(&latch, 0, &warn("first"));
        direct_burst(&latch, 10, vec![error("e1"), warn("w1")], 3);
        direct_one(&latch, 61_000, &warn("next"));
        let lines = log.take();
        assert_eq!(
            crate::test_log::matching(&lines, Level::Error, "e1").len(),
            0,
            "{lines:#?}"
        );
        assert_eq!(
            crate::test_log::matching(&lines, Level::Debug, "e1").len(),
            1,
            "{lines:#?}"
        );
        assert_eq!(
            crate::test_log::matching(&lines, Level::Debug, "w1").len(),
            1,
            "{lines:#?}"
        );
        let next = crate::test_log::matching(&lines, Level::Warn, "next");
        assert_eq!(
            next.first().map(|l| l.text.as_str()),
            Some("next (3 more whisper lines)"),
            "{lines:#?}"
        );
    }

    #[test]
    fn every_level_maps_and_the_rest_count_as_debug() {
        for (raw, want) in [
            (0, Level::Debug),
            (1, Level::Debug),
            (2, Level::Info),
            (3, Level::Warn),
            (4, Level::Error),
            (5, Level::Debug),
            (99, Level::Debug),
        ] {
            assert_eq!(map_level(raw), want, "raw level {raw}");
        }
    }

    #[test]
    fn clean_trims_and_decodes_lossily() {
        assert_eq!(clean(c"  ggml_metal_init: hi \n"), "ggml_metal_init: hi");
        assert_eq!(clean(c"a\xffb"), "a\u{FFFD}b");
    }

    #[test]
    fn clean_trims_and_caps_a_line_that_is_not_utf8() {
        assert_eq!(clean(c" \t a\xffb \n"), "a\u{FFFD}b");
        let mut raw = vec![b' ', b'x', 0xff];
        raw.extend(std::iter::repeat_n(b'y', LINE_CAP));
        let long = std::ffi::CString::new(raw).unwrap();
        let cleaned = clean(&long);
        assert!(cleaned.starts_with("x\u{FFFD}y"), "{cleaned:?}");
        assert_eq!(cleaned.len(), LINE_CAP);
    }

    #[test]
    fn clean_caps_an_overlong_line_at_a_character_boundary() {
        let long = std::ffi::CString::new("é".repeat(LINE_CAP)).unwrap();
        let cleaned = clean(&long);
        assert_eq!(cleaned.len(), LINE_CAP);
        assert!(cleaned.chars().all(|c| c == 'é'));
        let odd = std::ffi::CString::new(format!("a{}", "é".repeat(LINE_CAP))).unwrap();
        assert_eq!(clean(&odd).len(), LINE_CAP - 1);
        assert_eq!(cut("abc", 1), "a");
        assert_eq!(cut("é", 1), "");
    }

    #[test]
    fn the_cause_survives_a_warn_burst_before_the_error() {
        let mut capture = Capture::default();
        for i in 0..19 {
            capture.push(warn(&format!("skipping kernel {i}")));
        }
        for i in 0..30 {
            capture.push(info(&format!("init {i}")));
        }
        capture.push(info("command buffer 0 failed with status 5"));
        capture.push(error("failed to encode"));
        let attached = capture.into_attached();
        let tail: Vec<_> = attached
            .lines
            .iter()
            .rev()
            .take(2)
            .rev()
            .map(|l| l.text.as_str())
            .collect();
        assert_eq!(
            tail,
            ["command buffer 0 failed with status 5", "failed to encode"]
        );
        assert_eq!(attached.more, 19);
    }

    #[test]
    fn a_capture_never_holds_a_debug_line() {
        let mut capture = Capture::default();
        capture.push(WhisperLine {
            level: Level::Debug,
            text: "token 'hello'".into(),
        });
        assert!(capture.into_attached().lines.is_empty());
    }

    #[test]
    fn the_context_stops_at_the_first_error() {
        let mut capture = Capture::default();
        capture.push(error("first"));
        capture.push(info("late"));
        capture.push(warn("late w"));
        let attached = capture.into_attached();
        assert!(
            attached
                .lines
                .iter()
                .all(|l| l.text != "late" && l.text != "late w")
        );
    }

    #[test]
    fn more_counts_the_warn_and_error_lines_left_out() {
        let mut capture = Capture::default();
        capture.push(warn("w1"));
        capture.push(warn("w2"));
        capture.push(error("e1"));
        for i in 0..3 {
            capture.push(warn(&format!("late w{i}")));
        }
        for i in 2..7 {
            capture.push(error(&format!("e{i}")));
        }
        let attached = capture.into_attached();
        let texts: Vec<_> = attached.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["w1", "w2", "e1", "e2", "e3", "e4"]);
        assert_eq!(attached.more, 5);
    }

    #[test]
    fn a_closed_call_passes_errors_before_warnings() {
        let mut capture = Capture::default();
        for i in 0..19 {
            capture.push(warn(&format!("w{i}")));
        }
        capture.push(error("e"));
        let (lines, alerts) = capture.into_direct();
        assert_eq!(lines[0].text, "e");
        assert_eq!(lines.len(), 1 + MAX_WARNS);
        assert_eq!(alerts, 20);
    }

    fn fixed_clock() -> u64 {
        0
    }

    fn leaked_latch() -> &'static Latch {
        Box::leak(Box::new(Latch::new()))
    }

    #[test]
    fn an_err_close_returns_the_lines_and_logs_none_directly() {
        let log = crate::test_log::start(None);
        let guard = open_with(leaked_latch(), fixed_clock);
        route(warn("w"), leaked_latch(), 0);
        route(error("e"), leaked_latch(), 0);
        let attached = guard.into_attached();
        assert_eq!(attached.lines.len(), 2);
        assert_eq!(attached.more, 0);
        let lines = log.take();
        assert!(lines.iter().all(|l| l.level > Level::Warn), "{lines:#?}");
    }

    #[test]
    fn route_logs_info_at_once_and_keeps_it_as_context() {
        let log = crate::test_log::start(None);
        let guard = open_with(leaked_latch(), fixed_clock);
        route(info("cause"), leaked_latch(), 0);
        route(error("e"), leaked_latch(), 0);
        let attached = guard.into_attached();
        let texts: Vec<_> = attached.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["cause", "e"]);
        let lines = log.take();
        assert_eq!(
            crate::test_log::matching(&lines, Level::Info, "cause").len(),
            1,
            "{lines:#?}"
        );
    }

    #[test]
    fn an_ok_close_logs_one_held_line_with_the_count() {
        let log = crate::test_log::start(None);
        let guard = open_with(leaked_latch(), fixed_clock);
        for i in 0..19 {
            route(warn(&format!("skipping kernel {i}")), leaked_latch(), 0);
        }
        drop(guard);
        let lines = log.take();
        let warns = crate::test_log::matching(&lines, Level::Warn, "skipping kernel");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert_eq!(warns[0].text, "skipping kernel 0 (18 more whisper lines)");
    }

    #[test]
    fn a_debug_line_is_logged_at_once_and_never_held() {
        let log = crate::test_log::start(None);
        let guard = open_with(leaked_latch(), fixed_clock);
        route(
            WhisperLine {
                level: Level::Debug,
                text: "token".into(),
            },
            leaked_latch(),
            0,
        );
        assert_eq!(
            crate::test_log::matching(&log.take(), Level::Debug, "token").len(),
            1
        );
        assert!(guard.into_attached().lines.is_empty());
    }

    #[test]
    fn a_borrowed_capture_sends_the_line_direct() {
        let log = crate::test_log::start(None);
        let _guard = open_with(leaked_latch(), fixed_clock);
        CAPTURE.with(|cell| {
            let _held = cell.borrow_mut();
            route(warn("while borrowed"), leaked_latch(), 0);
        });
        let lines = log.take();
        assert_eq!(
            crate::test_log::matching(&lines, Level::Warn, "while borrowed").len(),
            1
        );
    }

    #[test]
    fn guarded_swallows_a_panic_and_payloads_that_panic_again() {
        struct Bomb;
        impl Drop for Bomb {
            fn drop(&mut self) {
                panic!("payload drop");
            }
        }
        struct Nested;
        impl Drop for Nested {
            fn drop(&mut self) {
                std::panic::panic_any(Bomb);
            }
        }
        guarded(|| panic!("plain"));
        guarded(|| std::panic::panic_any(Bomb));
        guarded(|| std::panic::panic_any(Nested));
    }

    #[test]
    fn a_panicking_logger_during_unwind_cleanup_is_contained() {
        let _log = crate::test_log::start_panicking_on("explode");
        let latch = leaked_latch();
        let result = std::panic::catch_unwind(|| {
            let _guard = open_with(latch, fixed_clock);
            route(error("explode"), latch, 0);
            panic!("scripted panic");
        });
        assert!(result.is_err());
        assert!(CAPTURE.with(|cell| cell.borrow().is_none()));
    }

    #[test]
    fn a_panicking_call_logs_its_held_lines_and_closes() {
        let log = crate::test_log::start(None);
        let latch = leaked_latch();
        let result = std::panic::catch_unwind(|| {
            let _guard = open_with(latch, fixed_clock);
            route(warn("w"), latch, 0);
            route(error("e"), latch, 0);
            panic!("scripted panic");
        });
        assert!(result.is_err());
        let lines = log.take();
        assert_eq!(
            crate::test_log::matching(&lines, Level::Error, "e").len(),
            1,
            "{lines:#?}"
        );
        assert!(CAPTURE.with(|cell| cell.borrow().is_none()));
    }
    // The only lib test that may send an alert through `on_log` with no
    // capture open, or close an `open()` guard that holds one: any other
    // would claim `DIRECT`'s period first.
    #[test]
    fn the_callback_routes_c_text_through_the_static_latch() {
        let log = crate::test_log::start(None);
        // SAFETY: each pointer is a NUL-terminated literal, or null.
        unsafe {
            on_log(2, c"init line".as_ptr(), std::ptr::null_mut());
            on_log(4, std::ptr::null(), std::ptr::null_mut());
            on_log(4, c"boom".as_ptr(), std::ptr::null_mut());
            on_log(4, c"boom2".as_ptr(), std::ptr::null_mut());
        }
        let guard = open();
        // SAFETY: a NUL-terminated literal.
        unsafe { on_log(4, c"boom3".as_ptr(), std::ptr::null_mut()) };
        drop(guard);
        let lines = log.take();
        assert_eq!(
            crate::test_log::matching(&lines, Level::Info, "init line").len(),
            1,
            "{lines:#?}"
        );
        assert_eq!(
            crate::test_log::matching(&lines, Level::Error, "boom").len(),
            1,
            "{lines:#?}"
        );
        assert_eq!(
            crate::test_log::matching(&lines, Level::Debug, "boom2").len(),
            1,
            "the static latch holds the second line back: {lines:#?}"
        );
        assert_eq!(
            crate::test_log::matching(&lines, Level::Debug, "boom3").len(),
            1,
            "open() closes onto the same static latch: {lines:#?}"
        );
    }

    #[test]
    fn the_callback_holds_an_alert_while_a_capture_is_open() {
        let log = crate::test_log::start(None);
        let guard = open_with(leaked_latch(), fixed_clock);
        // SAFETY: a NUL-terminated literal.
        unsafe { on_log(3, c"held".as_ptr(), std::ptr::null_mut()) };
        assert!(crate::test_log::matching(&log.take(), Level::Warn, "held").is_empty());
        assert_eq!(guard.into_attached().lines[0].text, "held");
    }

    #[test]
    fn a_panicking_logger_never_unwinds_out_of_the_callback() {
        let _log = crate::test_log::start_panicking_on("explode");
        // SAFETY: a NUL-terminated literal.
        unsafe { on_log(2, c"explode".as_ptr(), std::ptr::null_mut()) };
        let guard = open_with(leaked_latch(), fixed_clock);
        // SAFETY: a NUL-terminated literal.
        unsafe { on_log(2, c"explode".as_ptr(), std::ptr::null_mut()) };
        drop(guard);
        assert!(CAPTURE.with(|cell| cell.borrow().is_none()));
    }

    #[test]
    fn the_callback_takes_non_utf8_and_overlong_text() {
        let guard = open_with(leaked_latch(), fixed_clock);
        let long = std::ffi::CString::new("x".repeat(LINE_CAP + 1)).unwrap();
        // SAFETY: each pointer is a NUL-terminated string.
        unsafe {
            on_log(3, c"a\xffb".as_ptr(), std::ptr::null_mut());
            on_log(3, long.as_ptr(), std::ptr::null_mut());
        }
        let lines = guard.into_attached().lines;
        assert_eq!(lines[0].text, "a\u{FFFD}b");
        assert_eq!(lines[1].text.len(), LINE_CAP);
    }

    fn cleans() -> u64 {
        CLEANS.with(std::cell::Cell::get)
    }

    #[test]
    fn the_callback_skips_a_filtered_debug_line_before_decoding_it() {
        let log = crate::test_log::start(Some("info"));
        let before = cleans();
        // SAFETY: a NUL-terminated literal.
        unsafe { on_log(1, c"token 'hello'".as_ptr(), std::ptr::null_mut()) };
        assert_eq!(cleans(), before, "a filtered Debug line is never decoded");
        assert!(
            log.take().is_empty(),
            "the filter drops it with or without the early return"
        );
    }

    #[test]
    fn the_callback_still_decodes_filtered_lines_a_capture_may_attach() {
        let _log = crate::test_log::start(Some("error"));
        let guard = open_with(leaked_latch(), fixed_clock);
        let before = cleans();
        // SAFETY: each pointer is a NUL-terminated literal.
        unsafe {
            on_log(2, c"held info".as_ptr(), std::ptr::null_mut());
            on_log(3, c"held warn".as_ptr(), std::ptr::null_mut());
        }
        assert_eq!(
            cleans(),
            before + 2,
            "an Error site's log_attached logs held context at Error, past this filter"
        );
        let texts: Vec<_> = guard
            .into_attached()
            .lines
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(texts, ["held info", "held warn"]);
    }

    #[test]
    fn the_callback_still_routes_an_enabled_debug_line() {
        let log = crate::test_log::start(None);
        let before = cleans();
        // SAFETY: a NUL-terminated literal.
        unsafe { on_log(1, c"token 'hello'".as_ptr(), std::ptr::null_mut()) };
        assert_eq!(cleans(), before + 1);
        let lines = log.take();
        assert_eq!(
            crate::test_log::matching(&lines, Level::Debug, "token 'hello'").len(),
            1,
            "{lines:#?}"
        );
    }

    #[test]
    fn the_callback_still_decodes_and_routes_an_info_line() {
        let log = crate::test_log::start(Some("info"));
        let before = cleans();
        // SAFETY: a NUL-terminated literal.
        unsafe { on_log(2, c"model loaded".as_ptr(), std::ptr::null_mut()) };
        assert_eq!(cleans(), before + 1);
        let lines = log.take();
        assert_eq!(
            crate::test_log::matching(&lines, Level::Info, "model loaded").len(),
            1,
            "{lines:#?}"
        );
    }

    fn attached(lines: Vec<WhisperLine>, more: u64) -> WhisperLines {
        WhisperLines { lines, more }
    }

    #[test]
    fn attached_lines_take_the_more_severe_level_in_print_order() {
        let log = crate::test_log::start(None);
        log_attached(
            &attached(vec![info("cause"), error("boom")], 0),
            Level::Warn,
            true,
        );
        let lines = log.take();
        let texts: Vec<_> = lines.iter().map(|l| (l.level, l.text.as_str())).collect();
        assert_eq!(
            texts,
            [
                (Level::Warn, "whisper.cpp INFO: cause"),
                (Level::Error, "whisper.cpp ERROR: boom")
            ]
        );
        assert!(lines.iter().all(|l| l.target == TARGET));
    }

    #[test]
    fn attached_lines_go_to_debug_when_the_limiter_held_the_site_back() {
        let log = crate::test_log::start(None);
        log_attached(&attached(vec![error("boom")], 0), Level::Warn, false);
        assert_eq!(log.take()[0].level, Level::Debug);
    }

    #[test]
    fn the_last_attached_record_carries_the_count() {
        let log = crate::test_log::start(None);
        log_attached(
            &attached(vec![info("a"), error("b")], 19),
            Level::Warn,
            true,
        );
        let lines = log.take();
        assert_eq!(lines[0].text, "whisper.cpp INFO: a", "{lines:#?}");
        assert_eq!(
            lines[1].text,
            "whisper.cpp ERROR: b (19 more whisper lines)"
        );
    }

    #[test]
    fn an_attached_record_fits_256_bytes() {
        let log = crate::test_log::start(None);
        let long = WhisperLine {
            level: Level::Error,
            text: "é".repeat(LINE_CAP),
        };
        log_attached(&attached(vec![long], u64::MAX), Level::Warn, true);
        // "é" is two bytes, so the cut leaves one byte of room unused.
        assert_eq!(log.take()[0].text.len(), RECORD_CAP - 1);
    }

    #[test]
    fn rust_log_error_keeps_an_attached_error_at_a_warn_site() {
        let log = crate::test_log::start(Some("error"));
        let latch = leaked_latch();
        let guard = open_with(latch, fixed_clock);
        route(info("cause"), latch, 0);
        route(error("boom"), latch, 0);
        log_attached(&guard.into_attached(), Level::Warn, true);
        let lines = log.take();
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert_eq!(lines[0].text, "whisper.cpp ERROR: boom");
    }

    #[test]
    fn the_default_filter_keeps_attached_info_at_a_warn_site_and_hides_bare_info() {
        let log = crate::test_log::start(Some("warn,chronicle=info"));
        log_attached(&attached(vec![info("cause")], 0), Level::Warn, true);
        route(info("bare"), leaked_latch(), 0);
        let lines = log.take();
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert_eq!(lines[0].text, "whisper.cpp INFO: cause");
    }
}
