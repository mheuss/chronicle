//! A per-thread logger for this crate's tests, with an optional filter.

#![allow(
    dead_code,
    reason = "later CHR-17 tasks use every helper; Task 5 removes this"
)]

use std::cell::RefCell;
use std::sync::Once;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Line {
    pub level: log::Level,
    pub target: String,
    pub text: String,
}

struct State {
    filter: Option<env_filter::Filter>,
    /// The logger panics on a line with exactly this text.
    panic_on: Option<&'static str>,
    lines: Vec<Line>,
}

thread_local! {
    static KEPT: RefCell<Option<State>> = const { RefCell::new(None) };
}

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        KEPT.with(|kept| match kept.try_borrow() {
            Ok(kept) => kept
                .as_ref()
                .is_none_or(|k| k.filter.as_ref().is_none_or(|f| f.enabled(metadata))),
            Err(_) => true,
        })
    }

    fn log(&self, record: &log::Record<'_>) {
        let line = Line {
            level: record.level(),
            target: record.target().to_owned(),
            text: record.args().to_string(),
        };
        let explode = KEPT.with(|kept| {
            kept.try_borrow()
                .ok()
                .and_then(|k| k.as_ref().and_then(|k| k.panic_on))
                .is_some_and(|text| text == line.text)
        });
        if explode {
            panic!("test logger panics on {:?}", line.text);
        }
        KEPT.with(|kept| {
            if let Ok(mut kept) = kept.try_borrow_mut()
                && let Some(k) = kept.as_mut()
                && k.filter.as_ref().is_none_or(|f| f.matches(record))
            {
                k.lines.push(line);
            }
        });
    }

    fn flush(&self) {}
}

static LOGGER: Capture = Capture;
static INSTALL: Once = Once::new();

/// Keeps this thread's lines until the guard drops. `filter` uses
/// `RUST_LOG` syntax; `None` keeps every line.
pub(crate) fn start(filter: Option<&str>) -> Kept {
    start_with(filter, None)
}

/// `start`, with a logger that panics on a line whose text is `text`.
pub(crate) fn start_panicking_on(text: &'static str) -> Kept {
    start_with(None, Some(text))
}

fn start_with(filter: Option<&str>, panic_on: Option<&'static str>) -> Kept {
    INSTALL.call_once(|| {
        log::set_logger(&LOGGER).expect("only this crate's tests install a logger");
        log::set_max_level(log::LevelFilter::Trace);
    });
    let filter = filter.map(|spec| env_filter::Builder::new().parse(spec).build());
    KEPT.with(|kept| {
        *kept.borrow_mut() = Some(State {
            filter,
            panic_on,
            lines: Vec::new(),
        })
    });
    Kept(())
}

/// This thread's kept lines. Dropping it stops keeping them.
pub(crate) struct Kept(());

impl Kept {
    pub(crate) fn take(&self) -> Vec<Line> {
        KEPT.with(|kept| {
            kept.borrow_mut()
                .as_mut()
                .map(|k| std::mem::take(&mut k.lines))
                .unwrap_or_default()
        })
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        KEPT.with(|kept| *kept.borrow_mut() = None);
    }
}

/// The lines at `level` whose text starts with `prefix`.
pub(crate) fn matching<'a>(lines: &'a [Line], level: log::Level, prefix: &str) -> Vec<&'a Line> {
    lines
        .iter()
        .filter(|l| l.level == level && l.text.starts_with(prefix))
        .collect()
}
