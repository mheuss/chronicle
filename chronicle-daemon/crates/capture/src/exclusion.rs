//! Mapping processes to apps, for app exclusion.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Instant;

/// A process, told apart from a later one that reuses its pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProcessId {
    pub pid: i32,
    pub started_us: u64,
}

/// The app a process belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleOf {
    /// The process runs outside any `.app`, so it is never excluded.
    NoApp,
    LookupFailed,
    App(String),
}

/// The outermost `.app` bundle in an executable path, so a helper app maps to
/// the app that contains it. The match ignores case, as the file system does.
pub fn outermost_app(path: &str) -> Option<&str> {
    path.to_ascii_lowercase()
        .find(".app/")
        .map(|i| &path[..i + 4])
}

/// The system calls app exclusion needs. `windows.rs` binds the real ones.
pub trait SystemWindows: Send + Sync {
    /// Owner pids of on-screen windows, or `None` when the read failed.
    fn on_screen_owners(&self) -> Option<Vec<i32>>;
    fn process_identity(&self, pid: i32) -> Option<ProcessId>;
    fn executable_path(&self, pid: i32) -> Option<String>;
    fn bundle_id(&self, app_path: &str) -> Option<String>;
}

/// Bundle lookups by process. A failed lookup is not cached, so the next one
/// asks again.
#[derive(Default)]
#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
pub(crate) struct BundleCache {
    by_process: HashMap<ProcessId, BundleOf>,
}

#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
impl BundleCache {
    pub(crate) fn lookup(
        &mut self,
        sys: &dyn SystemWindows,
        pid: i32,
    ) -> (Option<ProcessId>, BundleOf) {
        let Some(id) = sys.process_identity(pid) else {
            return (None, BundleOf::LookupFailed);
        };
        if let Some(known) = self.by_process.get(&id) {
            return (Some(id), known.clone());
        }
        let bundle = match sys.executable_path(pid) {
            None => BundleOf::LookupFailed,
            Some(path) => match outermost_app(&path) {
                None => BundleOf::NoApp,
                Some(app) => sys
                    .bundle_id(app)
                    .map_or(BundleOf::LookupFailed, BundleOf::App),
            },
        };
        if bundle == BundleOf::LookupFailed {
            return (Some(id), bundle);
        }
        // A pid reused between the two reads would cache the new process's
        // bundle under the old identity.
        if sys.process_identity(pid) != Some(id) {
            return (Some(id), BundleOf::LookupFailed);
        }
        self.by_process.insert(id, bundle.clone());
        (Some(id), bundle)
    }

    /// Keep only the entries for `live` processes.
    pub(crate) fn retain(&mut self, live: &HashSet<ProcessId>) {
        self.by_process.retain(|id, _| live.contains(id));
    }
}

pub type StreamId = u64;
pub type HostNs = u64;

/// How long after an update's completion its coverage starts (design
/// section 2.4, Architectural Decision 14).
pub const SETTLE: HostNs = 100_000_000;

/// One stream's filter: what it should exclude, what an update in flight would
/// exclude, and what the last completed filter excludes.
#[derive(Debug)]
struct FilterRecord {
    display_id: u32,
    generation: u64,
    /// `None` while the stream's filter is unknown, after a failed or
    /// timed-out update.
    applied: Option<BTreeSet<ProcessId>>,
    target: BTreeSet<ProcessId>,
    pending: Option<(u64, BTreeSet<ProcessId>, Instant)>,
    /// The host time from which this stream's filter excludes each process.
    covered: BTreeMap<ProcessId, HostNs>,
}

/// Per-stream filter records, following design section 2.4. It holds no locks
/// and makes no system calls.
#[derive(Debug, Default)]
#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
pub(crate) struct CoverageBook {
    streams: BTreeMap<StreamId, FilterRecord>,
}

#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
impl CoverageBook {
    /// A new stream, started with `set` as its first filter. Its coverage
    /// starts at `at`.
    pub(crate) fn add_stream(
        &mut self,
        s: StreamId,
        display_id: u32,
        set: BTreeSet<ProcessId>,
        at: HostNs,
    ) {
        debug_assert!(
            !self.streams.contains_key(&s),
            "stream ids are never reused"
        );
        let covered = set.iter().map(|p| (*p, at)).collect();
        self.streams.insert(
            s,
            FilterRecord {
                display_id,
                generation: 0,
                applied: Some(set.clone()),
                target: set,
                pending: None,
                covered,
            },
        );
    }

    pub(crate) fn retire(&mut self, s: StreamId) {
        self.streams.remove(&s);
    }

    pub(crate) fn set_target(&mut self, s: StreamId, set: BTreeSet<ProcessId>) {
        if let Some(r) = self.streams.get_mut(&s) {
            r.target = set;
        }
    }

    /// The generation and set to send, or `None` when nothing is due.
    pub(crate) fn submit(
        &mut self,
        s: StreamId,
        now: Instant,
    ) -> Option<(u64, BTreeSet<ProcessId>)> {
        let r = self.streams.get_mut(&s)?;
        if r.pending.is_some() || r.applied.as_ref() == Some(&r.target) {
            return None;
        }
        r.covered.retain(|p, _| r.target.contains(p));
        r.generation += 1;
        r.pending = Some((r.generation, r.target.clone(), now));
        Some((r.generation, r.target.clone()))
    }

    /// Records a completed update. A process the stream already covered keeps
    /// its earlier time, since the filter excluded it throughout.
    pub(crate) fn complete(&mut self, s: StreamId, generation: u64, at: HostNs) {
        let Some(r) = self.current(s, generation) else {
            return;
        };
        let Some((_, set, _)) = r.pending.take() else {
            return;
        };
        for p in &set {
            r.covered.entry(*p).or_insert(at + SETTLE);
        }
        r.applied = Some(set);
    }

    /// An update SCK reported as failed. SCStream.h doesn't say whether the old
    /// filter stays in place after a failure, so all coverage is revoked.
    pub(crate) fn fail(&mut self, s: StreamId, generation: u64) {
        if let Some(r) = self.current(s, generation) {
            r.covered.clear();
            r.pending = None;
            r.applied = None;
        }
    }

    /// An update with no completion in time. It stays pending.
    pub(crate) fn time_out(&mut self, s: StreamId, generation: u64) {
        if let Some(r) = self.current(s, generation) {
            r.covered.clear();
            r.applied = None;
        }
    }

    pub(crate) fn covered_from(&self, s: StreamId, p: ProcessId) -> Option<HostNs> {
        self.streams.get(&s)?.covered.get(&p).copied()
    }

    /// The display and submit time of the oldest pending update.
    pub(crate) fn pending_since(&self) -> Option<(u32, Instant)> {
        self.streams
            .values()
            .filter_map(|r| r.pending.as_ref().map(|(_, _, at)| (r.display_id, *at)))
            .min_by_key(|(_, at)| *at)
    }

    /// True when no update is pending and every stream's filter is its target.
    pub(crate) fn settled(&self) -> bool {
        self.streams
            .values()
            .all(|r| r.pending.is_none() && r.applied.as_ref() == Some(&r.target))
    }

    /// The stream's record when its pending update has this generation.
    fn current(&mut self, s: StreamId, generation: u64) -> Option<&mut FilterRecord> {
        self.streams.get_mut(&s).filter(|r| {
            r.pending
                .as_ref()
                .is_some_and(|(pending, _, _)| *pending == generation)
        })
    }

    #[cfg(test)]
    pub(crate) fn invariant_holds(&self) -> bool {
        self.streams.values().all(|r| match &r.applied {
            None => r.covered.is_empty(),
            Some(applied) => r.covered.keys().all(|p| {
                applied.contains(p) && r.pending.as_ref().is_none_or(|(_, set, _)| set.contains(p))
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn outermost_app_of_a_main_binary() {
        assert_eq!(
            outermost_app("/Applications/Foo.app/Contents/MacOS/Foo"),
            Some("/Applications/Foo.app")
        );
    }

    #[test]
    fn outermost_app_of_a_helper() {
        assert_eq!(
            outermost_app(
                "/Applications/Foo.app/Contents/Frameworks/Foo Helper.app/Contents/MacOS/Foo Helper"
            ),
            Some("/Applications/Foo.app")
        );
    }

    #[test]
    fn outermost_app_ignores_case() {
        assert_eq!(
            outermost_app("/Applications/Foo.APP/Contents/MacOS/Foo"),
            Some("/Applications/Foo.APP")
        );
    }

    #[test]
    fn outermost_app_takes_the_first_dot_app() {
        assert_eq!(
            outermost_app("/Users/me/web.app/build/Foo.app/Contents/MacOS/Foo"),
            Some("/Users/me/web.app")
        );
    }

    #[test]
    fn outermost_app_of_a_tool_is_none() {
        assert_eq!(outermost_app("/usr/bin/say"), None);
    }

    #[test]
    fn outermost_app_ignores_a_dot_app_inside_a_name() {
        assert_eq!(outermost_app("/opt/x.application/bin/y"), None);
    }

    /// Answers from queues, so a test can change an answer between calls.
    #[derive(Default)]
    struct FakeSys {
        starts: Mutex<HashMap<i32, VecDeque<u64>>>,
        paths: Mutex<HashMap<i32, String>>,
        bundles: Mutex<HashMap<String, VecDeque<Option<String>>>>,
        path_reads: AtomicUsize,
    }

    impl SystemWindows for FakeSys {
        fn on_screen_owners(&self) -> Option<Vec<i32>> {
            Some(Vec::new())
        }
        fn process_identity(&self, pid: i32) -> Option<ProcessId> {
            let mut starts = self.starts.lock().unwrap();
            let queue = starts.get_mut(&pid)?;
            let started_us = if queue.len() > 1 {
                queue.pop_front()?
            } else {
                *queue.front()?
            };
            Some(ProcessId { pid, started_us })
        }
        fn executable_path(&self, pid: i32) -> Option<String> {
            self.path_reads.fetch_add(1, Ordering::SeqCst);
            self.paths.lock().unwrap().get(&pid).cloned()
        }
        fn bundle_id(&self, app_path: &str) -> Option<String> {
            let mut bundles = self.bundles.lock().unwrap();
            let queue = bundles.get_mut(app_path)?;
            if queue.len() > 1 {
                queue.pop_front()?
            } else {
                queue.front()?.clone()
            }
        }
    }

    fn fake(pid: i32, starts: &[u64], bundles: &[Option<&str>]) -> FakeSys {
        let sys = FakeSys::default();
        sys.starts
            .lock()
            .unwrap()
            .insert(pid, starts.iter().copied().collect());
        sys.paths
            .lock()
            .unwrap()
            .insert(pid, "/Applications/Foo.app/Contents/MacOS/Foo".into());
        sys.bundles.lock().unwrap().insert(
            "/Applications/Foo.app".into(),
            bundles.iter().map(|b| b.map(str::to_string)).collect(),
        );
        sys
    }

    #[test]
    fn bundle_cache_forgets_a_reused_pid() {
        // The first lookup and its recheck both see 100, so the answer is
        // cached under that identity before the pid is reused.
        let sys = fake(7, &[100, 100, 200], &[Some("com.foo")]);
        let mut cache = BundleCache::default();
        let (first, _) = cache.lookup(&sys, 7);
        let (second, bundle) = cache.lookup(&sys, 7);
        assert_eq!(
            first,
            Some(ProcessId {
                pid: 7,
                started_us: 100
            })
        );
        assert_eq!(
            second,
            Some(ProcessId {
                pid: 7,
                started_us: 200
            })
        );
        assert_eq!(bundle, BundleOf::App("com.foo".into()));
        assert_eq!(sys.path_reads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn bundle_cache_retries_a_failed_lookup() {
        let sys = fake(7, &[100], &[None, Some("com.foo")]);
        let mut cache = BundleCache::default();
        assert_eq!(cache.lookup(&sys, 7).1, BundleOf::LookupFailed);
        assert_eq!(cache.lookup(&sys, 7).1, BundleOf::App("com.foo".into()));
        assert_eq!(cache.lookup(&sys, 7).1, BundleOf::App("com.foo".into()));
        assert_eq!(sys.path_reads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_pid_reused_during_a_lookup_is_lookup_failed() {
        let sys = fake(7, &[100, 200], &[Some("com.foo")]);
        let mut cache = BundleCache::default();
        assert_eq!(
            cache.lookup(&sys, 7),
            (
                Some(ProcessId {
                    pid: 7,
                    started_us: 100
                }),
                BundleOf::LookupFailed
            )
        );
        assert_eq!(
            cache.lookup(&sys, 7),
            (
                Some(ProcessId {
                    pid: 7,
                    started_us: 200
                }),
                BundleOf::App("com.foo".into())
            )
        );
    }

    #[test]
    fn bundle_cache_keeps_a_no_app_answer() {
        let sys = fake(7, &[100], &[]);
        sys.paths.lock().unwrap().insert(7, "/usr/bin/say".into());
        let mut cache = BundleCache::default();
        assert_eq!(cache.lookup(&sys, 7).1, BundleOf::NoApp);
        assert_eq!(cache.lookup(&sys, 7).1, BundleOf::NoApp);
        assert_eq!(sys.path_reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_process_with_no_identity_is_lookup_failed() {
        let sys = FakeSys::default();
        let mut cache = BundleCache::default();
        assert_eq!(cache.lookup(&sys, 7), (None, BundleOf::LookupFailed));
        assert_eq!(sys.path_reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_failed_path_read_is_not_cached() {
        let sys = fake(7, &[100], &[Some("com.foo")]);
        sys.paths.lock().unwrap().remove(&7);
        let mut cache = BundleCache::default();
        assert_eq!(cache.lookup(&sys, 7).1, BundleOf::LookupFailed);
        assert_eq!(cache.lookup(&sys, 7).1, BundleOf::LookupFailed);
        assert_eq!(sys.path_reads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn bundle_cache_retain_keeps_only_live_processes() {
        let sys = fake(7, &[100], &[Some("com.foo")]);
        let mut cache = BundleCache::default();
        let (id, _) = cache.lookup(&sys, 7);
        cache.retain(&HashSet::new());
        cache.lookup(&sys, 7);
        assert_eq!(sys.path_reads.load(Ordering::SeqCst), 2);
        cache.retain(&HashSet::from([id.unwrap()]));
        cache.lookup(&sys, 7);
        assert_eq!(sys.path_reads.load(Ordering::SeqCst), 2);
    }

    fn pid(n: i32) -> ProcessId {
        ProcessId {
            pid: n,
            started_us: 1,
        }
    }

    fn set(ids: &[i32]) -> BTreeSet<ProcessId> {
        ids.iter().map(|&n| pid(n)).collect()
    }

    const S: StreamId = 1;

    fn started(ids: &[i32]) -> CoverageBook {
        let mut book = CoverageBook::default();
        book.add_stream(S, 7, set(ids), 1_000);
        book
    }

    #[test]
    fn a_started_stream_is_covered_from_its_start() {
        let book = started(&[1, 2]);
        assert_eq!(book.covered_from(S, pid(1)), Some(1_000));
        assert_eq!(book.covered_from(S, pid(2)), Some(1_000));
        assert_eq!(book.covered_from(S, pid(3)), None);
        assert!(book.settled());
        assert!(book.invariant_holds());
    }

    #[test]
    fn submit_revokes_processes_left_out_at_once() {
        let mut book = started(&[1, 2]);
        book.set_target(S, set(&[1]));
        let (generation, sent) = book.submit(S, Instant::now()).expect("a change is due");
        assert_eq!(sent, set(&[1]));
        assert_eq!(book.covered_from(S, pid(2)), None);
        assert_eq!(book.covered_from(S, pid(1)), Some(1_000));
        assert!(generation > 0);
        assert!(book.invariant_holds());
    }

    #[test]
    fn completion_covers_the_set_from_its_time_plus_settle() {
        let mut book = started(&[]);
        book.set_target(S, set(&[1]));
        let (generation, _) = book.submit(S, Instant::now()).unwrap();
        assert_eq!(book.covered_from(S, pid(1)), None);
        book.complete(S, generation, 5_000);
        assert_eq!(book.covered_from(S, pid(1)), Some(5_000 + SETTLE));
        assert!(book.settled());
        assert!(book.invariant_holds());
    }

    #[test]
    fn a_completion_keeps_earlier_coverage_of_a_process_still_listed() {
        let mut book = started(&[1]);
        book.set_target(S, set(&[1, 2]));
        let (generation, _) = book.submit(S, Instant::now()).unwrap();
        book.complete(S, generation, 5_000);
        assert_eq!(book.covered_from(S, pid(1)), Some(1_000));
        assert_eq!(book.covered_from(S, pid(2)), Some(5_000 + SETTLE));
        assert!(book.invariant_holds());
    }

    #[test]
    fn a_superseded_completion_covers_nothing() {
        let mut book = started(&[]);
        book.set_target(S, set(&[1]));
        let (old, _) = book.submit(S, Instant::now()).unwrap();
        assert!(book.invariant_holds());
        book.fail(S, old);
        assert!(book.invariant_holds());
        book.set_target(S, set(&[2]));
        let (new, _) = book.submit(S, Instant::now()).unwrap();
        assert!(book.invariant_holds());
        assert_ne!(old, new);
        book.complete(S, old, 5_000);
        assert_eq!(book.covered_from(S, pid(1)), None);
        assert_eq!(book.covered_from(S, pid(2)), None);
        assert!(!book.settled());
        assert!(book.invariant_holds());
    }

    #[test]
    fn a_completion_for_a_retired_stream_covers_nothing() {
        let mut book = started(&[]);
        book.set_target(S, set(&[1]));
        let (generation, _) = book.submit(S, Instant::now()).unwrap();
        book.retire(S);
        book.complete(S, generation, 5_000);
        assert_eq!(book.covered_from(S, pid(1)), None);
        assert!(book.settled());
        assert!(book.invariant_holds());
    }

    #[test]
    fn an_error_clears_the_stream_and_its_pending_update() {
        let mut book = started(&[1]);
        book.set_target(S, set(&[1, 2]));
        let (generation, _) = book.submit(S, Instant::now()).unwrap();
        book.fail(S, generation);
        assert_eq!(book.covered_from(S, pid(1)), None);
        assert_eq!(book.pending_since(), None);
        assert!(!book.settled());
        assert!(book.invariant_holds());
    }

    #[test]
    fn a_timeout_clears_coverage_and_keeps_the_update_pending() {
        let mut book = started(&[1]);
        book.set_target(S, set(&[1, 2]));
        let sent = Instant::now();
        let (generation, _) = book.submit(S, sent).unwrap();
        assert!(book.invariant_holds());
        book.time_out(S, generation);
        assert_eq!(book.covered_from(S, pid(1)), None);
        assert_eq!(book.pending_since(), Some((7, sent)));
        assert!(book.submit(S, Instant::now()).is_none());
        assert!(book.invariant_holds());
    }

    #[test]
    fn a_late_completion_after_a_timeout_still_covers_when_current() {
        let mut book = started(&[1]);
        book.set_target(S, set(&[1, 2]));
        let (generation, _) = book.submit(S, Instant::now()).unwrap();
        assert!(book.invariant_holds());
        book.time_out(S, generation);
        assert!(book.invariant_holds());
        book.complete(S, generation, 9_000);
        assert_eq!(book.covered_from(S, pid(1)), Some(9_000 + SETTLE));
        assert_eq!(book.covered_from(S, pid(2)), Some(9_000 + SETTLE));
        assert!(book.settled());
        assert!(book.invariant_holds());
    }

    #[test]
    fn only_one_update_is_outstanding_per_stream() {
        let mut book = started(&[]);
        book.set_target(S, set(&[1]));
        assert!(book.submit(S, Instant::now()).is_some());
        book.set_target(S, set(&[1, 2]));
        assert!(book.submit(S, Instant::now()).is_none());
        assert!(book.invariant_holds());
    }

    #[test]
    fn an_unchanged_target_is_not_submitted() {
        let mut book = started(&[1]);
        book.set_target(S, set(&[1]));
        assert!(book.submit(S, Instant::now()).is_none());
        assert!(book.invariant_holds());
    }

    #[test]
    fn a_failed_update_then_a_reverted_target_still_submits() {
        let mut book = started(&[1]);
        book.set_target(S, set(&[1, 2]));
        let (generation, _) = book.submit(S, Instant::now()).unwrap();
        assert!(book.invariant_holds());
        book.fail(S, generation);
        assert!(book.invariant_holds());
        book.set_target(S, set(&[1]));
        assert_eq!(
            book.submit(S, Instant::now()).map(|(_, s)| s),
            Some(set(&[1]))
        );
        assert!(book.invariant_holds());
    }

    #[test]
    fn a_failed_update_then_an_empty_target_still_submits() {
        let mut book = started(&[1]);
        book.set_target(S, set(&[1, 2]));
        let (generation, _) = book.submit(S, Instant::now()).unwrap();
        book.fail(S, generation);
        book.set_target(S, set(&[]));
        assert_eq!(
            book.submit(S, Instant::now()).map(|(_, s)| s),
            Some(set(&[]))
        );
        assert!(book.invariant_holds());
    }

    #[test]
    fn an_unknown_filter_is_never_settled() {
        let mut book = started(&[1]);
        book.set_target(S, set(&[1, 2]));
        let (generation, _) = book.submit(S, Instant::now()).unwrap();
        book.fail(S, generation);
        assert!(!book.settled());
        book.set_target(S, set(&[1]));
        assert!(!book.settled());

        assert!(book.invariant_holds());
    }

    #[test]
    fn pending_since_reports_the_oldest_submit() {
        let mut book = CoverageBook::default();
        book.add_stream(1, 10, set(&[]), 0);
        book.add_stream(2, 20, set(&[]), 0);
        let early = Instant::now();
        let late = early + std::time::Duration::from_secs(5);
        book.set_target(2, set(&[1]));
        book.submit(2, early).unwrap();
        book.set_target(1, set(&[1]));
        book.submit(1, late).unwrap();
        assert_eq!(book.pending_since(), Some((20, early)));

        assert!(book.invariant_holds());
    }

    #[test]
    fn submit_keeps_a_process_in_both_the_new_set_and_the_filter() {
        let mut book = started(&[1, 2]);
        book.set_target(S, set(&[1, 3]));
        book.submit(S, Instant::now()).unwrap();
        assert_eq!(book.covered_from(S, pid(1)), Some(1_000));
        assert_eq!(book.covered_from(S, pid(2)), None);
        assert_eq!(book.covered_from(S, pid(3)), None);
        assert!(book.invariant_holds());
    }

    #[test]
    fn a_failed_update_revokes_processes_kept_from_before() {
        let mut book = started(&[1]);
        book.set_target(S, set(&[1, 2]));
        let (generation, _) = book.submit(S, Instant::now()).unwrap();
        assert_eq!(book.covered_from(S, pid(1)), Some(1_000));
        book.fail(S, generation);
        assert_eq!(book.covered_from(S, pid(1)), None);
        assert!(book.invariant_holds());
    }

    #[test]
    fn a_superseded_completion_keeps_and_extends_nothing() {
        let mut book = started(&[]);
        book.set_target(S, set(&[1]));
        let (first, _) = book.submit(S, Instant::now()).unwrap();
        book.complete(S, first, 5_000);
        book.set_target(S, set(&[1, 2]));
        book.submit(S, Instant::now()).unwrap();
        book.complete(S, first, 9_000);
        assert_eq!(book.covered_from(S, pid(1)), Some(5_000 + SETTLE));
        assert_eq!(book.covered_from(S, pid(2)), None);
        assert!(book.pending_since().is_some());
        assert!(book.invariant_holds());
    }

    #[test]
    fn a_stale_timeout_changes_nothing() {
        let mut book = started(&[]);
        book.set_target(S, set(&[1]));
        let (first, _) = book.submit(S, Instant::now()).unwrap();
        book.complete(S, first, 5_000);
        book.time_out(S, first);
        assert!(book.settled());
        book.set_target(S, set(&[1, 2]));
        let (second, _) = book.submit(S, Instant::now()).unwrap();
        book.time_out(S, first);
        assert_eq!(book.covered_from(S, pid(1)), Some(5_000 + SETTLE));
        book.complete(S, second, 9_000);
        assert!(book.settled());
        assert!(book.invariant_holds());
    }

    #[test]
    fn a_stale_failure_changes_nothing() {
        let mut book = started(&[]);
        book.set_target(S, set(&[1]));
        let (first, _) = book.submit(S, Instant::now()).unwrap();
        book.fail(S, first);
        let (second, _) = book.submit(S, Instant::now()).unwrap();
        book.fail(S, first);
        assert!(book.submit(S, Instant::now()).is_none());
        book.complete(S, second, 5_000);
        assert_eq!(book.covered_from(S, pid(1)), Some(5_000 + SETTLE));
        assert!(book.invariant_holds());
    }

    #[test]
    fn an_update_in_flight_is_not_settled() {
        let mut book = started(&[1]);
        book.set_target(S, set(&[1, 2]));
        book.submit(S, Instant::now()).unwrap();
        book.set_target(S, set(&[1]));
        assert!(!book.settled());
        assert!(book.invariant_holds());
    }

    #[test]
    fn invariant_holds_catches_coverage_outside_the_filter() {
        let mut book = started(&[1]);
        book.streams.get_mut(&S).unwrap().covered.insert(pid(2), 0);
        assert!(!book.invariant_holds());

        let mut book = started(&[1, 2]);
        book.set_target(S, set(&[1]));
        book.submit(S, Instant::now()).unwrap();
        book.streams.get_mut(&S).unwrap().covered.insert(pid(2), 0);
        assert!(!book.invariant_holds());

        let mut book = started(&[1]);
        book.streams.get_mut(&S).unwrap().applied = None;
        assert!(!book.invariant_holds());
    }
}
