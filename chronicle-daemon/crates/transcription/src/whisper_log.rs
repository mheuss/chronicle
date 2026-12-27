//! Level map and text cleanup for whisper.cpp and ggml log lines (ADR-030).

#![allow(
    dead_code,
    reason = "callers arrive by Task 5 of CHR-17, which removes this"
)]

use std::ffi::CStr;
use std::sync::atomic::{AtomicU64, Ordering};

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

/// Maps a `ggml_log_level`. Every level but ERROR, WARN and INFO is Debug.
fn map_level(raw: u32) -> log::Level {
    use whisper_rs::whisper_rs_sys as sys;
    match raw {
        sys::ggml_log_level_GGML_LOG_LEVEL_ERROR => log::Level::Error,
        sys::ggml_log_level_GGML_LOG_LEVEL_WARN => log::Level::Warn,
        sys::ggml_log_level_GGML_LOG_LEVEL_INFO => log::Level::Info,
        _ => log::Level::Debug,
    }
}

/// Decodes lossily, trims, and caps at `LINE_CAP` bytes.
fn clean(raw: &CStr) -> String {
    cut(raw.to_string_lossy().trim(), LINE_CAP).to_owned()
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

/// Logs a closed call's held lines in the order given. The caller puts ERROR
/// lines first. `alerts` counts all of the call's WARN and ERROR lines, held
/// or not. The first line that passes the filter and claims the period
/// carries the count of the others. When the filter drops every line, none
/// of them is counted, as in `direct_one`.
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
            1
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
            2
        );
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
            1
        );
        assert_eq!(
            crate::test_log::matching(&lines, Level::Debug, "w1").len(),
            1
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
    fn clean_caps_an_overlong_line_at_a_character_boundary() {
        let long = std::ffi::CString::new("é".repeat(LINE_CAP)).unwrap();
        let cleaned = clean(&long);
        assert_eq!(cleaned.len(), LINE_CAP);
        assert!(cleaned.chars().all(|c| c == 'é'));
        assert_eq!(cut("abc", 1), "a");
        assert_eq!(cut("é", 1), "");
    }
}
