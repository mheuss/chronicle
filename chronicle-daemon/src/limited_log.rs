//! A limit on log lines that a failure can repeat for every item (ADR-029).

use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

/// The shortest time between two failure lines from one limiter.
pub(crate) const PERIOD: Duration = Duration::from_secs(60);

/// The log state of one operation at one site. Only that operation's
/// success may call `recovered`.
pub(crate) struct LimitedLog {
    target: &'static str,
    state: Mutex<State>,
}

struct State {
    /// The last failure or summary line. A recovery line doesn't move it.
    last_line: Option<Instant>,
    /// Failures since the last failure or summary line.
    unlogged: u64,
    /// Failures since the last success.
    run: u64,
    /// A failure line went out and its recovery line hasn't.
    owes_recovery: bool,
}

enum Recovery {
    After(u64),
    Unlogged(u64),
}

impl LimitedLog {
    /// `target` is the caller's `module_path!()`.
    pub(crate) const fn new(target: &'static str) -> Self {
        Self {
            target,
            state: Mutex::new(State {
                last_line: None,
                unlogged: 0,
                run: 0,
                owes_recovery: false,
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Logs `line` at `level` unless a failure or summary line went out in the
    /// last `PERIOD`. Otherwise logs it at debug.
    pub(crate) fn failed(&self, level: log::Level, line: fmt::Arguments<'_>) {
        let _ = self.failed_admitted(level, line);
    }

    /// `failed`, and returns whether the limiter admitted `line` at `level`.
    /// It says what the limiter decided, not whether a backend stored it.
    #[must_use]
    pub(crate) fn failed_admitted(&self, level: log::Level, line: fmt::Arguments<'_>) -> bool {
        let now = Instant::now();
        let logged = {
            let mut s = self.state();
            s.run += 1;
            if s.last_line
                .is_none_or(|at| now.duration_since(at) >= PERIOD)
            {
                s.last_line = Some(now);
                s.owes_recovery = true;
                Some(std::mem::take(&mut s.unlogged))
            } else {
                s.unlogged += 1;
                None
            }
        };
        match logged {
            Some(0) => log::log!(target: self.target, level, "{line}"),
            Some(n) => log::log!(
                target: self.target,
                level,
                "{line} ({n} more since the last line)"
            ),
            None => log::log!(target: self.target, log::Level::Debug, "{line}"),
        }
        logged.is_some()
    }

    /// Adds a failure to the run with no line from this limiter. Only the
    /// "after N failures" recovery line shows it.
    pub(crate) fn count(&self) {
        self.state().run += 1;
    }

    /// Logs `line` at info after a logged failure, or as a summary when
    /// failures went unlogged and `PERIOD` has passed since the last failure or
    /// summary line.
    pub(crate) fn recovered(&self, line: fmt::Arguments<'_>) {
        let now = Instant::now();
        let say = {
            let mut s = self.state();
            let run = std::mem::take(&mut s.run);
            if std::mem::take(&mut s.owes_recovery) {
                s.unlogged = 0;
                Some(Recovery::After(run))
            } else if s.unlogged > 0
                && s.last_line
                    .is_none_or(|at| now.duration_since(at) >= PERIOD)
            {
                s.last_line = Some(now);
                Some(Recovery::Unlogged(std::mem::take(&mut s.unlogged)))
            } else {
                None
            }
        };
        match say {
            Some(Recovery::After(n)) => {
                log::log!(target: self.target, log::Level::Info, "{line} after {n} failures")
            }
            Some(Recovery::Unlogged(n)) => log::log!(
                target: self.target,
                log::Level::Info,
                "{line}; {n} failures went unlogged before it"
            ),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_log::{matching, start};
    use log::Level;

    const TARGET: &str = "chronicle_daemon::probe";

    #[tokio::test(start_paused = true)]
    async fn failed_admitted_reports_the_limiters_decision() {
        let limit = LimitedLog::new(TARGET);
        let _log = start();
        assert!(limit.failed_admitted(Level::Warn, format_args!("x failed")));
        assert!(!limit.failed_admitted(Level::Warn, format_args!("x failed")));
        tokio::time::advance(PERIOD).await;
        assert!(limit.failed_admitted(Level::Warn, format_args!("x failed")));
    }

    #[tokio::test(start_paused = true)]
    async fn a_counted_failure_joins_the_recovery_count() {
        let limit = LimitedLog::new(TARGET);
        let log = start();
        limit.failed(Level::Warn, format_args!("x failed"));
        limit.count();
        limit.count();
        limit.recovered(format_args!("x works"));
        let lines = log.take();
        let infos = matching(&lines, Level::Info, "x works");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(infos[0].text, "x works after 3 failures");
        assert_eq!(matching(&lines, Level::Warn, "x").len(), 1, "{lines:#?}");
    }

    fn fail(limit: &LimitedLog, i: u64) {
        limit.failed(Level::Warn, format_args!("probe failed {i}"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_logs_once_at_its_level_and_the_rest_at_debug() {
        let limit = LimitedLog::new(TARGET);
        let log = start();
        for i in 0..501 {
            fail(&limit, i);
        }
        let lines = log.take();
        let warns = matching(&lines, Level::Warn, "probe failed");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert_eq!(warns[0].text, "probe failed 0");
        assert_eq!(warns[0].target, TARGET);
        assert_eq!(matching(&lines, Level::Debug, "probe failed").len(), 500);
    }

    #[tokio::test(start_paused = true)]
    async fn the_next_line_after_the_period_counts_the_unlogged() {
        let limit = LimitedLog::new(TARGET);
        let log = start();
        for i in 0..501 {
            fail(&limit, i);
        }
        tokio::time::advance(PERIOD).await;
        fail(&limit, 501);
        let lines = log.take();
        let warns = matching(&lines, Level::Warn, "probe failed");
        assert_eq!(warns.len(), 2, "{lines:#?}");
        assert_eq!(
            warns[1].text,
            "probe failed 501 (500 more since the last line)"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_success_after_a_logged_failure_logs_one_recovery() {
        let limit = LimitedLog::new(TARGET);
        let log = start();
        for i in 0..3 {
            fail(&limit, i);
        }
        limit.recovered(format_args!("probe works again"));
        limit.recovered(format_args!("probe works again"));
        let lines = log.take();
        let infos = matching(&lines, Level::Info, "probe works again");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(infos[0].text, "probe works again after 3 failures");
        assert_eq!(infos[0].target, TARGET);
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_inside_the_period_is_summed_at_the_next_success_after_it() {
        let limit = LimitedLog::new(TARGET);
        fail(&limit, 0);
        limit.recovered(format_args!("probe works again"));
        let log = start();
        fail(&limit, 1);
        limit.recovered(format_args!("probe works again"));
        tokio::time::advance(PERIOD).await;
        limit.recovered(format_args!("probe works again"));
        let lines = log.take();
        assert!(
            matching(&lines, Level::Warn, "probe failed").is_empty(),
            "{lines:#?}"
        );
        let infos = matching(&lines, Level::Info, "probe works again");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(
            infos[0].text,
            "probe works again; 1 failures went unlogged before it"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn flapping_in_one_period_logs_at_most_two_lines() {
        let limit = LimitedLog::new(TARGET);
        let log = start();
        for i in 0..100 {
            fail(&limit, i);
            limit.recovered(format_args!("probe works again"));
        }
        let lines = log.take();
        let stored = lines.iter().filter(|l| l.level <= Level::Info).count();
        assert_eq!(stored, 2, "{lines:#?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_after_a_quiet_period_logs_at_once() {
        let limit = LimitedLog::new(TARGET);
        fail(&limit, 0);
        limit.recovered(format_args!("probe works again"));
        tokio::time::advance(PERIOD).await;
        let log = start();
        fail(&limit, 1);
        let lines = log.take();
        assert_eq!(
            matching(&lines, Level::Warn, "probe failed 1").len(),
            1,
            "{lines:#?}"
        );
    }
}
