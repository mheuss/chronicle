//! Mapping processes to apps, for app exclusion.

use std::collections::{HashMap, HashSet};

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
}
