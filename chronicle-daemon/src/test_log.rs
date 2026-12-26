//! A logger for tests that keeps each thread's lines.

use std::cell::RefCell;
use std::sync::Once;

/// One captured line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Line {
    pub level: log::Level,
    pub target: String,
    pub text: String,
}

thread_local! {
    static LINES: RefCell<Option<Vec<Line>>> = const { RefCell::new(None) };
}

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        // Formatted before the borrow, so a line logged while formatting can't
        // find the cell borrowed.
        let line = Line {
            level: record.level(),
            target: record.target().to_owned(),
            text: record.args().to_string(),
        };
        LINES.with(|lines| {
            if let Some(lines) = lines.borrow_mut().as_mut() {
                lines.push(line);
            }
        });
    }

    fn flush(&self) {}
}

static LOGGER: Capture = Capture;
static INSTALL: Once = Once::new();

/// Keeps this thread's lines from now until the guard drops.
pub(crate) fn start() -> Kept {
    INSTALL.call_once(|| {
        log::set_logger(&LOGGER)
            .expect("no other logger is installed in tests; logging.rs tests use prepare_oslog");
        log::set_max_level(log::LevelFilter::Trace);
    });
    LINES.with(|lines| *lines.borrow_mut() = Some(Vec::new()));
    Kept(())
}

/// This thread's capture. Dropping it stops the capture.
pub(crate) struct Kept(());

impl Kept {
    /// The lines kept so far. Later lines are kept too.
    pub(crate) fn take(&self) -> Vec<Line> {
        LINES.with(|lines| {
            lines
                .borrow_mut()
                .as_mut()
                .map(std::mem::take)
                .unwrap_or_default()
        })
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        LINES.with(|lines| *lines.borrow_mut() = None);
    }
}

/// Fails when a stored-level line (info, warn or error) holds a `/`.
pub(crate) fn assert_no_path(lines: &[Line]) {
    for line in lines.iter().filter(|l| l.level <= log::Level::Info) {
        assert!(!line.text.contains('/'), "a path in {line:?}");
    }
}

/// The lines at `level` whose text holds `needle`.
pub(crate) fn matching<'a>(lines: &'a [Line], level: log::Level, needle: &str) -> Vec<&'a Line> {
    lines
        .iter()
        .filter(|l| l.level == level && l.text.contains(needle))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[expect(clippy::disallowed_macros, reason = "a test of the test logger")]
    fn a_thread_keeps_only_its_own_lines() {
        let log = start();
        log::warn!(target: "probe", "here");
        std::thread::spawn(|| log::warn!(target: "probe", "there"))
            .join()
            .unwrap();
        let lines = log.take();
        assert_eq!(matching(&lines, log::Level::Warn, "here").len(), 1);
        assert!(matching(&lines, log::Level::Warn, "there").is_empty());
        assert_eq!(lines[0].target, "probe");
    }
}
