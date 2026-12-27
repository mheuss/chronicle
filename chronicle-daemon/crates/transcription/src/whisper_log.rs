//! Level map and text cleanup for whisper.cpp and ggml log lines (ADR-030).

#![allow(
    dead_code,
    reason = "callers arrive by Task 5 of CHR-17, which removes this"
)]

use std::ffi::CStr;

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

#[cfg(test)]
mod tests {
    use super::*;
    use log::Level;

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
