//! App exclusion: mapping processes to apps, the excluded list, each stream's
//! filter coverage, and the checker thread that reads window snapshots.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use objc2_core_media::{CMClock, CMTimeFlags};

/// A process, told apart from a later one that reuses its pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProcessId {
    pub pid: i32,
    pub started_us: u64,
}

/// The app a process belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleOf {
    /// No bundle the daemon could check is on the process's path, so it is
    /// never excluded.
    NoApp,
    LookupFailed,
    /// The id of every bundle on the path, outermost first. The
    /// outermost one always has an id.
    App(Vec<String>),
    /// Like `App`, but a folder inside the outermost bundle couldn't be
    /// checked, or an inner bundle's id couldn't be read. So the process may
    /// belong to a listed app this list doesn't show.
    Incomplete(Vec<String>),
}

impl BundleOf {
    /// The innermost id on the list among this process's bundles, which names
    /// the process's own app when that is listed. A helper matches through its
    /// outer app, and an app inside another through its own id.
    pub(crate) fn listed_in<'a>(&'a self, excluded: &BTreeSet<String>) -> Option<&'a str> {
        match self {
            BundleOf::App(ids) | BundleOf::Incomplete(ids) => ids
                .iter()
                .rev()
                .find(|id| excluded.contains(*id))
                .map(String::as_str),
            _ => None,
        }
    }

    /// The process's own bundle id, the innermost one, when it was read.
    fn own_id(&self) -> Option<&str> {
        match self {
            BundleOf::App(ids) => ids.last().map(String::as_str),
            _ => None,
        }
    }
}

/// Every bundle directory in an executable path, outermost first, as
/// `is_bundle` judges each. A helper matches its outer app's id and a nested
/// app its own. A directory `is_bundle` couldn't judge is `None` in its place
/// when it is named `.app` or lies inside a bundle. Above the outermost bundle,
/// any other directory that couldn't be judged counts as no bundle, so a tool
/// in a folder the daemon may not read isn't held as unknown.
pub fn bundle_dirs(path: &str, is_bundle: impl Fn(&str) -> Option<bool>) -> Vec<Option<&str>> {
    let mut inside = false;
    path.match_indices('/')
        .map(|(i, _)| &path[..i])
        .filter(|dir| !dir.is_empty())
        .filter_map(|dir| match is_bundle(dir) {
            Some(true) => {
                inside = true;
                Some(Some(dir))
            }
            Some(false) => None,
            None if inside || named_app(dir) => Some(None),
            None => None,
        })
        .collect()
}

/// Whether the last part of `dir` ends in `.app`, in any case.
pub(crate) fn named_app(dir: &str) -> bool {
    std::path::Path::new(dir)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("app"))
}

/// The system calls app exclusion needs. `windows.rs` binds the real ones.
pub trait SystemWindows: Send + Sync {
    /// Owner pids of on-screen windows, or `None` when the read failed.
    fn on_screen_owners(&self) -> Option<Vec<i32>>;
    fn process_identity(&self, pid: i32) -> Option<ProcessId>;
    fn executable_path(&self, pid: i32) -> Option<String>;
    fn bundle_id(&self, app_path: &str) -> Option<String>;
    /// Whether `dir` is a bundle: it holds `Contents/Info.plist`, or it is
    /// named `.app` and holds `Info.plist` or `WrappedBundle`. `None` when a
    /// check failed for a reason other than the file being absent.
    fn is_bundle(&self, dir: &str) -> Option<bool>;
}

/// Bundle lookups by process, with the executable path each was read from. A
/// failed or incomplete lookup is not cached, so the next one asks again.
#[derive(Default)]
pub(crate) struct BundleCache {
    by_process: HashMap<ProcessId, (String, BundleOf)>,
}

impl BundleCache {
    pub(crate) fn lookup(
        &mut self,
        sys: &dyn SystemWindows,
        pid: i32,
    ) -> (Option<ProcessId>, BundleOf) {
        let Some(id) = sys.process_identity(pid) else {
            return (None, BundleOf::LookupFailed);
        };
        let path = sys.executable_path(pid);
        // `exec` keeps the pid and start time, so a changed path means another
        // program now runs under this identity.
        if let (Some(path), Some((known_path, known))) = (&path, self.by_process.get(&id))
            && path == known_path
        {
            return (Some(id), known.clone());
        }
        self.by_process.remove(&id);
        let mut inner_missing = false;
        let bundle = match &path {
            None => BundleOf::LookupFailed,
            Some(path) => {
                let apps = bundle_dirs(path, |dir| sys.is_bundle(dir));
                match apps.split_first() {
                    None => BundleOf::NoApp,
                    Some((None, _)) => BundleOf::LookupFailed,
                    Some((Some(outer), inner)) => match sys.bundle_id(outer) {
                        None => BundleOf::LookupFailed,
                        Some(id) => {
                            let mut ids = vec![id];
                            for app in inner {
                                match app.and_then(|app| sys.bundle_id(app)) {
                                    Some(id) => ids.push(id),
                                    None => inner_missing = true,
                                }
                            }
                            if inner_missing {
                                BundleOf::Incomplete(ids)
                            } else {
                                BundleOf::App(ids)
                            }
                        }
                    },
                }
            }
        };
        if bundle == BundleOf::LookupFailed {
            return (Some(id), bundle);
        }
        // A pid reused between the two reads would cache the new process's
        // bundle under the old identity.
        if sys.process_identity(pid) != Some(id) {
            return (Some(id), BundleOf::LookupFailed);
        }
        if !inner_missing && let Some(path) = path {
            self.by_process.insert(id, (path, bundle.clone()));
        }
        (Some(id), bundle)
    }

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
    /// The capture run that started this stream.
    run: u64,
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
pub(crate) struct CoverageBook {
    streams: BTreeMap<StreamId, FilterRecord>,
}

impl CoverageBook {
    /// A new stream, started with `set` as its first filter. Its coverage
    /// starts at `at`.
    pub(crate) fn add_stream(
        &mut self,
        s: StreamId,
        display_id: u32,
        run: u64,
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
                run,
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
    /// Returns whether the update was the stream's current one.
    pub(crate) fn fail(&mut self, s: StreamId, generation: u64) -> bool {
        let Some(r) = self.current(s, generation) else {
            return false;
        };
        r.covered.clear();
        r.pending = None;
        r.applied = None;
        true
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

    pub(crate) fn stream_ids(&self) -> Vec<StreamId> {
        self.streams.keys().copied().collect()
    }

    pub(crate) fn has_stream(&self, s: StreamId) -> bool {
        self.streams.contains_key(&s)
    }

    /// Each stream's display and capture run.
    fn displays(&self) -> Vec<(u32, u64)> {
        self.streams
            .values()
            .map(|r| (r.display_id, r.run))
            .collect()
    }

    fn run_of(&self, s: StreamId) -> Option<u64> {
        self.streams.get(&s).map(|r| r.run)
    }

    fn display_of(&self, s: StreamId) -> Option<u32> {
        self.streams.get(&s).map(|r| r.display_id)
    }
}

/// The host clock now, in nanoseconds, or `None` when the read is invalid.
/// Coverage times use it (design section 1.3).
pub(crate) fn host_now() -> Option<HostNs> {
    // SAFETY: the host time clock is a process-wide singleton.
    let t = unsafe { CMClock::host_time_clock().time() };
    host_ns(t.flags.contains(CMTimeFlags::Valid), t.value, t.timescale)
}

pub(crate) fn host_ns(valid: bool, value: i64, timescale: i32) -> Option<HostNs> {
    if !valid || timescale <= 0 || value < 0 {
        return None;
    }
    HostNs::try_from(value as i128 * 1_000_000_000 / timescale as i128).ok()
}

/// What a stream's filter excludes: the indexes of listed apps among those
/// passed, and the process identities read for those apps and for ChronicleUI.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Targets {
    pub listed: Vec<usize>,
    pub set: BTreeSet<ProcessId>,
    /// A ChronicleUI pid whose identity couldn't be read, so it isn't in `set`.
    pub ui_unresolved: bool,
}

struct Inner {
    excluded: BTreeSet<String>,
    book: CoverageBook,
    hold: Option<Hold>,
    /// The processes drops have named since the hold began, to tell a new one
    /// apart. Cleared when the hold clears.
    blamed: HashSet<ProcessId>,
    last_update_error: Option<String>,
    /// Set while the settings file can't be read. Every image frame drops.
    settings_unreadable: bool,
    /// Displays that got a hold-start event and no hold-end yet, with the
    /// hold's start in Unix ms. Retiring a display's stream removes it with no
    /// hold-end.
    held_displays: BTreeMap<u32, i64>,
    last_refresh_settled: Option<bool>,
    /// Hold starts and ends not yet logged, oldest first.
    hold_log: VecDeque<HoldLogEntry>,
    /// Entries dropped from a full `hold_log` since it was last taken.
    hold_log_dropped: u64,
    /// Each app's SCK bundle id from the last SCK read, by process. `None`
    /// until the first read, which runs before any stream starts.
    sck_ids: Option<HashMap<ProcessId, String>>,
    /// Window owners the last SCK read lacked, and how far each is checked.
    /// An owner with no entry is unchecked.
    unknown: HashMap<ProcessId, Note>,
}

/// How far the SCK reads have checked a window owner they lack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Note {
    /// The gate first saw it at this time.
    Seen(Instant),
    /// A read begun at this time, after the gate saw it, lacked it.
    Lacked(Instant),
    /// A read begun `FOLLOW_UP` or more after that one lacked it too. It is
    /// judged by path only.
    Checked,
}

/// How long after the first read that lacks an owner a second read must begin
/// to check it. SCK can list a new app later than its first window shows. It
/// is a minimum, not a schedule. A recheck, or a drop that names no new
/// process, waits for the refresh backoff. Other triggers can read sooner.
const FOLLOW_UP: Duration = Duration::from_secs(1);

/// The most hold changes kept for the log. Past it the oldest is dropped.
const HOLD_LOG_CAP: usize = 32;

/// One hold start or end, for the daemon's log. It names no app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldLogEntry {
    pub started: bool,
    pub kind: HoldKind,
    /// How long the hold lasted. Zero for a start.
    pub held_ms: i64,
}

impl Inner {
    fn sck_view(&self) -> SckView<'_> {
        SckView {
            ids: self.sck_ids.as_ref(),
            unknown: Some(&self.unknown),
        }
    }

    /// Note each owner in `owners` the last SCK read lacked and no note has,
    /// as first seen now. A full table evicts an entry, which makes that
    /// owner unchecked again.
    fn note_unknown(&mut self, owners: &[(Option<ProcessId>, BundleOf)]) {
        let Some(ids) = &self.sck_ids else {
            return;
        };
        let now = Instant::now();
        for p in owners.iter().filter_map(|(id, _)| *id) {
            if ids.contains_key(&p) || self.unknown.contains_key(&p) {
                continue;
            }
            if self.unknown.len() >= UNKNOWN_CAP
                && let Some(evict) = self.unknown.keys().next().copied()
            {
                self.unknown.remove(&evict);
            }
            self.unknown.insert(p, Note::Seen(now));
        }
    }

    fn log_hold(&mut self, started: bool, kind: HoldKind, held_ms: i64) {
        if self.hold_log.len() == HOLD_LOG_CAP {
            self.hold_log.pop_front();
            self.hold_log_dropped += 1;
        }
        self.hold_log.push_back(HoldLogEntry {
            started,
            kind,
            held_ms,
        });
    }
}

/// A display's picture capture paused or resumed for a hold. Each display
/// gets a start when a hold covers it. Once no hold is left, the next accepted
/// frame on any display ends every held display, at that frame's time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldEvent {
    pub run: u64,
    pub display_id: u32,
    pub started: bool,
    pub wall_ms: i64,
    pub uptime: Instant,
}

/// When a frame was taken, on the wall clock and the uptime clock.
#[derive(Debug, Clone, Copy)]
pub struct FrameTime {
    pub wall_ms: i64,
    pub uptime: Instant,
}

impl FrameTime {
    pub fn now() -> Self {
        Self {
            wall_ms: unix_ms(),
            uptime: Instant::now(),
        }
    }
}

/// How a hold changed.
#[derive(PartialEq, Eq)]
enum HoldChange {
    Started,
    Ended,
    Same,
}

/// The most processes `Inner::blamed` keeps. Past it, no process counts as
/// new, which means fewer refreshes. The hold still drops frames.
const BLAMED_CAP: usize = 64;

/// The most entries `Inner::unknown` keeps.
const UNKNOWN_CAP: usize = 256;

/// What the last SCK read says about window owners.
#[derive(Clone, Copy, Default)]
struct SckView<'a> {
    ids: Option<&'a HashMap<ProcessId, String>>,
    unknown: Option<&'a HashMap<ProcessId, Note>>,
}

impl<'a> SckView<'a> {
    /// The owner's SCK id, when it is on `excluded` and isn't ChronicleUI's.
    fn listed(&self, id: Option<ProcessId>, excluded: &BTreeSet<String>) -> Option<&'a str> {
        let sck_id = self.ids?.get(&id?)?;
        (sck_id != crate::engine::UI_BUNDLE_ID && excluded.contains(sck_id))
            .then_some(sck_id.as_str())
    }

    /// Whether the owner is still unknown: an SCK read exists, the last one
    /// lacked it, and the reads haven't checked it yet.
    fn unsettled(&self, id: ProcessId) -> bool {
        self.ids.is_some_and(|ids| !ids.contains_key(&id))
            && !self
                .unknown
                .is_some_and(|u| u.get(&id) == Some(&Note::Checked))
    }
}

/// Why capture is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldKind {
    Launching,
    NotListed,
    FilterFailed,
    CheckSlow,
    LookupFailed,
    SettingsUnreadable,
}

impl HoldKind {
    /// The kind's name in logs and on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            HoldKind::Launching => "launching",
            HoldKind::NotListed => "not_listed",
            HoldKind::FilterFailed => "filter_failed",
            HoldKind::CheckSlow => "check_slow",
            HoldKind::LookupFailed => "lookup_failed",
            HoldKind::SettingsUnreadable => "settings_unreadable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub kind: HoldKind,
    pub bundle_id: Option<String>,
    /// Unix time in milliseconds when the hold began.
    pub since_ms: i64,
}

/// What the gate does with one frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Safe,
    Drop {
        kind: HoldKind,
        bundle_id: Option<String>,
    },
    /// The frame's stream is no longer in the book. It is dropped with no hold
    /// and no refresh.
    Retired,
}

/// Decides one frame (design section 1.5). It is safe when `snapshot` was read
/// after `frame_at` and every on-screen window owned by a listed app, or by a
/// process whose lookup failed, is covered on every stream at or before
/// `frame_at`. An empty book covers nothing.
#[cfg(test)]
pub(crate) fn verdict(
    frame_at: HostNs,
    snapshot: Option<&Snapshot>,
    excluded: &BTreeSet<String>,
    book: &CoverageBook,
) -> Verdict {
    judge(frame_at, snapshot, excluded, book, SckView::default()).0
}

/// What the gate does with one frame (see `verdict`), with the process whose
/// window caused a drop, when known.
fn judge(
    frame_at: HostNs,
    snapshot: Option<&Snapshot>,
    excluded: &BTreeSet<String>,
    book: &CoverageBook,
    sck: SckView,
) -> (Verdict, Option<ProcessId>) {
    let check_slow = Verdict::Drop {
        kind: HoldKind::CheckSlow,
        bundle_id: None,
    };
    let Some(owners) = snapshot
        .filter(|s| s.read_at > frame_at)
        .and_then(|s| s.owners.as_ref())
    else {
        return (check_slow, None);
    };
    judge_owners(frame_at, owners, excluded, book, sck)
}

/// `judge` for owners already read, with no check of when. An owner is
/// listed by its path or its SCK id, even when its path lookup failed. An
/// unlisted owner with a failed or incomplete lookup drops as `LookupFailed`.
/// An unlisted owner with a full lookup, which `sck` calls unsettled, drops as
/// `Launching` with no app, so it waits for the SCK reads to check it.
fn judge_owners(
    frame_at: HostNs,
    owners: &[(Option<ProcessId>, BundleOf)],
    excluded: &BTreeSet<String>,
    book: &CoverageBook,
    sck: SckView,
) -> (Verdict, Option<ProcessId>) {
    let streams = book.stream_ids();
    for (id, bundle) in owners {
        let failure = match bundle
            .listed_in(excluded)
            .or_else(|| sck.listed(*id, excluded))
        {
            Some(listed) => Verdict::Drop {
                kind: HoldKind::Launching,
                bundle_id: Some(listed.to_string()),
            },
            None if matches!(bundle, BundleOf::LookupFailed | BundleOf::Incomplete(_)) => {
                Verdict::Drop {
                    kind: HoldKind::LookupFailed,
                    bundle_id: None,
                }
            }
            None if id.is_some_and(|p| sck.unsettled(p)) => Verdict::Drop {
                kind: HoldKind::Launching,
                bundle_id: None,
            },
            None => continue,
        };
        let covered = id.is_some_and(|p| {
            !streams.is_empty()
                && streams
                    .iter()
                    .all(|s| book.covered_from(*s, p).is_some_and(|t| t <= frame_at))
        });
        if !covered {
            return (failure, *id);
        }
    }
    (Verdict::Safe, None)
}

/// Point every stream in `book` at `set`, and submit an update to each whose
/// filter differs and has none outstanding (design section 2.4, steps 2-4).
pub(crate) fn plan_refresh(
    book: &mut CoverageBook,
    set: &BTreeSet<ProcessId>,
    now: Instant,
) -> Vec<(StreamId, u64, BTreeSet<ProcessId>)> {
    book.stream_ids()
        .into_iter()
        .filter_map(|s| {
            book.set_target(s, set.clone());
            book.submit(s, now)
                .map(|(generation, sent)| (s, generation, sent))
        })
        .collect()
}

/// Changes one running stream's filter to exclude `set`. `done` gets the
/// update's error, or `None` once it completed.
pub trait FilterUpdater {
    fn update(
        &self,
        stream: StreamId,
        set: &BTreeSet<ProcessId>,
        done: Box<dyn FnOnce(Option<String>) + Send>,
    );
}

/// How long a frame waits for its window snapshot: the larger of 20 ms and
/// three times spike S2's p95 delay of 16.3 ms.
pub const CHECK_BUDGET: Duration = Duration::from_millis(49);

/// How often the checker reads the windows while a hold a frame started is
/// active.
const RECHECK: Duration = Duration::from_secs(2);

/// The on-screen window owners at one moment, each with its app.
#[derive(Debug)]
pub struct Snapshot {
    /// Host time taken before the read started.
    pub read_at: HostNs,
    /// `None` when the window-list read failed.
    pub owners: Option<Vec<(Option<ProcessId>, BundleOf)>>,
}

#[derive(Default)]
struct CheckState {
    latest: Option<Arc<Snapshot>>,
    /// The newest frame time waiting for a snapshot.
    wanted: Option<HostNs>,
    last_read: Option<Instant>,
    holding: bool,
}

impl CheckState {
    fn read_due(&self, recheck: Duration) -> bool {
        let newer_wanted = self
            .wanted
            .is_some_and(|w| self.latest.as_ref().is_none_or(|s| s.read_at <= w));
        let recheck_due = self.holding && self.last_read.is_none_or(|at| at.elapsed() >= recheck);
        newer_wanted || recheck_due
    }
}

/// The excluded list, every stream's filter coverage, and the checker that
/// reads window snapshots. The engine, the gate and the daemon share it.
///
/// Its lock `inner` may be held while taking `check`, never the reverse. Call
/// `snapshot_after` with neither held. The `spawner` lock is taken only to
/// start the checker, with neither held.
pub struct ExclusionState {
    inner: Mutex<Inner>,
    sys: Arc<dyn SystemWindows>,
    next_stream: AtomicU64,
    check: Mutex<CheckState>,
    /// Wakes the checker for a new request or a hold.
    wake: Condvar,
    /// Wakes waiting frames when a snapshot is stored.
    fresh: Condvar,
    /// Whether the checker runs, and when to retry a failed spawn.
    spawner: Mutex<Spawner>,
    spawn: SpawnChecker,
    recheck: Duration,
    /// How long a frame waits for its window snapshot.
    check_budget: Duration,
    events: Option<tokio::sync::mpsc::UnboundedSender<HoldEvent>>,
    /// Set by a request until the refresh takes it, so repeated requests
    /// notify `refresh_wanted` once. A drop by a new process notifies again.
    refresh_requested: AtomicBool,
    /// Set when a drop names a process no drop has named since the hold began.
    new_blocker: AtomicBool,
    /// Wakes whoever runs the exclusion refresh.
    pub refresh_wanted: Arc<tokio::sync::Notify>,
    /// Notified after each hold event sent.
    pub hold_events_ready: Arc<tokio::sync::Notify>,
    /// Debug fault hooks: until when the checker reads no windows, and until
    /// when `target_for` lists no app.
    #[cfg(debug_assertions)]
    debug_faults: Mutex<DebugFaults>,
    #[cfg(test)]
    refresh_notified: AtomicU64,
}

#[cfg(debug_assertions)]
#[derive(Default)]
struct DebugFaults {
    checker_parked_until: Option<Instant>,
    lookup_hidden_until: Option<Instant>,
}

/// How long a debug fault hook lasts.
#[cfg(debug_assertions)]
const DEBUG_FAULT_FOR: Duration = Duration::from_secs(60);

impl ExclusionState {
    pub fn new(sys: Arc<dyn SystemWindows>) -> Self {
        Self {
            inner: Mutex::new(Inner {
                excluded: BTreeSet::new(),
                book: CoverageBook::default(),
                hold: None,
                blamed: HashSet::new(),
                last_update_error: None,
                settings_unreadable: false,
                held_displays: BTreeMap::new(),
                last_refresh_settled: None,
                hold_log: VecDeque::new(),
                hold_log_dropped: 0,
                sck_ids: None,
                unknown: HashMap::new(),
            }),
            sys,
            next_stream: AtomicU64::new(1),
            check: Mutex::default(),
            wake: Condvar::new(),
            fresh: Condvar::new(),
            spawner: Mutex::new(Spawner::default()),
            spawn: Box::new(spawn_checker),
            recheck: RECHECK,
            check_budget: CHECK_BUDGET,
            events: None,
            refresh_requested: AtomicBool::new(false),
            new_blocker: AtomicBool::new(false),
            refresh_wanted: Arc::new(tokio::sync::Notify::new()),
            hold_events_ready: Arc::new(tokio::sync::Notify::new()),
            #[cfg(debug_assertions)]
            debug_faults: Mutex::new(DebugFaults::default()),
            #[cfg(test)]
            refresh_notified: AtomicU64::new(0),
        }
    }

    fn check_lock(&self) -> MutexGuard<'_, CheckState> {
        self.check.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A snapshot read after host time `t`, or `None` when none arrives within
    /// `check_budget`. Also `None`, without asking the checker, while the list
    /// is empty: the gate needs no snapshot then.
    pub fn snapshot_after(self: &Arc<Self>, t: HostNs) -> Option<Arc<Snapshot>> {
        if self.lock().excluded.is_empty() {
            return None;
        }
        if !self.start_checker() {
            return None;
        }
        let deadline = Instant::now() + self.check_budget;
        let mut check = self.check_lock();
        loop {
            if let Some(snap) = check.latest.as_ref().filter(|s| s.read_at > t) {
                return Some(Arc::clone(snap));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            check.wanted = Some(check.wanted.map_or(t, |w| w.max(t)));
            self.wake.notify_one();
            check = self
                .fresh
                .wait_timeout(check, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// `check_frame_at` with the frame stamped now.
    #[cfg(test)]
    pub fn check_frame(
        self: &Arc<Self>,
        stream: StreamId,
        display_id: u32,
        host_ns: Option<HostNs>,
    ) -> Verdict {
        self.check_frame_at(stream, display_id, host_ns, FrameTime::now())
    }

    /// Decides one frame from stream `stream`, taken at host time `host_ns`
    /// and stamped `at`. Every frame drops while the settings file can't be
    /// read. A release carries `at`, so the frame lies inside the span that
    /// opens.
    pub fn check_frame_at(
        self: &Arc<Self>,
        stream: StreamId,
        display_id: u32,
        host_ns: Option<HostNs>,
        at: FrameTime,
    ) -> Verdict {
        {
            let mut inner = self.lock();
            if inner.settings_unreadable && !inner.book.has_stream(stream) {
                return Verdict::Retired;
            }
            if let Some(v) = self.unreadable_drop(&mut inner, stream, display_id, at) {
                return v;
            }
            if inner.excluded.is_empty() {
                if inner.book.has_stream(stream) {
                    self.note(&mut inner, stream, display_id, &Verdict::Safe, at);
                }
                return Verdict::Safe;
            }
        }
        let mut new_process = false;
        let (result, change) = match host_ns {
            None => {
                let mut inner = self.lock();
                if !inner.book.has_stream(stream) {
                    return Verdict::Retired;
                }
                if let Some(v) = self.unreadable_drop(&mut inner, stream, display_id, at) {
                    return v;
                }
                let v = Verdict::Drop {
                    kind: HoldKind::CheckSlow,
                    bundle_id: None,
                };
                let change = self.note(&mut inner, stream, display_id, &v, at);
                (v, change)
            }
            Some(t) => {
                let snapshot = self.snapshot_after(t);
                let mut inner = self.lock();
                if !inner.book.has_stream(stream) {
                    return Verdict::Retired;
                }
                if let Some(v) = self.unreadable_drop(&mut inner, stream, display_id, at) {
                    return v;
                }
                if let Some(owners) = snapshot.as_deref().and_then(|s| s.owners.as_deref()) {
                    inner.note_unknown(owners);
                }
                let (v, blocker) = judge(
                    t,
                    snapshot.as_deref(),
                    &inner.excluded,
                    &inner.book,
                    inner.sck_view(),
                );
                let change = self.note(&mut inner, stream, display_id, &v, at);
                if let Some(p) = blocker
                    && !inner.blamed.contains(&p)
                    && inner.blamed.len() < BLAMED_CAP
                {
                    inner.blamed.insert(p);
                    new_process = true;
                }
                (v, change)
            }
        };
        if change == HoldChange::Started {
            self.start_checker();
        }
        if new_process {
            // Wake the refresh even with a request outstanding, so the new
            // process resets the backoff at once.
            self.new_blocker.store(true, Ordering::Release);
            self.refresh_requested.store(true, Ordering::Release);
            self.notify_refresh();
        } else if matches!(result, Verdict::Drop { .. }) {
            self.request_refresh();
        }
        result
    }

    fn notify_refresh(&self) {
        #[cfg(test)]
        self.refresh_notified.fetch_add(1, Ordering::Relaxed);
        self.refresh_wanted.notify_one();
    }

    /// Ask for an exclusion refresh. Requests coalesce until
    /// `take_refresh_request` takes them.
    pub fn request_refresh(&self) {
        if !self.refresh_requested.swap(true, Ordering::AcqRel) {
            self.notify_refresh();
        }
    }

    /// A `SettingsUnreadable` drop while the flag is set. `check_frame_at` asks
    /// again under its second lock, since the flag can change while it waits
    /// for a snapshot.
    fn unreadable_drop(
        &self,
        inner: &mut Inner,
        stream: StreamId,
        display_id: u32,
        at: FrameTime,
    ) -> Option<Verdict> {
        if !inner.settings_unreadable {
            return None;
        }
        let v = Verdict::Drop {
            kind: HoldKind::SettingsUnreadable,
            bundle_id: None,
        };
        self.note(inner, stream, display_id, &v, at);
        Some(v)
    }

    /// Apply one frame's verdict to the hold and to its display's span
    /// (design section 3.1). The hold keeps its start while its kind changes.
    fn note(
        &self,
        inner: &mut Inner,
        stream: StreamId,
        display_id: u32,
        v: &Verdict,
        at: FrameTime,
    ) -> HoldChange {
        match v {
            Verdict::Safe => {
                if let Some(run) = inner.book.run_of(stream)
                    && inner.held_displays.remove(&display_id).is_some()
                {
                    self.send(run, display_id, false, at);
                }
                let ended = self.clear_hold(inner);
                if inner.hold.is_none() {
                    self.release_held(inner, at);
                }
                if ended {
                    HoldChange::Ended
                } else {
                    HoldChange::Same
                }
            }
            Verdict::Drop { kind, bundle_id } => {
                let change = match inner.hold.as_mut() {
                    None => {
                        // The frame's own time, so Status and the timeline's
                        // break agree on when the hold began.
                        inner.hold = Some(Hold {
                            kind: *kind,
                            bundle_id: bundle_id.clone(),
                            since_ms: at.wall_ms,
                        });
                        inner.log_hold(true, *kind, 0);
                        HoldChange::Started
                    }
                    Some(h) => {
                        follow_cause(h, *kind, bundle_id);
                        HoldChange::Same
                    }
                };
                if change == HoldChange::Started {
                    self.holding_locked(inner, true);
                }
                self.start_held_displays(inner, at);
                change
            }
            Verdict::Retired => HoldChange::Same,
        }
    }

    /// True once after a request. Clears it, so the next request notifies
    /// again.
    pub fn take_refresh_request(&self) -> bool {
        self.refresh_requested.swap(false, Ordering::AcqRel)
    }

    pub fn hold(&self) -> Option<Hold> {
        self.lock().hold.clone()
    }

    /// True once after a drop named a process no drop had named since the hold
    /// began.
    pub fn take_new_blocker(&self) -> bool {
        self.new_blocker.swap(false, Ordering::AcqRel)
    }

    /// Point every stream at `set` and return the updates to send.
    pub(crate) fn plan_refresh(
        &self,
        set: &BTreeSet<ProcessId>,
        now: Instant,
    ) -> Vec<(StreamId, u64, BTreeSet<ProcessId>)> {
        plan_refresh(&mut self.lock().book, set, now)
    }

    /// Record how an update ended. It completes only with no error and a
    /// clock read. Anything else fails it.
    pub(crate) fn finish_update(
        &self,
        s: StreamId,
        generation: u64,
        error: Option<String>,
        at: Option<HostNs>,
    ) {
        let mut inner = self.lock();
        match (error, at) {
            (None, Some(at)) => inner.book.complete(s, generation, at),
            (error, _) => {
                if inner.book.fail(s, generation) {
                    inner.last_update_error =
                        Some(error.unwrap_or_else(|| "no clock read at completion".into()));
                }
            }
        }
    }

    /// The last failed update's error, if any since the last call.
    pub fn take_update_error(&self) -> Option<String> {
        self.lock().last_update_error.take()
    }

    pub(crate) fn time_out(&self, s: StreamId, generation: u64) {
        self.lock().book.time_out(s, generation);
    }

    /// True when no update is pending and every filter is its target.
    pub fn settled(&self) -> bool {
        self.lock().book.settled()
    }

    /// The display and submit time of the oldest pending update.
    pub fn pending_since(&self) -> Option<(u32, Instant)> {
        self.lock().book.pending_since()
    }

    #[cfg(test)]
    fn refresh_notifies(&self) -> u64 {
        self.refresh_notified.load(Ordering::Relaxed)
    }

    /// Test helper: turn the checker's 2 s rechecks on or off. Turning them on
    /// also starts the checker. In production `note` sets the flag through
    /// `holding_locked`, and `check_frame_at` starts the checker.
    #[cfg(test)]
    pub(crate) fn set_holding(self: &Arc<Self>, holding: bool) {
        self.check_lock().holding = holding;
        if holding {
            self.start_checker();
        }
        self.wake.notify_one();
    }

    /// Starts the checker if it isn't running. A failed spawn is retried after
    /// a backoff from 1 s, doubling to 30 s. False while it isn't running.
    fn start_checker(self: &Arc<Self>) -> bool {
        let mut spawner = self.spawner.lock().unwrap_or_else(|p| p.into_inner());
        if spawner.started {
            return true;
        }
        let now = Instant::now();
        if spawner.next_try.is_some_and(|t| now < t) {
            return false;
        }
        match (self.spawn)(Arc::downgrade(self)) {
            Ok(()) => {
                spawner.started = true;
                true
            }
            Err(e) => {
                if spawner.backoff == SPAWN_BACKOFF_FIRST {
                    log::error!("exclusion checker thread failed to start: {e}");
                } else {
                    log::debug!("exclusion checker thread failed to start again: {e}");
                }
                spawner.next_try = Some(now + spawner.backoff);
                spawner.backoff = (spawner.backoff * 2).min(SPAWN_BACKOFF_MAX);
                false
            }
        }
    }

    #[cfg(test)]
    fn checker_started(&self) -> bool {
        self.spawner.lock().unwrap().started
    }

    /// Whether a stored screenshot must leave out process `pid`'s app name,
    /// bundle id and window title: its app is listed by path or SCK id, its
    /// lookup failed, or no SCK read has settled it yet. An empty list hides
    /// nothing (design section 5).
    pub fn hides_process(&self, pid: i32) -> bool {
        let excluded = self.lock().excluded.clone();
        if excluded.is_empty() {
            return false;
        }
        let (id, bundle) = BundleCache::default().lookup(&*self.sys, pid);
        match bundle {
            BundleOf::LookupFailed | BundleOf::Incomplete(_) => true,
            b => {
                let inner = self.lock();
                let sck = inner.sck_view();
                b.listed_in(&excluded).is_some()
                    || sck.listed(id, &excluded).is_some()
                    || id.is_some_and(|p| sck.unsettled(p))
            }
        }
    }

    /// Send hold events here.
    pub fn with_hold_events(
        mut self,
        events: tokio::sync::mpsc::UnboundedSender<HoldEvent>,
    ) -> Self {
        self.events = Some(events);
        self
    }

    #[cfg(test)]
    fn with_spawn(mut self, spawn: SpawnChecker) -> Self {
        self.spawn = spawn;
        self
    }

    fn send(&self, run: u64, display_id: u32, started: bool, at: FrameTime) {
        if let Some(events) = &self.events
            && events
                .send(HoldEvent {
                    run,
                    display_id,
                    started,
                    wall_ms: at.wall_ms,
                    uptime: at.uptime,
                })
                .is_ok()
        {
            self.hold_events_ready.notify_one();
        }
    }

    /// While a hold is active, start it on every running display that
    /// hasn't had a start.
    fn start_held_displays(&self, inner: &mut Inner, at: FrameTime) {
        let Some(since) = inner.hold.as_ref().map(|h| h.since_ms) else {
            return;
        };
        for (display_id, run) in inner.book.displays() {
            if let std::collections::btree_map::Entry::Vacant(e) =
                inner.held_displays.entry(display_id)
            {
                e.insert(since);
                // The gate judges frames in queue order, so a picture a
                // display already sent was stamped no later than `at`, up to
                // the gap between a frame's stamp and its enqueue.
                self.send(run, display_id, true, at);
            }
        }
    }

    /// A safe frame means every stream covers every excluded window, so release
    /// every held display at `at`. A still display sends the gate no frame. The
    /// recheck releases nothing, since its time is later than a waiting frame's.
    fn release_held(&self, inner: &mut Inner, at: FrameTime) {
        if inner.held_displays.is_empty() {
            return;
        }
        for (display_id, run) in inner.book.displays() {
            if inner.held_displays.remove(&display_id).is_some() {
                self.send(run, display_id, false, at);
            }
        }
        debug_assert!(
            inner.held_displays.is_empty(),
            "a held display not in the book"
        );
    }

    /// Clear any hold but `SettingsUnreadable`. Returns whether one cleared.
    fn clear_hold(&self, inner: &mut Inner) -> bool {
        if inner
            .hold
            .as_ref()
            .is_some_and(|h| h.kind != HoldKind::SettingsUnreadable)
        {
            if let Some(h) = inner.hold.take() {
                inner.log_hold(false, h.kind, unix_ms().saturating_sub(h.since_ms));
            }
            inner.blamed.clear();
            self.holding_locked(inner, false);
            return true;
        }
        false
    }

    /// Hold starts and ends since the last call, oldest first, and how many
    /// older ones a full queue dropped.
    pub fn take_hold_log(&self) -> (Vec<HoldLogEntry>, u64) {
        let mut inner = self.lock();
        let dropped = std::mem::take(&mut inner.hold_log_dropped);
        (inner.hold_log.drain(..).collect(), dropped)
    }

    /// Set the checker's recheck flag with `inner` held, so the flag always
    /// matches the hold that was set last. `inner` may be held while taking
    /// `check`, never the reverse.
    fn holding_locked(&self, _inner: &Inner, holding: bool) {
        self.check_lock().holding = holding;
        self.wake.notify_one();
    }

    /// After a successful lookup, relabels an app's hold as `FilterFailed`
    /// when the refresh didn't settle, or `NotListed` when the app is still
    /// uncovered. While the list is non-empty, a `Launching` or `LookupFailed`
    /// hold that names no app first takes the latest windows' current cause,
    /// which can name one.
    /// A missing snapshot or failed read counts as uncovered (design section
    /// 3.1).
    pub fn after_refresh(&self, settled: bool) {
        let latest = self.check_lock().latest.clone();
        let mut inner = self.lock();
        inner.last_refresh_settled = Some(settled);
        // A hold on an owner the last read lacked, or whose lookup failed, and
        // that its path doesn't list, names no app. Judge the latest windows
        // with this read's SCK ids, so it can name a listed app that isn't
        // covered yet.
        if !inner.excluded.is_empty()
            && let Some(snapshot) = latest.as_deref()
            && let Some(owners) = &snapshot.owners
            && inner.hold.as_ref().is_some_and(|h| {
                matches!(h.kind, HoldKind::Launching | HoldKind::LookupFailed)
                    && h.bundle_id.is_none()
            })
        {
            inner.note_unknown(owners);
            let v = judge_owners(
                snapshot.read_at,
                owners,
                &inner.excluded,
                &inner.book,
                inner.sck_view(),
            )
            .0;
            if let (Verdict::Drop { kind, bundle_id }, Some(h)) = (v, inner.hold.as_mut()) {
                follow_cause(h, kind, &bundle_id);
            }
        }
        let Some(app) = inner
            .hold
            .as_ref()
            .filter(|h| {
                matches!(
                    h.kind,
                    HoldKind::Launching | HoldKind::NotListed | HoldKind::FilterFailed
                )
            })
            .and_then(|h| h.bundle_id.clone())
        else {
            return;
        };
        let kind = if !settled {
            HoldKind::FilterFailed
        } else if still_uncovered(latest.as_deref(), &app, &inner.book, inner.sck_view()) {
            HoldKind::NotListed
        } else {
            // The refresh covered the app. The next frame or recheck clears
            // the hold.
            return;
        };
        if let Some(h) = inner.hold.as_mut() {
            h.kind = kind;
        }
    }

    /// Whether the last refresh settled, if one ran.
    pub fn last_refresh_settled(&self) -> Option<bool> {
        self.lock().last_refresh_settled
    }

    /// Hold capture while the settings file can't be read, or end that hold.
    pub fn set_settings_unreadable(&self, unreadable: bool) {
        let mut inner = self.lock();
        inner.settings_unreadable = unreadable;
        if unreadable {
            // No recheck clears this hold, so a frame hold it replaces stops
            // the rechecks.
            self.holding_locked(&inner, false);
            if inner.hold.is_none() {
                inner.log_hold(true, HoldKind::SettingsUnreadable, 0);
            }
            let since_ms = inner.hold.as_ref().map_or_else(unix_ms, |h| h.since_ms);
            inner.hold = Some(Hold {
                kind: HoldKind::SettingsUnreadable,
                bundle_id: None,
                since_ms,
            });
            self.start_held_displays(&mut inner, FrameTime::now());
        } else if inner
            .hold
            .as_ref()
            .is_some_and(|h| h.kind == HoldKind::SettingsUnreadable)
        {
            if let Some(h) = inner.hold.take() {
                inner.log_hold(false, h.kind, unix_ms().saturating_sub(h.since_ms));
            }
            inner.blamed.clear();
        }
    }

    /// Every stream is retired, so clear any hold but `SettingsUnreadable`.
    /// An empty book covers nothing, so the hold would last the whole stop.
    pub fn on_capture_stopped(&self) {
        let mut inner = self.lock();
        self.clear_hold(&mut inner);
    }

    /// The 2 s recheck: with the current windows and coverage, and no frame
    /// time, clear a hold that nothing on screen still needs, or update its
    /// kind and app to the current cause.
    fn recheck(&self, snapshot: &Snapshot) {
        let mut inner = self.lock();
        if inner
            .hold
            .as_ref()
            .is_none_or(|h| h.kind == HoldKind::SettingsUnreadable)
        {
            return;
        }
        // A frame judged while the list emptied can start a hold no frame
        // clears on a still screen. An empty list needs no window read.
        if inner.excluded.is_empty() {
            self.clear_hold(&mut inner);
            return;
        }
        let Some(owners) = &snapshot.owners else {
            return;
        };
        inner.note_unknown(owners);
        let sck = inner.sck_view();
        let (v, blocker) =
            judge_owners(snapshot.read_at, owners, &inner.excluded, &inner.book, sck);
        // While a hold is up, a blocker held only because the SCK reads haven't
        // settled it asks for a read, since a still screen sends no frames to
        // ask. A listed or checked blocker, or one whose lookup failed, never
        // asks.
        let unsettled_blocker = matches!(
            v,
            Verdict::Drop {
                kind: HoldKind::Launching,
                bundle_id: None
            }
        ) && blocker.is_some_and(|p| sck.unsettled(p));
        match v {
            Verdict::Safe => {
                self.clear_hold(&mut inner);
            }
            Verdict::Drop { kind, bundle_id } => {
                if let Some(h) = inner.hold.as_mut() {
                    follow_cause(h, kind, &bundle_id);
                }
            }
            Verdict::Retired => {}
        }
        drop(inner);
        if unsettled_blocker {
            self.request_refresh();
        }
    }

    #[cfg(test)]
    fn held_displays(&self) -> Vec<u32> {
        self.lock().held_displays.keys().copied().collect()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Replace the list. A hold for an app no longer on it clears, and so does
    /// any hold once the list is empty.
    pub fn set_excluded(&self, ids: impl IntoIterator<Item = String>) {
        let mut inner = self.lock();
        inner.excluded = ids.into_iter().collect();
        let removed = inner
            .hold
            .as_ref()
            .and_then(|h| h.bundle_id.as_ref())
            .is_some_and(|b| !inner.excluded.contains(b));
        if removed || inner.excluded.is_empty() {
            self.clear_hold(&mut inner);
        }
    }

    /// Debug fault hook: for a minute the checker reads no windows, so every
    /// checked frame waits out its budget and drops as `check_slow`.
    #[cfg(debug_assertions)]
    pub fn debug_park_checker(&self) {
        self.debug_faults.lock().unwrap().checker_parked_until =
            Some(Instant::now() + DEBUG_FAULT_FOR);
    }

    /// Debug fault hook: for a minute `target_for` lists no app, so the
    /// filters leave listed apps in and a settled refresh marks the hold
    /// `not_listed`.
    #[cfg(debug_assertions)]
    pub fn debug_hide_from_lookup(&self) {
        self.debug_faults.lock().unwrap().lookup_hidden_until =
            Some(Instant::now() + DEBUG_FAULT_FOR);
    }

    #[cfg(debug_assertions)]
    fn debug_checker_parked(&self) -> bool {
        self.debug_faults
            .lock()
            .unwrap()
            .checker_parked_until
            .is_some_and(|t| Instant::now() < t)
    }

    #[cfg(debug_assertions)]
    fn debug_lookup_hidden(&self) -> bool {
        self.debug_faults
            .lock()
            .unwrap()
            .lookup_hidden_until
            .is_some_and(|t| Instant::now() < t)
    }

    pub fn settings_unreadable(&self) -> bool {
        self.lock().settings_unreadable
    }

    pub fn excluded(&self) -> Vec<String> {
        self.lock().excluded.iter().cloned().collect()
    }

    /// Store an SCK read's ids. Notes on owners it shows go, and so do notes
    /// whose pid now names another process. An owner it lacks, first seen
    /// before `read_at`, is lacked once. One it lacked once, in a read begun
    /// `FOLLOW_UP` or more before `read_at`, is checked.
    fn settle_unknown(&self, sck_ids: HashMap<ProcessId, String>, read_at: Instant) {
        let noted: Vec<ProcessId> = self.lock().unknown.keys().copied().collect();
        let gone: HashSet<ProcessId> = noted
            .into_iter()
            .filter(|p| self.sys.process_identity(p.pid) != Some(*p))
            .collect();
        let mut inner = self.lock();
        inner
            .unknown
            .retain(|p, _| !gone.contains(p) && !sck_ids.contains_key(p));
        for note in inner.unknown.values_mut() {
            *note = match *note {
                Note::Seen(at) if at < read_at => Note::Lacked(read_at),
                Note::Lacked(at) if read_at >= at + FOLLOW_UP => Note::Checked,
                n => n,
            };
        }
        inner.sck_ids = Some(sck_ids);
    }

    /// Targets for `ui_pids` and `apps`, given as (pid, SCK bundle id) from one
    /// SCK read begun at `read_at`. An app is listed by its path's bundle ids
    /// or by its SCK id, and ChronicleUI by neither. Keeps every app's SCK id
    /// for the gate. An owner the gate has seen, which two later reads lack,
    /// the second begun `FOLLOW_UP` or more after the first, counts as checked
    /// until a later read shows it.
    /// No lock held during lookups.
    pub fn target_for(&self, ui_pids: &[i32], apps: &[(i32, &str)], read_at: Instant) -> Targets {
        let excluded = self.lock().excluded.clone();
        let mut targets = Targets::default();
        let mut sck_ids = HashMap::new();
        #[cfg(debug_assertions)]
        let hidden = self.debug_lookup_hidden();
        #[cfg(not(debug_assertions))]
        let hidden = false;
        let mut cache = BundleCache::default();
        for (i, (pid, sck_id)) in apps.iter().enumerate() {
            if excluded.is_empty() || hidden {
                if let Some(id) = self.sys.process_identity(*pid) {
                    sck_ids.insert(id, sck_id.to_string());
                }
                continue;
            }
            let (id, bundle) = cache.lookup(&*self.sys, *pid);
            if let Some(id) = id {
                sck_ids.insert(id, sck_id.to_string());
            }
            let by_path = bundle.listed_in(&excluded).is_some()
                && bundle.own_id() != Some(crate::engine::UI_BUNDLE_ID);
            let by_sck = *sck_id != crate::engine::UI_BUNDLE_ID && excluded.contains(*sck_id);
            if by_path || by_sck {
                targets.listed.push(i);
                if let Some(id) = id {
                    targets.set.insert(id);
                }
            }
        }
        self.settle_unknown(sck_ids, read_at);
        for pid in ui_pids {
            match self.sys.process_identity(*pid) {
                Some(id) => {
                    targets.set.insert(id);
                }
                None => targets.ui_unresolved = true,
            }
        }
        targets
    }

    /// Retire streams. Their displays leave `held_displays`, since a stopped
    /// stream's span already ended.
    pub(crate) fn retire_all(&self, ids: &[StreamId]) {
        let mut inner = self.lock();
        for id in ids {
            if let Some(display_id) = inner.book.display_of(*id) {
                inner.held_displays.remove(&display_id);
            }
            inner.book.retire(*id);
        }
    }

    #[cfg(test)]
    pub(crate) fn covered_from(&self, s: StreamId, p: ProcessId) -> Option<HostNs> {
        self.lock().book.covered_from(s, p)
    }

    #[cfg(test)]
    fn stream_ids(&self) -> Vec<StreamId> {
        self.lock().book.stream_ids()
    }
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Whether `snapshot` shows a window of `app`, by path or SCK id, that
/// `book` doesn't cover on every stream. No snapshot counts as uncovered.
fn still_uncovered(
    snapshot: Option<&Snapshot>,
    app: &str,
    book: &CoverageBook,
    sck: SckView,
) -> bool {
    let Some(owners) = snapshot.and_then(|s| s.owners.as_ref()) else {
        return true;
    };
    let excluded = BTreeSet::from([app.to_string()]);
    let mine: Vec<_> = owners
        .iter()
        .filter(|(id, b)| b.listed_in(&excluded).is_some() || sck.listed(*id, &excluded).is_some())
        .cloned()
        .collect();
    judge_owners(HostNs::MAX, &mine, &excluded, book, sck).0 != Verdict::Safe
}

/// Follow a hold to a new cause (design section 3.1). A `Launching` cause
/// never replaces `NotListed` or `FilterFailed` for the same app. The hold
/// keeps its start.
fn follow_cause(h: &mut Hold, kind: HoldKind, bundle_id: &Option<String>) {
    let keep = kind == HoldKind::Launching
        && matches!(h.kind, HoldKind::NotListed | HoldKind::FilterFailed)
        && h.bundle_id == *bundle_id;
    if !keep {
        h.kind = kind;
        h.bundle_id = bundle_id.clone();
    }
}

/// Starts a checker thread.
type SpawnChecker = Box<dyn Fn(Weak<ExclusionState>) -> std::io::Result<()> + Send + Sync>;

const SPAWN_BACKOFF_FIRST: Duration = Duration::from_secs(1);
const SPAWN_BACKOFF_MAX: Duration = Duration::from_secs(30);

struct Spawner {
    started: bool,
    next_try: Option<Instant>,
    backoff: Duration,
}

impl Default for Spawner {
    fn default() -> Self {
        Self {
            started: false,
            next_try: None,
            backoff: SPAWN_BACKOFF_FIRST,
        }
    }
}

fn spawn_checker(state: Weak<ExclusionState>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("exclusion-checker".into())
        .spawn(move || run_checker(state))
        .map(|_| ())
}

/// The checker thread. It keeps only a `Weak` between loop passes. Once every
/// other owner drops the state, it ends after its current wait or read.
fn run_checker(state: Weak<ExclusionState>) {
    let mut cache = BundleCache::default();
    let mut clock_retry = Duration::from_millis(10);
    loop {
        let Some(state) = state.upgrade() else {
            return;
        };
        #[cfg(debug_assertions)]
        if state.debug_checker_parked() {
            drop(state);
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        {
            let check = state.check_lock();
            if !check.read_due(state.recheck) {
                let wait = match (check.holding, check.last_read) {
                    (true, Some(at)) => state
                        .recheck
                        .saturating_sub(at.elapsed())
                        .max(Duration::from_millis(1)),
                    (true, None) => Duration::from_millis(1),
                    (false, _) => Duration::from_secs(1),
                };
                drop(state.wake.wait_timeout(check, wait));
                continue;
            }
        }
        let Some(read_at) = host_now() else {
            std::thread::sleep(clock_retry);
            clock_retry = (clock_retry * 2).min(Duration::from_secs(1));
            continue;
        };
        clock_retry = Duration::from_millis(10);
        // A frame still waiting asks again when it wakes, so a frame time the
        // clock hasn't reached costs reads until its budget ends, plus at most
        // one more.
        state.check_lock().wanted = None;
        let owners = objc2::rc::autoreleasepool(|_| {
            state.sys.on_screen_owners().map(|pids| {
                let mut seen = HashSet::new();
                let owners: Vec<_> = pids
                    .into_iter()
                    .filter(|pid| seen.insert(*pid))
                    .map(|pid| cache.lookup(&*state.sys, pid))
                    .collect();
                let live = owners.iter().filter_map(|(id, _)| *id).collect();
                cache.retain(&live);
                owners
            })
        });
        let snapshot = Arc::new(Snapshot { read_at, owners });
        let mut check = state.check_lock();
        check.latest = Some(Arc::clone(&snapshot));
        check.last_read = Some(Instant::now());
        let holding = check.holding;
        drop(check);
        state.fresh.notify_all();
        if holding {
            state.recheck(&snapshot);
        }
    }
}

/// One step of an engine start. Every stream is built, with its filter fixed,
/// before one coverage time is recorded for all of them. Only then does any
/// capture start, so a frame from one stream is never older than another
/// stream's coverage (design section 2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartStep {
    Register(usize),
    RecordCoverage,
    StartCapture(usize),
}

/// The steps to start `displays` streams, in order.
pub(crate) fn start_steps(displays: usize) -> Vec<StartStep> {
    (0..displays)
        .map(StartStep::Register)
        .chain([StartStep::RecordCoverage])
        .chain((0..displays).map(StartStep::StartCapture))
        .collect()
}

/// The streams one engine start registers. Unless `finish` hands them over,
/// dropping the run retires all of them, including the one whose start failed.
pub(crate) struct StartRun<'s> {
    state: &'s ExclusionState,
    run: u64,
    registered: Vec<StreamId>,
}

impl<'s> StartRun<'s> {
    /// The streams of capture run `run`.
    pub(crate) fn new(state: &'s ExclusionState, run: u64) -> Self {
        Self {
            state,
            run,
            registered: Vec::new(),
        }
    }

    /// A new stream id, never used before by this `ExclusionState`.
    pub(crate) fn register(&mut self) -> StreamId {
        let id = self.state.next_stream.fetch_add(1, Ordering::Relaxed);
        self.registered.push(id);
        id
    }

    /// Record every stream's first filter, the set it was built from, as
    /// covered from one clock read. Call it after every stream is built and
    /// before any capture starts. Returns false, recording nothing, when the
    /// clock read fails.
    pub(crate) fn record(&self, streams: &[(StreamId, u32)], set: &BTreeSet<ProcessId>) -> bool {
        self.record_at(streams, set, host_now())
    }

    fn record_at(
        &self,
        streams: &[(StreamId, u32)],
        set: &BTreeSet<ProcessId>,
        at: Option<HostNs>,
    ) -> bool {
        let Some(at) = at else {
            return false;
        };
        let mut inner = self.state.lock();
        for (s, display_id) in streams {
            inner
                .book
                .add_stream(*s, *display_id, self.run, set.clone(), at);
        }
        // A hold that began before these streams started covers them too.
        self.state.start_held_displays(&mut inner, FrameTime::now());
        true
    }

    pub(crate) fn abort(self) {}

    /// Hands the registered streams to the engine, which retires them.
    pub(crate) fn finish(mut self) {
        self.registered.clear();
    }
}

impl Drop for StartRun<'_> {
    fn drop(&mut self) {
        self.state.retire_all(&self.registered);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    fn dot_app(dir: &str) -> Option<bool> {
        Some(dir.to_ascii_lowercase().ends_with(".app"))
    }

    #[test]
    fn bundle_dirs_of_a_main_binary() {
        assert_eq!(
            bundle_dirs("/Applications/Foo.app/Contents/MacOS/Foo", dot_app),
            vec![Some("/Applications/Foo.app")]
        );
    }

    #[test]
    fn a_helper_lists_its_outer_app_first() {
        assert_eq!(
            bundle_dirs(
                "/Applications/Foo.app/Contents/Frameworks/Foo Helper.app/Contents/MacOS/Foo Helper",
                dot_app
            )[0],
            Some("/Applications/Foo.app")
        );
    }

    #[test]
    fn bundle_dirs_skip_a_folder_that_is_not_a_bundle() {
        let not_plain = |dir: &str| dot_app(dir).map(|b| b && dir != "/Users/me/web.app");
        assert_eq!(
            bundle_dirs(
                "/Users/me/web.app/build/Foo.app/Contents/MacOS/Foo",
                not_plain
            ),
            vec![Some("/Users/me/web.app/build/Foo.app")]
        );
    }

    #[test]
    fn bundle_dirs_of_a_tool_is_empty() {
        assert!(bundle_dirs("/usr/bin/say", dot_app).is_empty());
    }

    #[test]
    fn bundle_dirs_never_judge_the_executable_itself() {
        assert!(
            bundle_dirs("/opt/tools/x.app", |_| Some(true))
                .iter()
                .all(|d| *d != Some("/opt/tools/x.app"))
        );
    }

    /// Answers from queues, so a test can change an answer between calls.
    #[derive(Default)]
    pub(crate) struct FakeSys {
        /// Bundles besides any directory named `.app`.
        bundle_dirs: Mutex<HashSet<String>>,
        /// Directories named `.app` that aren't bundles.
        plain_dirs: Mutex<HashSet<String>>,
        /// Directories whose bundle check fails.
        unknown_dirs: Mutex<HashSet<String>>,
        pub(crate) starts: Mutex<HashMap<i32, VecDeque<u64>>>,
        paths: Mutex<HashMap<i32, String>>,
        bundles: Mutex<HashMap<String, VecDeque<Option<String>>>>,
        path_reads: AtomicUsize,
        /// Bundle checks, one per folder a full lookup walks.
        bundle_checks: AtomicUsize,
        owners: Mutex<Vec<i32>>,
        read_delay_ms: AtomicU64,
        owners_fail: std::sync::atomic::AtomicBool,
        bundle_delay_ms: AtomicU64,
        reads: AtomicUsize,
        read_called_at: Mutex<Vec<HostNs>>,
        /// Holds the next read: it sends on the first channel once it starts,
        /// then waits on the second.
        read_gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    }

    impl SystemWindows for FakeSys {
        fn is_bundle(&self, dir: &str) -> Option<bool> {
            self.bundle_checks.fetch_add(1, Ordering::SeqCst);
            if self.unknown_dirs.lock().unwrap().contains(dir) {
                return None;
            }
            Some(
                self.bundle_dirs.lock().unwrap().contains(dir)
                    || (dot_app(dir) == Some(true)
                        && !self.plain_dirs.lock().unwrap().contains(dir)),
            )
        }

        fn on_screen_owners(&self) -> Option<Vec<i32>> {
            self.read_called_at
                .lock()
                .unwrap()
                .push(host_now().unwrap());
            self.reads.fetch_add(1, Ordering::SeqCst);
            let gate = self.read_gate.lock().unwrap().take();
            if let Some((started, release)) = gate {
                started.send(()).unwrap();
                release.recv().unwrap();
            }
            std::thread::sleep(Duration::from_millis(
                self.read_delay_ms.load(Ordering::SeqCst),
            ));
            if self.owners_fail.load(Ordering::SeqCst) {
                return None;
            }
            Some(self.owners.lock().unwrap().clone())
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
            std::thread::sleep(Duration::from_millis(
                self.bundle_delay_ms.load(Ordering::SeqCst),
            ));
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
        assert_eq!(bundle, BundleOf::App(vec!["com.foo".into()]));
        assert_eq!(sys.path_reads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn bundle_cache_retries_a_failed_lookup() {
        let sys = fake(7, &[100], &[None, Some("com.foo")]);
        let mut cache = BundleCache::default();
        assert_eq!(cache.lookup(&sys, 7).1, BundleOf::LookupFailed);
        assert_eq!(
            cache.lookup(&sys, 7).1,
            BundleOf::App(vec!["com.foo".into()])
        );
        let walked = sys.bundle_checks.load(Ordering::SeqCst);
        assert_eq!(
            cache.lookup(&sys, 7).1,
            BundleOf::App(vec!["com.foo".into()])
        );
        assert_eq!(sys.bundle_checks.load(Ordering::SeqCst), walked, "cached");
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
                BundleOf::App(vec!["com.foo".into()])
            )
        );
    }

    #[test]
    fn bundle_cache_keeps_a_no_app_answer() {
        let sys = fake(7, &[100], &[]);
        sys.paths.lock().unwrap().insert(7, "/usr/bin/say".into());
        let mut cache = BundleCache::default();
        assert_eq!(cache.lookup(&sys, 7).1, BundleOf::NoApp);
        let walked = sys.bundle_checks.load(Ordering::SeqCst);
        assert_eq!(cache.lookup(&sys, 7).1, BundleOf::NoApp);
        assert_eq!(sys.bundle_checks.load(Ordering::SeqCst), walked, "cached");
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
        let walked = sys.bundle_checks.load(Ordering::SeqCst);
        cache.retain(&HashSet::new());
        cache.lookup(&sys, 7);
        let walked_again = sys.bundle_checks.load(Ordering::SeqCst);
        assert!(walked_again > walked, "dropped");
        cache.retain(&HashSet::from([id.unwrap()]));
        cache.lookup(&sys, 7);
        assert_eq!(
            sys.bundle_checks.load(Ordering::SeqCst),
            walked_again,
            "kept"
        );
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
        book.add_stream(S, 7, 0, set(ids), 1_000);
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
        book.add_stream(1, 10, 0, set(&[]), 0);
        book.add_stream(2, 20, 0, set(&[]), 0);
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

    /// A fake system with three apps: Foo (pid 10), Foo's helper (pid 11) and
    /// Bar (pid 12), plus ChronicleUI (pid 20).
    pub(crate) fn apps_sys() -> FakeSys {
        let sys = FakeSys::default();
        for (pid, path) in [
            (10, "/Applications/Foo.app/Contents/MacOS/Foo"),
            (
                11,
                "/Applications/Foo.app/Contents/Frameworks/H.app/Contents/MacOS/H",
            ),
            (12, "/Applications/Bar.app/Contents/MacOS/Bar"),
            (20, "/Applications/Chronicle.app/Contents/MacOS/ChronicleUI"),
        ] {
            sys.starts.lock().unwrap().insert(pid, [5].into());
            sys.paths.lock().unwrap().insert(pid, path.into());
        }
        for (app, id) in [
            ("/Applications/Foo.app", "com.foo"),
            ("/Applications/Bar.app", "com.bar"),
            ("/Applications/Chronicle.app", "dev.heuss.chronicle.ui"),
        ] {
            sys.bundles
                .lock()
                .unwrap()
                .insert(app.into(), [Some(id.to_string())].into());
        }
        sys
    }

    fn state_with(list: &[&str]) -> ExclusionState {
        let state = ExclusionState::new(Arc::new(apps_sys()));
        state.set_excluded(list.iter().map(|s| s.to_string()));
        state
    }

    pub(crate) fn ident(n: i32) -> ProcessId {
        ProcessId {
            pid: n,
            started_us: 5,
        }
    }

    #[test]
    fn target_set_holds_listed_apps_and_their_helpers() {
        let state = state_with(&["com.foo"]);
        let t = state.target_for(&[], &[(10, ""), (11, ""), (12, "")], Instant::now());
        assert_eq!(t.listed, vec![0, 1]);
        assert_eq!(t.set, BTreeSet::from([ident(10), ident(11)]));
    }

    #[test]
    fn target_set_holds_chronicle_ui_processes() {
        let state = state_with(&[]);
        let t = state.target_for(&[20], &[(10, ""), (12, ""), (20, "")], Instant::now());
        assert!(t.listed.is_empty());
        assert_eq!(t.set, BTreeSet::from([ident(20)]));
    }

    #[test]
    fn target_set_never_holds_unlisted_apps() {
        let state = state_with(&["com.bar"]);
        let t = state.target_for(&[], &[(10, ""), (11, "")], Instant::now());
        assert!(t.listed.is_empty());
        assert!(t.set.is_empty());
    }

    #[test]
    fn start_steps_record_coverage_before_start_capture() {
        assert_eq!(
            start_steps(2),
            vec![
                StartStep::Register(0),
                StartStep::Register(1),
                StartStep::RecordCoverage,
                StartStep::StartCapture(0),
                StartStep::StartCapture(1),
            ]
        );
    }

    #[test]
    fn every_stream_is_covered_from_one_time() {
        let state = state_with(&["com.foo"]);
        let set = BTreeSet::from([ident(10)]);
        let mut run = StartRun::new(&state, 0);
        let a = run.register();
        let b = run.register();
        assert!(run.record_at(&[(a, 1), (b, 2)], &set, Some(1_000)));
        // A frame from stream A, stamped after the record and before B's
        // start is confirmed, is covered on both streams.
        let frame_on_a = 1_001;
        for s in [a, b] {
            assert!(
                state
                    .covered_from(s, ident(10))
                    .is_some_and(|t| t <= frame_on_a)
            );
        }
        run.finish();
    }

    #[test]
    fn coverage_at_start_is_exactly_the_built_set() {
        let sys = apps_sys();
        sys.starts.lock().unwrap().insert(13, [5].into());
        sys.paths
            .lock()
            .unwrap()
            .insert(13, "/Applications/Foo.app/Contents/MacOS/Foo2".into());
        let state = ExclusionState::new(Arc::new(sys));
        state.set_excluded(["com.foo".to_string()]);
        let targets = state.target_for(&[20], &[(10, ""), (12, "")], Instant::now());
        let mut run = StartRun::new(&state, 0);
        let s = run.register();
        assert!(run.record(&[(s, 1)], &targets.set));
        for p in [ident(10), ident(20)] {
            assert!(state.covered_from(s, p).is_some());
        }
        // Foo launched another process after the build: it isn't covered.
        assert_eq!(state.covered_from(s, ident(13)), None);
        assert_eq!(state.covered_from(s, ident(12)), None);
        run.finish();
    }

    #[test]
    fn a_failed_start_retires_every_registered_stream() {
        let state = state_with(&["com.foo"]);
        let set = BTreeSet::from([ident(10)]);
        let mut run = StartRun::new(&state, 0);
        let first = run.register();
        let second = run.register();
        assert!(run.record(&[(first, 1), (second, 2)], &set));
        assert!(state.covered_from(second, ident(10)).is_some());
        run.abort();
        assert_eq!(state.covered_from(first, ident(10)), None);
        assert_eq!(state.covered_from(second, ident(10)), None);
        assert!(state.settled());
    }

    #[test]
    fn a_retry_after_a_failed_start_gates_only_live_streams() {
        let state = state_with(&["com.foo"]);
        let set = BTreeSet::from([ident(10)]);
        let mut failed = StartRun::new(&state, 0);
        let dead = failed.register();
        assert!(failed.record(&[(dead, 1)], &set));
        failed.abort();
        let mut retry = StartRun::new(&state, 0);
        let live = retry.register();
        assert!(retry.record(&[(live, 1)], &set));
        retry.finish();
        let ids = vec![live];
        assert_ne!(dead, live);
        assert_eq!(state.stream_ids(), vec![live]);
        state.retire_all(&ids);
        assert!(state.stream_ids().is_empty());
    }

    #[test]
    fn an_invalid_clock_read_gives_no_time() {
        assert_eq!(host_ns(false, 5, 1), None);
        assert_eq!(host_ns(true, 5, 0), None);
        assert_eq!(host_ns(true, -1, 1), None);
        assert_eq!(host_ns(true, 3, 1), Some(3_000_000_000));
        assert!(host_now().is_some_and(|t| t > 0));
    }

    #[test]
    fn a_start_with_no_clock_records_no_coverage() {
        let state = state_with(&["com.foo"]);
        let run = &mut StartRun::new(&state, 0);
        let s = run.register();
        assert!(!run.record_at(&[(s, 1)], &BTreeSet::from([ident(10)]), None));
        assert_eq!(state.covered_from(s, ident(10)), None);
        assert!(state.stream_ids().is_empty());
    }

    #[test]
    fn dropping_an_unfinished_start_retires_its_streams() {
        let state = state_with(&["com.foo"]);
        {
            let mut run = StartRun::new(&state, 0);
            let s = run.register();
            assert!(run.record(&[(s, 1)], &BTreeSet::from([ident(10)])));
        }
        assert!(state.stream_ids().is_empty());
    }

    #[test]
    fn target_set_never_holds_chronicle_ui_through_the_list() {
        let state = state_with(&["dev.heuss.chronicle.ui"]);
        let t = state.target_for(&[], &[(20, "")], Instant::now());
        assert!(t.listed.is_empty());
        assert!(t.set.is_empty());
    }

    /// `apps_sys` plus pid 30, whose path can't be read. Pid 31 has no
    /// identity.
    fn failing_state(list: &[&str]) -> ExclusionState {
        let sys = apps_sys();
        sys.starts.lock().unwrap().insert(30, [5].into());
        let state = ExclusionState::new(Arc::new(sys));
        state.set_excluded(list.iter().map(|s| s.to_string()));
        state
    }

    #[test]
    fn a_lookup_failed_app_with_a_listed_sck_id_is_in_both_outputs() {
        let state = failing_state(&["com.qt"]);
        let t = state.target_for(&[], &[(12, "com.bar"), (30, "com.qt")], Instant::now());
        assert_eq!(t.listed, vec![1]);
        assert_eq!(t.set, BTreeSet::from([ident(30)]));
    }

    #[test]
    fn an_incomplete_app_with_a_listed_sck_id_is_listed() {
        // Pid 11 runs from H.app inside Foo.app. H.app's id can't be read, so
        // its lookup is incomplete and names only com.foo.
        let state = failing_state(&["com.h"]);
        let t = state.target_for(&[], &[(11, "com.h")], Instant::now());
        assert_eq!(t.listed, vec![0]);
        assert_eq!(t.set, BTreeSet::from([ident(11)]));
    }

    #[test]
    fn an_unreadable_identity_with_a_listed_sck_id_goes_in_listed_only() {
        let state = failing_state(&["com.qt"]);
        let t = state.target_for(&[], &[(31, "com.qt")], Instant::now());
        assert_eq!(t.listed, vec![0]);
        assert!(t.set.is_empty());
    }

    #[test]
    fn an_empty_or_unlisted_sck_id_leaves_a_failed_app_out() {
        let state = failing_state(&["com.qt"]);
        for sck_id in ["", "com.other"] {
            let t = state.target_for(&[], &[(30, sck_id), (31, sck_id)], Instant::now());
            assert!(t.listed.is_empty() && t.set.is_empty(), "{sck_id:?}");
        }
    }

    #[test]
    fn the_ui_id_never_lists_through_the_sck_source() {
        let ui = crate::engine::UI_BUNDLE_ID;
        let state = failing_state(&[ui]);
        let t = state.target_for(&[], &[(30, ui), (12, ui)], Instant::now());
        assert!(t.listed.is_empty() && t.set.is_empty());
    }

    #[test]
    fn a_listed_sck_id_lists_an_app_whose_path_names_no_listed_id() {
        let sys = apps_sys();
        sys.starts.lock().unwrap().insert(40, [5].into());
        sys.paths.lock().unwrap().insert(40, "/usr/bin/say".into());
        let state = ExclusionState::new(Arc::new(sys));
        state.set_excluded(["com.foo".to_string()]);
        // Pid 12's path names only com.bar. Pid 40 runs from no bundle.
        let t = state.target_for(&[], &[(12, "com.foo"), (40, "com.foo")], Instant::now());
        assert_eq!(t.listed, vec![0, 1]);
        assert_eq!(t.set, BTreeSet::from([ident(12), ident(40)]));
    }

    #[test]
    fn chronicle_ui_inside_a_listed_bundle_is_not_listed() {
        let sys = apps_sys();
        sys.starts.lock().unwrap().insert(41, [5].into());
        sys.paths.lock().unwrap().insert(
            41,
            "/Applications/Outer.app/Contents/Apps/Chronicle.app/Contents/MacOS/ChronicleUI".into(),
        );
        for (app, id) in [
            ("/Applications/Outer.app", "com.outer"),
            (
                "/Applications/Outer.app/Contents/Apps/Chronicle.app",
                crate::engine::UI_BUNDLE_ID,
            ),
        ] {
            sys.bundles
                .lock()
                .unwrap()
                .insert(app.into(), [Some(id.to_string())].into());
        }
        let state = ExclusionState::new(Arc::new(sys));
        state.set_excluded(["com.outer".to_string()]);
        let t = state.target_for(&[], &[(41, crate::engine::UI_BUNDLE_ID)], Instant::now());
        assert!(t.listed.is_empty() && t.set.is_empty());
    }

    #[test]
    fn a_listed_path_with_a_ui_sck_id_is_still_listed() {
        let state = failing_state(&["com.foo"]);
        let t = state.target_for(&[], &[(10, crate::engine::UI_BUNDLE_ID)], Instant::now());
        assert_eq!(t.listed, vec![0]);
        assert_eq!(t.set, BTreeSet::from([ident(10)]));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_hide_from_lookup_hides_the_sck_source_too() {
        let state = failing_state(&["com.qt"]);
        state.debug_hide_from_lookup();
        let t = state.target_for(&[], &[(30, "com.qt")], Instant::now());
        assert!(t.listed.is_empty() && t.set.is_empty());
    }

    fn checking(delay_ms: u64) -> (Arc<ExclusionState>, Arc<FakeSys>) {
        let sys = Arc::new(apps_sys());
        sys.read_delay_ms.store(delay_ms, Ordering::SeqCst);
        *sys.owners.lock().unwrap() = vec![10, 11, 10, 12];
        let state = Arc::new(ExclusionState::new(sys.clone()));
        state.set_excluded(["com.foo".to_string()]);
        (state, sys)
    }

    #[test]
    fn a_frame_gets_a_snapshot_read_after_its_time() {
        let (state, sys) = checking(0);
        let t = host_now().unwrap();
        let snap = state.snapshot_after(t).expect("a snapshot in time");
        assert!(snap.read_at > t);
        let owners = snap.owners.as_ref().unwrap();
        assert_eq!(owners.len(), 3, "owner pids are deduped");
        assert!(owners.contains(&(Some(ident(10)), BundleOf::App(vec!["com.foo".into()]))));
        assert!(owners.contains(&(Some(ident(12)), BundleOf::App(vec!["com.bar".into()]))));
        assert_eq!(sys.reads.load(Ordering::SeqCst), 1);
        let later = host_now().unwrap();
        assert!(state.snapshot_after(later).unwrap().read_at > later);
        assert_eq!(sys.reads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn two_frames_at_once_share_one_read() {
        let (state, sys) = checking(10);
        let t = host_now().unwrap();
        let other = Arc::clone(&state);
        let h = std::thread::spawn(move || other.snapshot_after(t));
        let mine = state.snapshot_after(t).unwrap();
        let theirs = h.join().unwrap().unwrap();
        assert!(Arc::ptr_eq(&mine, &theirs));
        assert_eq!(sys.reads.load(Ordering::SeqCst), 1);
    }

    /// Room for a loaded test runner, still far short of the slow reads.
    const SLACK: Duration = Duration::from_secs(1);

    #[test]
    fn a_slow_read_past_the_budget_gives_no_snapshot() {
        let (state, _sys) = checking(2_000);
        let began = Instant::now();
        assert!(state.snapshot_after(host_now().unwrap()).is_none());
        let waited = began.elapsed();
        assert!(waited >= CHECK_BUDGET, "{waited:?}");
        assert!(waited < CHECK_BUDGET + SLACK, "{waited:?}");
    }

    #[test]
    fn a_hung_read_does_not_block_later_frames_past_their_budget() {
        let (state, _sys) = checking(5_000);
        for _ in 0..3 {
            let began = Instant::now();
            assert!(state.snapshot_after(host_now().unwrap()).is_none());
            assert!(began.elapsed() < CHECK_BUDGET + SLACK);
        }
    }

    #[test]
    fn read_at_is_taken_before_the_read() {
        let (state, sys) = checking(5);
        let snap = state.snapshot_after(host_now().unwrap()).unwrap();
        let called = sys.read_called_at.lock().unwrap()[0];
        assert!(snap.read_at <= called);
    }

    #[test]
    fn an_empty_list_skips_the_checker() {
        let (state, sys) = checking(0);
        state.set_excluded(Vec::new());
        assert!(state.snapshot_after(host_now().unwrap()).is_none());
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(sys.reads.load(Ordering::SeqCst), 0);
        assert!(!state.checker_started());
    }

    #[test]
    fn a_hold_rechecks_without_frames() {
        let (state, sys) = checking(0);
        let state = Arc::new(ExclusionState {
            recheck: Duration::from_millis(30),
            ..Arc::into_inner(state).unwrap()
        });
        state.snapshot_after(host_now().unwrap()).unwrap();
        state.set_holding(true);
        std::thread::sleep(Duration::from_millis(600));
        let while_holding = sys.reads.load(Ordering::SeqCst);
        assert!(while_holding >= 3, "{while_holding}");
        state.set_holding(false);
        std::thread::sleep(Duration::from_millis(100));
        let settled = sys.reads.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(sys.reads.load(Ordering::SeqCst), settled);
    }

    #[test]
    fn a_failed_read_gives_a_snapshot_with_no_owners() {
        let (state, sys) = checking(0);
        sys.owners_fail.store(true, Ordering::SeqCst);
        let snap = state.snapshot_after(host_now().unwrap()).unwrap();
        assert!(snap.owners.is_none());
        sys.owners_fail.store(false, Ordering::SeqCst);
        *sys.owners.lock().unwrap() = Vec::new();
        let snap = state.snapshot_after(host_now().unwrap()).unwrap();
        assert_eq!(snap.owners, Some(Vec::new()));
    }

    #[test]
    fn a_frame_time_ahead_of_the_clock_stops_reads_after_its_budget() {
        let (state, sys) = checking(1);
        let ahead = host_now().unwrap() + 60_000_000_000;
        assert!(state.snapshot_after(ahead).is_none());
        std::thread::sleep(Duration::from_millis(30));
        let after = sys.reads.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(sys.reads.load(Ordering::SeqCst), after);
    }

    #[test]
    fn a_hold_before_any_frame_starts_the_checker() {
        let (state, sys) = checking(0);
        state.set_holding(true);
        let deadline = Instant::now() + Duration::from_secs(1);
        while sys.reads.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(sys.reads.load(Ordering::SeqCst) > 0);
    }

    #[test]
    fn the_checker_ends_once_the_state_is_dropped() {
        let (state, sys) = checking(0);
        state.snapshot_after(host_now().unwrap()).unwrap();
        drop(state);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Arc::strong_count(&sys) > 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(Arc::strong_count(&sys), 1);
    }

    #[test]
    fn a_timed_out_frame_asks_for_no_more_reads() {
        let (state, sys) = checking(150);
        let ahead = host_now().unwrap() + 60_000_000_000;
        assert!(state.snapshot_after(ahead).is_none());
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(sys.reads.load(Ordering::SeqCst), 1);
    }

    fn foo() -> (Option<ProcessId>, BundleOf) {
        (Some(ident(10)), BundleOf::App(vec!["com.foo".into()]))
    }

    fn bar() -> (Option<ProcessId>, BundleOf) {
        (Some(ident(12)), BundleOf::App(vec!["com.bar".into()]))
    }

    fn snap(read_at: HostNs, owners: Vec<(Option<ProcessId>, BundleOf)>) -> Snapshot {
        Snapshot {
            read_at,
            owners: Some(owners),
        }
    }

    fn listed() -> BTreeSet<String> {
        BTreeSet::from(["com.foo".to_string()])
    }

    fn launching() -> Verdict {
        Verdict::Drop {
            kind: HoldKind::Launching,
            bundle_id: Some("com.foo".into()),
        }
    }

    fn check_slow() -> Verdict {
        Verdict::Drop {
            kind: HoldKind::CheckSlow,
            bundle_id: None,
        }
    }

    /// One stream that covers Foo from `SETTLE` after a completion at 1 s.
    fn book_covering_foo_after_completion() -> CoverageBook {
        let mut book = CoverageBook::default();
        book.add_stream(1, 1, 0, BTreeSet::new(), 0);
        book.set_target(1, BTreeSet::from([ident(10)]));
        let (generation, _) = book.submit(1, Instant::now()).unwrap();
        book.complete(1, generation, 1_000_000_000);
        book
    }

    const MS: HostNs = 1_000_000;

    #[test]
    fn a_frame_with_no_excluded_window_is_safe() {
        let mut book = CoverageBook::default();
        book.add_stream(1, 1, 0, BTreeSet::new(), 0);
        let s = snap(10 * MS, vec![bar(), (Some(ident(13)), BundleOf::NoApp)]);
        assert_eq!(verdict(5 * MS, Some(&s), &listed(), &book), Verdict::Safe);
    }

    #[test]
    fn a_frame_99_ms_after_completion_is_dropped() {
        let book = book_covering_foo_after_completion();
        let frame = 1_000 * MS + 99 * MS;
        let s = snap(frame + 1, vec![foo()]);
        assert_eq!(verdict(frame, Some(&s), &listed(), &book), launching());
    }

    #[test]
    fn a_frame_100_ms_after_completion_passes() {
        let book = book_covering_foo_after_completion();
        let frame = 1_000 * MS + SETTLE;
        let s = snap(frame + 1, vec![foo()]);
        assert_eq!(verdict(frame, Some(&s), &listed(), &book), Verdict::Safe);
    }

    #[test]
    fn a_frame_stamped_before_completion_is_dropped() {
        let book = book_covering_foo_after_completion();
        let frame = 900 * MS;
        let s = snap(frame + 1, vec![foo()]);
        assert_eq!(verdict(frame, Some(&s), &listed(), &book), launching());
    }

    #[test]
    fn a_superseded_completion_never_passes_a_frame() {
        let mut book = CoverageBook::default();
        book.add_stream(1, 1, 0, BTreeSet::new(), 0);
        book.set_target(1, BTreeSet::from([ident(10)]));
        let (old, _) = book.submit(1, Instant::now()).unwrap();
        book.fail(1, old);
        book.submit(1, Instant::now()).unwrap();
        book.complete(1, old, 1_000 * MS);
        let frame = 2_000 * MS;
        let s = snap(frame + 1, vec![foo()]);
        assert_eq!(verdict(frame, Some(&s), &listed(), &book), launching());
    }

    #[test]
    fn an_uncovered_excluded_window_drops_the_frame() {
        let mut book = CoverageBook::default();
        book.add_stream(1, 1, 0, BTreeSet::new(), 0);
        let s = snap(10 * MS, vec![bar(), foo()]);
        assert_eq!(verdict(5 * MS, Some(&s), &listed(), &book), launching());
    }

    #[test]
    fn a_window_covered_after_the_frame_drops_it() {
        let mut book = CoverageBook::default();
        book.add_stream(1, 1, 0, BTreeSet::from([ident(10)]), 50 * MS);
        let s = snap(60 * MS, vec![foo()]);
        assert_eq!(verdict(40 * MS, Some(&s), &listed(), &book), launching());
        assert_eq!(verdict(50 * MS, Some(&s), &listed(), &book), Verdict::Safe);
    }

    #[test]
    fn a_window_covered_on_one_stream_only_drops_every_display() {
        let mut book = CoverageBook::default();
        book.add_stream(1, 1, 0, BTreeSet::from([ident(10)]), 0);
        book.add_stream(2, 2, 0, BTreeSet::new(), 0);
        let s = snap(10 * MS, vec![foo()]);
        assert_eq!(verdict(5 * MS, Some(&s), &listed(), &book), launching());
    }

    #[test]
    fn a_lookup_failed_owner_drops_the_frame() {
        let mut book = CoverageBook::default();
        book.add_stream(1, 1, 0, BTreeSet::new(), 0);
        let failed = Verdict::Drop {
            kind: HoldKind::LookupFailed,
            bundle_id: None,
        };
        for owner in [
            (Some(ident(30)), BundleOf::LookupFailed),
            (None, BundleOf::LookupFailed),
        ] {
            let s = snap(10 * MS, vec![owner]);
            assert_eq!(verdict(5 * MS, Some(&s), &listed(), &book), failed);
        }
    }

    #[test]
    fn an_excluded_window_with_no_streams_drops_the_frame() {
        let book = CoverageBook::default();
        let s = snap(10 * MS, vec![foo()]);
        assert_eq!(verdict(5 * MS, Some(&s), &listed(), &book), launching());
    }

    #[test]
    fn no_snapshot_drops_the_frame_as_check_slow() {
        let book = CoverageBook::default();
        assert_eq!(verdict(5 * MS, None, &listed(), &book), check_slow());
    }

    #[test]
    fn a_snapshot_read_before_the_frame_drops_it_as_check_slow() {
        let mut book = CoverageBook::default();
        book.add_stream(1, 1, 0, BTreeSet::new(), 0);
        let s = snap(5 * MS, vec![bar()]);
        assert_eq!(verdict(5 * MS, Some(&s), &listed(), &book), check_slow());
    }

    #[test]
    fn a_failed_window_read_drops_the_frame() {
        let book = CoverageBook::default();
        let s = Snapshot {
            read_at: 10 * MS,
            owners: None,
        };
        assert_eq!(verdict(5 * MS, Some(&s), &listed(), &book), check_slow());
    }

    /// A checking state whose one stream covers nothing, from a time before
    /// any frame the test stamps.
    fn gated(delay_ms: u64) -> (Arc<ExclusionState>, Arc<FakeSys>, StreamId) {
        let (state, sys) = checking(delay_ms);
        let mut run = StartRun::new(&state, 0);
        let s = run.register();
        assert!(run.record(&[(s, 1)], &BTreeSet::new()));
        run.finish();
        (state, sys, s)
    }

    #[test]
    fn a_hung_bundle_read_does_not_block_check_frame() {
        let (state, sys, s) = gated(0);
        sys.bundle_delay_ms.store(5_000, Ordering::SeqCst);
        let began = Instant::now();
        assert_eq!(state.check_frame(s, 1, host_now()), check_slow());
        assert!(began.elapsed() < CHECK_BUDGET + SLACK);
    }

    #[test]
    fn a_dropped_frame_requests_one_coalesced_refresh() {
        let (state, _sys, s) = gated(0);
        assert_eq!(state.check_frame(s, 1, host_now()), launching());
        assert_eq!(state.check_frame(s, 1, host_now()), launching());
        assert_eq!(state.refresh_notifies(), 1);
        assert!(state.take_refresh_request());
        assert!(!state.take_refresh_request());
        assert_eq!(state.hold().map(|h| h.kind), Some(HoldKind::Launching));
    }

    #[test]
    fn a_drop_after_the_request_was_taken_notifies_again() {
        let (state, _sys, s) = gated(0);
        state.check_frame(s, 1, host_now());
        assert!(state.take_refresh_request());
        state.check_frame(s, 1, host_now());
        assert_eq!(state.refresh_notifies(), 2);
    }

    #[test]
    fn the_next_accepted_frame_clears_the_hold() {
        let (state, sys, s) = gated(0);
        state.check_frame(s, 1, host_now());
        assert!(state.hold().is_some());
        *sys.owners.lock().unwrap() = vec![12];
        assert_eq!(state.check_frame(s, 1, host_now()), Verdict::Safe);
        assert!(state.hold().is_none());
    }

    #[test]
    fn check_frame_passes_every_frame_with_an_empty_list() {
        let (state, sys, _) = gated(0);
        state.set_excluded(Vec::new());
        assert_eq!(state.check_frame(99, 1, None), Verdict::Safe);
        assert_eq!(state.check_frame(99, 1, host_now()), Verdict::Safe);
        assert_eq!(sys.reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_frame_without_a_host_time_drops_as_check_slow() {
        let (state, _sys, s) = gated(0);
        assert_eq!(state.check_frame(s, 1, None), check_slow());
    }

    #[test]
    fn a_queued_frame_of_a_retired_stream_is_dropped() {
        let (state, sys, s) = gated(0);
        *sys.owners.lock().unwrap() = vec![12];
        assert_eq!(state.check_frame(s, 1, host_now()), Verdict::Safe);
        state.retire_all(&[s]);
        assert_eq!(state.check_frame(s, 1, host_now()), Verdict::Retired);
        assert!(state.hold().is_none());
        assert!(!state.take_refresh_request());
    }

    #[test]
    fn a_queued_frame_is_dropped_when_no_stream_is_left() {
        let (state, sys) = checking(0);
        *sys.owners.lock().unwrap() = vec![12];
        assert_eq!(state.check_frame(7, 1, host_now()), Verdict::Retired);
        assert_eq!(state.refresh_notifies(), 0);
    }

    #[test]
    fn a_retired_stream_frame_without_a_host_time_sets_no_hold() {
        let (state, _sys, s) = gated(0);
        state.retire_all(&[s]);
        assert_eq!(state.check_frame(s, 1, None), Verdict::Retired);
        assert!(state.hold().is_none());
        assert_eq!(state.refresh_notifies(), 0);
    }

    #[test]
    fn a_completion_without_a_clock_read_fails_the_update() {
        let (state, _sys) = checking(0);
        let mut run = StartRun::new(&state, 0);
        let s = run.register();
        assert!(run.record(&[(s, 1)], &BTreeSet::from([ident(10)])));
        run.finish();
        let plan = state.plan_refresh(&BTreeSet::from([ident(10), ident(12)]), Instant::now());
        let (stream, generation, _) = plan[0].clone();
        state.finish_update(stream, generation, None, None);
        assert_eq!(state.covered_from(s, ident(10)), None);
        assert!(!state.settled());
        assert_eq!(state.pending_since(), None);
    }

    #[test]
    fn plan_refresh_submits_each_stream_whose_filter_differs() {
        let mut book = CoverageBook::default();
        book.add_stream(1, 1, 0, BTreeSet::from([ident(10)]), 0);
        book.add_stream(2, 2, 0, BTreeSet::new(), 0);
        let plan = plan_refresh(&mut book, &BTreeSet::from([ident(10)]), Instant::now());
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].0, 2);
        assert!(book.invariant_holds());
    }

    #[test]
    fn a_drop_by_a_new_process_is_reported_once() {
        let (state, sys, s) = gated(0);
        state.check_frame(s, 1, host_now());
        assert!(state.take_new_blocker());
        state.check_frame(s, 1, host_now());
        assert!(!state.take_new_blocker());
        *sys.owners.lock().unwrap() = vec![11];
        state.check_frame(s, 1, host_now());
        assert!(state.take_new_blocker());
    }

    #[test]
    fn a_restart_after_a_stuck_update_recovers_coverage() {
        let (state, _sys) = checking(0);
        let mut run = StartRun::new(&state, 0);
        let old = run.register();
        assert!(run.record(&[(old, 1)], &BTreeSet::new()));
        run.finish();
        let target = BTreeSet::from([ident(10)]);
        let long_ago = Instant::now() - Duration::from_secs(31);
        assert_eq!(state.plan_refresh(&target, long_ago).len(), 1);
        assert!(state.pending_since().is_some());
        // The stall path stops the engine, which retires its streams, and the
        // restart records the new filter at start.
        state.retire_all(&[old]);
        let mut run = StartRun::new(&state, 0);
        let new = run.register();
        assert!(run.record(&[(new, 1)], &target));
        run.finish();
        assert_eq!(state.pending_since(), None);
        assert!(state.settled());
        assert!(state.covered_from(new, ident(10)).is_some());
    }

    #[test]
    fn a_new_process_wakes_the_refresh_with_a_request_outstanding() {
        let (state, sys, s) = gated(0);
        state.check_frame(s, 1, host_now());
        state.check_frame(s, 1, host_now());
        assert_eq!(state.refresh_notifies(), 1, "the same process coalesces");
        *sys.owners.lock().unwrap() = vec![11];
        state.check_frame(s, 1, host_now());
        assert_eq!(state.refresh_notifies(), 2, "a new process wakes it again");
        assert!(state.take_new_blocker());
        assert!(state.take_refresh_request());
    }

    fn blamed(state: &Arc<ExclusionState>, owners: &[i32], s: StreamId, sys: &FakeSys) -> bool {
        *sys.owners.lock().unwrap() = owners.to_vec();
        state.check_frame(s, 1, host_now());
        state.take_new_blocker()
    }

    #[test]
    fn blame_alternating_between_known_processes_is_not_new() {
        let (state, sys, s) = gated(0);
        state.set_excluded(["com.foo".to_string(), "com.bar".to_string()]);
        assert!(blamed(&state, &[10], s, &sys), "A");
        assert!(blamed(&state, &[12], s, &sys), "B");
        assert!(!blamed(&state, &[10], s, &sys), "A again");
        assert!(!blamed(&state, &[12], s, &sys), "B again");
        assert!(blamed(&state, &[11], s, &sys), "C");
    }

    #[test]
    fn a_full_blamed_set_counts_no_process_as_new() {
        let (state, sys, s) = gated(0);
        state.lock().blamed = (1_000..1_000 + BLAMED_CAP as i32).map(ident).collect();
        assert!(!blamed(&state, &[10], s, &sys));
        assert_eq!(
            state.check_frame(s, 1, host_now()),
            launching(),
            "the hold still drops"
        );
    }

    #[test]
    fn an_accepted_frame_forgets_the_blamed_processes() {
        let (state, sys, s) = gated(0);
        assert!(blamed(&state, &[10], s, &sys));
        *sys.owners.lock().unwrap() = Vec::new();
        assert_eq!(state.check_frame(s, 1, host_now()), Verdict::Safe);
        assert!(blamed(&state, &[10], s, &sys));
    }

    #[test]
    fn a_failed_update_keeps_its_error_for_the_log() {
        let (state, _sys) = checking(0);
        let mut run = StartRun::new(&state, 0);
        let s = run.register();
        assert!(run.record(&[(s, 1)], &BTreeSet::new()));
        run.finish();
        let (stream, generation, _) =
            state.plan_refresh(&BTreeSet::from([ident(10)]), Instant::now())[0].clone();
        state.finish_update(stream, generation, Some("refused".into()), host_now());
        assert_eq!(state.take_update_error().as_deref(), Some("refused"));
        assert_eq!(state.take_update_error(), None);
    }

    #[test]
    fn a_changed_path_under_the_same_identity_is_read_again() {
        let sys = apps_sys();
        let mut cache = BundleCache::default();
        assert_eq!(
            cache.lookup(&sys, 12).1,
            BundleOf::App(vec!["com.bar".into()])
        );
        sys.paths
            .lock()
            .unwrap()
            .insert(12, "/Applications/Foo.app/Contents/MacOS/Foo".into());
        assert_eq!(
            cache.lookup(&sys, 12).1,
            BundleOf::App(vec!["com.foo".into()])
        );
    }

    #[test]
    fn an_unchanged_path_is_served_from_the_cache() {
        let sys = fake(7, &[100], &[Some("com.foo"), Some("com.other")]);
        let mut cache = BundleCache::default();
        assert_eq!(
            cache.lookup(&sys, 7).1,
            BundleOf::App(vec!["com.foo".into()])
        );
        assert_eq!(
            cache.lookup(&sys, 7).1,
            BundleOf::App(vec!["com.foo".into()])
        );
    }

    #[test]
    fn an_unresolved_chronicle_ui_pid_is_reported() {
        let state = state_with(&[]);
        assert!(state.target_for(&[99], &[], Instant::now()).ui_unresolved);
        assert!(!state.target_for(&[20], &[], Instant::now()).ui_unresolved);
    }

    type Events = tokio::sync::mpsc::UnboundedReceiver<HoldEvent>;

    /// A state listing Foo, with Foo (pid 10) on screen, that reports holds
    /// and rechecks every 20 ms.
    fn held() -> (Arc<ExclusionState>, Arc<FakeSys>, Events) {
        held_with(Duration::from_millis(20))
    }

    /// `held` with rechecks every `recheck`.
    fn held_with(recheck: Duration) -> (Arc<ExclusionState>, Arc<FakeSys>, Events) {
        let sys = Arc::new(apps_sys());
        *sys.owners.lock().unwrap() = vec![10];
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let state = ExclusionState {
            recheck,
            ..ExclusionState::new(sys.clone()).with_hold_events(tx)
        };
        let state = Arc::new(state);
        state.set_excluded(["com.foo".to_string()]);
        (state, sys, rx)
    }

    /// A stream on `display` for capture run `run`, covering nothing.
    fn stream_on(state: &ExclusionState, display: u32, run: u64) -> StreamId {
        let mut r = StartRun::new(state, run);
        let s = r.register();
        assert!(r.record(&[(s, display)], &BTreeSet::new()));
        r.finish();
        s
    }

    /// (display, started, run) for each event so far.
    fn got(rx: &mut Events) -> Vec<(u32, bool, u64)> {
        let mut out = Vec::new();
        while let Ok(e) = rx.try_recv() {
            out.extend([(e.display_id, e.started, e.run)]);
        }
        out
    }

    fn kind(state: &ExclusionState) -> Option<HoldKind> {
        state.hold().map(|h| h.kind)
    }

    fn wait_for(cond: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !cond() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    #[test]
    fn the_first_dropped_frame_starts_a_hold_on_every_running_display() {
        let (state, _sys, mut rx) = held();
        let a = stream_on(&state, 1, 3);
        stream_on(&state, 2, 3);
        assert_eq!(state.check_frame(a, 1, host_now()), launching());
        assert_eq!(got(&mut rx), vec![(1, true, 3), (2, true, 3)]);
        state.check_frame(a, 1, host_now());
        assert!(got(&mut rx).is_empty(), "one start per display");
    }

    #[test]
    fn a_hold_set_before_streams_start_ends_their_spans_when_they_start() {
        let (state, _sys, mut rx) = held();
        state.set_settings_unreadable(true);
        assert!(got(&mut rx).is_empty());
        stream_on(&state, 1, 4);
        assert_eq!(got(&mut rx), vec![(1, true, 4)]);
    }

    #[test]
    fn a_hold_that_survives_a_stream_restart_ends_the_new_spans() {
        let (state, _sys, mut rx) = held();
        let old = stream_on(&state, 1, 3);
        state.check_frame(old, 1, host_now());
        assert_eq!(got(&mut rx), vec![(1, true, 3)]);
        state.retire_all(&[old]);
        stream_on(&state, 1, 4);
        assert_eq!(got(&mut rx), vec![(1, true, 4)]);
    }

    #[test]
    fn the_next_accepted_frame_ends_every_display_hold() {
        let (state, sys, mut rx) = held_with(Duration::from_secs(60));
        let a = stream_on(&state, 1, 3);
        let b = stream_on(&state, 2, 3);
        state.check_frame(a, 1, host_now());
        got(&mut rx);
        sys.owners.lock().unwrap().clear();
        assert_eq!(state.check_frame(a, 1, host_now()), Verdict::Safe);
        assert_eq!(got(&mut rx), vec![(1, false, 3), (2, false, 3)]);
        assert!(state.held_displays().is_empty());
        assert_eq!(state.check_frame(b, 2, host_now()), Verdict::Safe);
        assert!(got(&mut rx).is_empty());
    }

    #[test]
    fn a_short_hold_sends_both_events() {
        let (state, sys, mut rx) = held_with(Duration::from_secs(60));
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        sys.owners.lock().unwrap().clear();
        state.check_frame(a, 1, host_now());
        assert_eq!(got(&mut rx), vec![(1, true, 3), (1, false, 3)]);
    }

    #[test]
    fn a_refresh_that_changes_nothing_turns_launching_into_not_listed() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        assert_eq!(kind(&state), Some(HoldKind::Launching));
        state.after_refresh(true);
        assert_eq!(kind(&state), Some(HoldKind::NotListed));
    }

    #[test]
    fn an_unsettled_stream_turns_the_hold_into_filter_failed() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        state.after_refresh(false);
        assert_eq!(kind(&state), Some(HoldKind::FilterFailed));
    }

    #[test]
    fn the_recheck_compares_current_windows_with_current_coverage() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(kind(&state), Some(HoldKind::Launching), "still uncovered");
        let plan = state.plan_refresh(&BTreeSet::from([ident(10)]), Instant::now());
        let (stream, generation, _) = plan[0].clone();
        state.finish_update(stream, generation, None, host_now());
        assert!(wait_for(|| state.hold().is_none()));
    }

    #[test]
    fn emptying_the_list_clears_a_hold_naming_no_app() {
        let (state, sys, _rx) = held_with(Duration::from_secs(60));
        sys.starts.lock().unwrap().insert(30, [5].into());
        *sys.owners.lock().unwrap() = vec![30];
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        assert_eq!(kind(&state), Some(HoldKind::LookupFailed));
        state.set_excluded(Vec::new());
        assert_eq!(state.hold(), None);
    }

    #[test]
    fn the_recheck_clears_a_hold_once_the_list_is_empty() {
        let (state, sys, _rx) = held_with(Duration::from_secs(60));
        sys.starts.lock().unwrap().insert(30, [5].into());
        *sys.owners.lock().unwrap() = vec![30];
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        state.lock().excluded.clear();
        assert_eq!(kind(&state), Some(HoldKind::LookupFailed));
        state.recheck(&Snapshot {
            read_at: host_now().unwrap(),
            owners: Some(vec![(None, BundleOf::LookupFailed)]),
        });
        assert_eq!(state.hold(), None);
    }

    #[test]
    fn the_recheck_clears_a_hold_on_an_empty_list_when_windows_fail_to_read() {
        let (state, sys, _rx) = held_with(Duration::from_secs(60));
        sys.starts.lock().unwrap().insert(30, [5].into());
        *sys.owners.lock().unwrap() = vec![30];
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        state.lock().excluded.clear();
        assert_eq!(kind(&state), Some(HoldKind::LookupFailed));
        state.recheck(&Snapshot {
            read_at: host_now().unwrap(),
            owners: None,
        });
        assert_eq!(state.hold(), None);
    }

    #[test]
    fn a_failed_window_read_leaves_the_hold_while_the_list_has_apps() {
        let (state, sys, _rx) = held_with(Duration::from_secs(60));
        sys.starts.lock().unwrap().insert(30, [5].into());
        *sys.owners.lock().unwrap() = vec![30];
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        assert_eq!(kind(&state), Some(HoldKind::LookupFailed));
        state.recheck(&Snapshot {
            read_at: host_now().unwrap(),
            owners: None,
        });
        assert_eq!(kind(&state), Some(HoldKind::LookupFailed));
    }

    #[test]
    fn the_recheck_counts_coverage_only_after_settle() {
        let (state, _sys, _rx) = held_with(Duration::from_secs(60));
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        assert_eq!(kind(&state), Some(HoldKind::Launching));
        let (stream, generation, _) =
            state.plan_refresh(&BTreeSet::from([ident(10)]), Instant::now())[0].clone();
        let done = 1_000_000_000;
        state.finish_update(stream, generation, None, Some(done));
        let owners = || {
            Some(vec![(
                Some(ident(10)),
                BundleOf::App(vec!["com.foo".into()]),
            )])
        };
        state.recheck(&Snapshot {
            read_at: done + SETTLE - 1,
            owners: owners(),
        });
        assert_eq!(kind(&state), Some(HoldKind::Launching));
        state.recheck(&Snapshot {
            read_at: done + SETTLE,
            owners: owners(),
        });
        assert_eq!(state.hold(), None);
    }

    /// A held state with `com.qt` listed. Its only window owner is pid 30,
    /// whose lookup fails.
    fn held_on_a_failed_lookup() -> (Arc<ExclusionState>, Arc<FakeSys>, Events) {
        let (state, sys, rx) = held_with(Duration::from_secs(60));
        sys.starts.lock().unwrap().insert(30, [5].into());
        *sys.owners.lock().unwrap() = vec![30];
        state.set_excluded(["com.qt".to_string()]);
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        assert_eq!(kind(&state), Some(HoldKind::LookupFailed));
        (state, sys, rx)
    }

    fn failed_owner(id: Option<ProcessId>) -> Option<Vec<(Option<ProcessId>, BundleOf)>> {
        Some(vec![(id, BundleOf::LookupFailed)])
    }

    #[test]
    fn a_covered_lookup_failed_owner_ends_its_hold() {
        let (state, _sys, _rx) = held_on_a_failed_lookup();
        let t = state.target_for(&[], &[(30, "com.qt")], Instant::now());
        let (stream, generation, _) = state.plan_refresh(&t.set, Instant::now())[0].clone();
        let done = 1_000_000_000;
        state.finish_update(stream, generation, None, Some(done));
        state.recheck(&Snapshot {
            read_at: done + SETTLE,
            owners: failed_owner(Some(ident(30))),
        });
        assert_eq!(state.hold(), None);
    }

    #[test]
    fn an_uncovered_lookup_failed_owner_stays_held() {
        let (state, _sys, _rx) = held_on_a_failed_lookup();
        let t = state.target_for(&[], &[(30, "com.other")], Instant::now());
        assert!(state.plan_refresh(&t.set, Instant::now()).is_empty());
        state.recheck(&Snapshot {
            read_at: host_now().unwrap() + SETTLE,
            owners: failed_owner(Some(ident(30))),
        });
        assert_eq!(kind(&state), Some(HoldKind::LookupFailed));
    }

    #[test]
    fn a_lookup_failed_owner_with_no_identity_stays_held() {
        let (state, _sys, _rx) = held_on_a_failed_lookup();
        let t = state.target_for(&[], &[(30, "com.qt"), (31, "com.qt")], Instant::now());
        assert_eq!(t.listed, vec![0, 1]);
        let (stream, generation, _) = state.plan_refresh(&t.set, Instant::now())[0].clone();
        let done = 1_000_000_000;
        state.finish_update(stream, generation, None, Some(done));
        state.recheck(&Snapshot {
            read_at: done + SETTLE,
            owners: failed_owner(None),
        });
        assert_eq!(kind(&state), Some(HoldKind::LookupFailed));
    }

    #[test]
    fn a_stale_update_failure_records_no_error() {
        let (state, _sys, _rx) = held_with(Duration::from_secs(60));
        let _a = stream_on(&state, 1, 3);
        let (stream, generation, _) =
            state.plan_refresh(&BTreeSet::from([ident(10)]), Instant::now())[0].clone();
        state.finish_update(stream, generation + 1, Some("late".into()), host_now());
        assert_eq!(state.take_update_error(), None);
        state.finish_update(stream, generation, Some("now".into()), host_now());
        assert_eq!(state.take_update_error().as_deref(), Some("now"));
    }

    #[test]
    fn removing_the_app_clears_its_hold() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        state.set_excluded(["com.bar".to_string()]);
        assert_eq!(state.hold(), None);
    }

    #[test]
    fn an_unreadable_settings_file_holds_capture() {
        let (state, _sys, mut rx) = held();
        stream_on(&state, 1, 3);
        state.set_settings_unreadable(true);
        assert_eq!(kind(&state), Some(HoldKind::SettingsUnreadable));
        assert_eq!(got(&mut rx), vec![(1, true, 3)]);
    }

    #[test]
    fn check_frame_drops_while_settings_unreadable() {
        let (state, sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.set_excluded(Vec::new());
        state.set_settings_unreadable(true);
        let unreadable = Verdict::Drop {
            kind: HoldKind::SettingsUnreadable,
            bundle_id: None,
        };
        assert_eq!(state.check_frame(a, 1, host_now()), unreadable);
        assert_eq!(state.check_frame(a, 1, None), unreadable);
        assert_eq!(sys.reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_empty_list_passes_frames_again_once_the_settings_read() {
        let (state, _sys, mut rx) = held();
        let a = stream_on(&state, 1, 3);
        state.set_excluded(Vec::new());
        state.set_settings_unreadable(true);
        state.check_frame(a, 1, host_now());
        state.set_settings_unreadable(false);
        assert_eq!(state.hold(), None);
        assert_eq!(state.check_frame(a, 1, host_now()), Verdict::Safe);
        assert_eq!(got(&mut rx), vec![(1, true, 3), (1, false, 3)]);
    }

    #[test]
    fn a_check_slow_drop_during_a_launching_hold_changes_its_kind() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        state.check_frame(a, 1, None);
        assert_eq!(kind(&state), Some(HoldKind::CheckSlow));
    }

    #[test]
    fn a_new_blocking_app_replaces_the_hold_bundle_id() {
        let (state, sys, _rx) = held();
        state.set_excluded(["com.foo".to_string(), "com.bar".to_string()]);
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        *sys.owners.lock().unwrap() = vec![12];
        state.check_frame(a, 1, host_now());
        assert_eq!(state.hold().unwrap().bundle_id.as_deref(), Some("com.bar"));
    }

    #[test]
    fn a_launching_drop_keeps_not_listed_and_filter_failed() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        state.after_refresh(true);
        state.check_frame(a, 1, host_now());
        assert_eq!(kind(&state), Some(HoldKind::NotListed));
        state.after_refresh(false);
        state.check_frame(a, 1, host_now());
        assert_eq!(kind(&state), Some(HoldKind::FilterFailed));
    }

    #[test]
    fn no_drop_replaces_settings_unreadable() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.set_settings_unreadable(true);
        state.check_frame(a, 1, None);
        state.after_refresh(false);
        state.on_capture_stopped();
        assert_eq!(kind(&state), Some(HoldKind::SettingsUnreadable));
    }

    #[test]
    fn a_hold_keeps_its_since_ms_when_its_kind_changes() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        let since = state.hold().unwrap().since_ms;
        std::thread::sleep(Duration::from_millis(5));
        state.after_refresh(false);
        state.check_frame(a, 1, None);
        state.set_settings_unreadable(true);
        assert_eq!(state.hold().unwrap().since_ms, since);
    }

    #[test]
    fn hold_events_carry_the_capture_run() {
        let (state, _sys, mut rx) = held();
        let a = stream_on(&state, 5, 9);
        state.check_frame(a, 5, host_now());
        let event = rx.try_recv().unwrap();
        assert_eq!((event.run, event.display_id, event.started), (9, 5, true));
        assert!(event.wall_ms > 0);
    }

    #[test]
    fn hold_snapshot_reports_kind_bundle_and_since() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        let before = unix_ms();
        state.check_frame(a, 1, host_now());
        let hold = state.hold().unwrap();
        assert_eq!(hold.kind, HoldKind::Launching);
        assert_eq!(hold.bundle_id.as_deref(), Some("com.foo"));
        assert!(hold.since_ms >= before && hold.since_ms <= unix_ms());
    }

    #[test]
    fn retiring_streams_clears_held_displays() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        assert_eq!(state.held_displays(), vec![1]);
        state.retire_all(&[a]);
        assert!(state.held_displays().is_empty());
    }

    #[test]
    fn a_budget_hold_clears_the_exclusion_hold_but_not_settings_unreadable() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        state.on_capture_stopped();
        assert_eq!(state.hold(), None);
        state.set_settings_unreadable(true);
        state.on_capture_stopped();
        assert_eq!(kind(&state), Some(HoldKind::SettingsUnreadable));
    }

    #[test]
    fn a_checker_that_failed_to_spawn_is_retried_with_backoff() {
        let sys = Arc::new(apps_sys());
        *sys.owners.lock().unwrap() = vec![12];
        let tries = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&tries);
        let state = Arc::new(ExclusionState::new(sys).with_spawn(Box::new(move |w| {
            if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(std::io::Error::other("no threads"))
            } else {
                spawn_checker(w)
            }
        })));
        state.set_excluded(["com.foo".to_string()]);
        let a = stream_on(&state, 1, 3);
        assert_eq!(state.check_frame(a, 1, host_now()), check_slow());
        assert_eq!(kind(&state), Some(HoldKind::CheckSlow));
        let began = Instant::now();
        assert_eq!(state.check_frame(a, 1, host_now()), check_slow());
        assert!(began.elapsed() < CHECK_BUDGET, "no wait while down");
        assert_eq!(
            tries.load(Ordering::SeqCst),
            1,
            "no retry before the backoff"
        );
        std::thread::sleep(SPAWN_BACKOFF_FIRST + Duration::from_millis(50));
        assert_eq!(state.check_frame(a, 1, host_now()), Verdict::Safe);
        assert_eq!(tries.load(Ordering::SeqCst), 2);
        assert_eq!(state.hold(), None);
    }

    #[test]
    fn a_display_covered_at_start_gets_its_hold_end() {
        let (state, _sys, mut rx) = held();
        state.set_excluded(Vec::new());
        state.set_settings_unreadable(true);
        let a = stream_on(&state, 1, 4);
        assert_eq!(got(&mut rx), vec![(1, true, 4)]);
        state.set_settings_unreadable(false);
        assert_eq!(state.check_frame(a, 1, host_now()), Verdict::Safe);
        assert_eq!(got(&mut rx), vec![(1, false, 4)]);
    }

    #[test]
    fn retiring_one_stream_keeps_the_other_display_held() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        stream_on(&state, 2, 3);
        state.check_frame(a, 1, host_now());
        state.retire_all(&[a]);
        assert_eq!(state.held_displays(), vec![2]);
    }

    #[test]
    fn while_unreadable_no_other_cause_replaces_the_hold() {
        let (state, sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.set_settings_unreadable(true);
        // Foo is on screen and listed, so a checked frame would hold as
        // launching. The flag returns first, with no window read.
        state.check_frame(a, 1, host_now());
        state.check_frame(a, 1, None);
        assert_eq!(kind(&state), Some(HoldKind::SettingsUnreadable));
        assert_eq!(sys.reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_recheck_follows_the_current_cause() {
        let (state, sys, _rx) = held();
        sys.starts.lock().unwrap().insert(30, [5].into());
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        assert_eq!(kind(&state), Some(HoldKind::Launching));
        *sys.owners.lock().unwrap() = vec![10, 30];
        let (stream, generation, _) =
            state.plan_refresh(&BTreeSet::from([ident(10)]), Instant::now())[0].clone();
        state.finish_update(stream, generation, None, host_now());
        assert!(wait_for(|| kind(&state) == Some(HoldKind::LookupFailed)));
        assert_eq!(state.hold().unwrap().bundle_id, None);
    }

    #[test]
    fn a_hold_naming_no_app_keeps_its_kind_after_a_refresh() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, None);
        state.after_refresh(false);
        assert_eq!(kind(&state), Some(HoldKind::CheckSlow));
        state.after_refresh(true);
        assert_eq!(kind(&state), Some(HoldKind::CheckSlow));
    }

    #[test]
    fn a_settled_refresh_turns_filter_failed_into_not_listed() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        state.after_refresh(false);
        state.after_refresh(true);
        assert_eq!(kind(&state), Some(HoldKind::NotListed));
    }

    #[test]
    fn the_recheck_flag_follows_the_hold() {
        let (state, sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        assert!(state.check_lock().holding);
        sys.owners.lock().unwrap().clear();
        state.check_frame(a, 1, host_now());
        assert!(!state.check_lock().holding);
        *sys.owners.lock().unwrap() = vec![10];
        state.check_frame(a, 1, host_now());
        assert!(state.check_lock().holding);
        state.on_capture_stopped();
        assert!(!state.check_lock().holding);
        state.check_frame(a, 1, host_now());
        assert!(state.check_lock().holding);
        state.set_settings_unreadable(true);
        assert!(!state.check_lock().holding, "no recheck clears this hold");
    }

    #[test]
    fn a_failing_spawn_backs_off_to_thirty_seconds() {
        let state = Arc::new(
            ExclusionState::new(Arc::new(apps_sys()))
                .with_spawn(Box::new(|_| Err(std::io::Error::other("no threads")))),
        );
        let mut backoffs = Vec::new();
        for _ in 0..6 {
            assert!(!state.start_checker());
            let mut spawner = state.spawner.lock().unwrap();
            backoffs.extend([spawner.backoff.as_secs()]);
            spawner.next_try = None;
        }
        assert_eq!(backoffs, vec![2, 4, 8, 16, 30, 30]);
    }

    #[test]
    fn a_retired_stream_frame_with_an_empty_list_ends_no_span() {
        // No checker, so no recheck relabels or clears the hold mid-test.
        let sys = Arc::new(apps_sys());
        *sys.owners.lock().unwrap() = vec![10];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state = Arc::new(
            ExclusionState::new(sys)
                .with_hold_events(tx)
                .with_spawn(Box::new(|_| Ok(()))),
        );
        state.set_excluded(["com.foo".to_string()]);
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, None);
        got(&mut rx);
        state.lock().book.retire(a);
        state.set_excluded(Vec::new());
        assert_eq!(state.check_frame(a, 1, host_now()), Verdict::Safe);
        assert!(got(&mut rx).is_empty());
        assert_eq!(state.hold(), None, "emptying the list cleared it");
    }

    #[test]
    fn a_refresh_that_covered_the_app_keeps_launching() {
        let (state, _sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        let (stream, generation, _) =
            state.plan_refresh(&BTreeSet::from([ident(10)]), Instant::now())[0].clone();
        state.finish_update(stream, generation, None, host_now());
        state.after_refresh(true);
        // The 20 ms recheck may clear the hold first. Either way it isn't
        // relabeled.
        assert!(matches!(kind(&state), Some(HoldKind::Launching) | None));
    }

    #[test]
    fn each_hold_start_and_end_is_logged_with_its_kind_and_time() {
        let (state, sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        std::thread::sleep(Duration::from_millis(20));
        sys.owners.lock().unwrap().clear();
        state.check_frame(a, 1, host_now());
        let (log, dropped) = state.take_hold_log();
        assert_eq!(dropped, 0);
        assert_eq!(log.len(), 2);
        assert!(log[0].started && log[0].kind == HoldKind::Launching);
        assert!(!log[1].started && log[1].held_ms >= 20);
        assert!(state.take_hold_log().0.is_empty());
    }

    #[test]
    fn a_full_hold_log_counts_what_it_dropped() {
        let (state, _sys, _rx) = held();
        for _ in 0..(HOLD_LOG_CAP + 3) {
            state.set_settings_unreadable(true);
            state.set_settings_unreadable(false);
        }
        let (log, dropped) = state.take_hold_log();
        assert_eq!(log.len(), HOLD_LOG_CAP);
        assert_eq!(dropped, (2 * (HOLD_LOG_CAP + 3) - HOLD_LOG_CAP) as u64);
        assert_eq!(state.take_hold_log().1, 0);
    }

    #[test]
    fn settings_going_unreadable_mid_check_still_holds_as_settings() {
        let sys = Arc::new(apps_sys());
        *sys.owners.lock().unwrap() = vec![10];
        let state = Arc::new(ExclusionState {
            check_budget: Duration::from_secs(10),
            ..ExclusionState::new(sys.clone())
        });
        state.set_excluded(["com.foo".to_string()]);
        let (started_tx, started) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        *sys.read_gate.lock().unwrap() = Some((started_tx, release_rx));
        let a = stream_on(&state, 1, 3);
        assert_eq!(sys.reads.load(Ordering::SeqCst), 0);
        let other = Arc::clone(&state);
        let flip = std::thread::spawn(move || {
            started.recv().unwrap();
            other.set_settings_unreadable(true);
            release.send(()).unwrap();
        });
        let v = state.check_frame(a, 1, host_now());
        // A check that never read leaves the gate set. Dropping it ends the
        // flip thread's wait, so the join fails instead of hanging.
        drop(sys.read_gate.lock().unwrap().take());
        flip.join().unwrap();
        assert_eq!(
            v,
            Verdict::Drop {
                kind: HoldKind::SettingsUnreadable,
                bundle_id: None,
            }
        );
        assert_eq!(kind(&state), Some(HoldKind::SettingsUnreadable));
    }

    #[test]
    fn a_release_carries_the_accepted_frame_time() {
        let (state, sys, mut rx) = held_with(Duration::from_secs(60));
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        got(&mut rx);
        sys.owners.lock().unwrap().clear();
        let at = FrameTime {
            wall_ms: 1_234,
            uptime: Instant::now(),
        };
        state.check_frame_at(a, 1, host_now(), at);
        let release = rx.try_recv().unwrap();
        assert!(!release.started);
        assert_eq!((release.wall_ms, release.uptime), (at.wall_ms, at.uptime));
    }

    #[test]
    fn each_hold_event_wakes_the_loop() {
        let (state, sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let woke = || {
            rt.block_on(async {
                tokio::select! {
                    biased;
                    _ = state.hold_events_ready.notified() => true,
                    _ = std::future::ready(()) => false,
                }
            })
        };
        state.check_frame(a, 1, None);
        assert!(woke(), "a start wakes the loop");
        assert!(!woke(), "one permit per wake");
        sys.owners.lock().unwrap().clear();
        state.check_frame(a, 1, host_now());
        assert!(woke(), "a release wakes the loop");
    }

    #[test]
    fn a_hold_clear_releases_every_held_display_at_the_frame_time() {
        let (state, sys, mut rx) = held_with(Duration::from_secs(60));
        let a = stream_on(&state, 1, 3);
        stream_on(&state, 2, 3);
        state.check_frame(a, 1, host_now());
        got(&mut rx);
        sys.owners.lock().unwrap().clear();
        let at = FrameTime {
            wall_ms: 4_321,
            uptime: Instant::now(),
        };
        state.check_frame_at(a, 1, host_now(), at);
        let mut released: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|e| (e.display_id, e.started, e.wall_ms))
            .collect();
        released.sort();
        assert_eq!(released, [(1, false, 4_321), (2, false, 4_321)]);
    }

    #[test]
    fn the_recheck_clears_a_hold_with_no_frame() {
        let (state, sys, mut rx) = held();
        let a = stream_on(&state, 1, 3);
        stream_on(&state, 2, 3);
        state.check_frame(a, 1, host_now());
        got(&mut rx);
        sys.owners.lock().unwrap().clear();
        assert!(wait_for(|| state.hold().is_none()));
        assert!(got(&mut rx).is_empty(), "the spans reopen only at a frame");
        assert_eq!(state.held_displays(), vec![1, 2]);
        let at = FrameTime {
            wall_ms: 5_678,
            uptime: Instant::now(),
        };
        state.check_frame_at(a, 1, host_now(), at);
        let mut released: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|e| (e.display_id, e.started, e.wall_ms))
            .collect();
        released.sort();
        assert_eq!(released, [(1, false, 5_678), (2, false, 5_678)]);
    }

    #[test]
    fn a_display_whose_stream_is_uncovered_stays_held() {
        let (state, _sys, mut rx) = held();
        let mut run = StartRun::new(&state, 3);
        let a = run.register();
        assert!(run.record(&[(a, 1)], &BTreeSet::from([ident(10)])));
        run.finish();
        stream_on(&state, 2, 3);
        state.check_frame(a, 1, None);
        got(&mut rx);
        // Stream a covers the window and display 2's stream doesn't, so the
        // hold stays and neither display is released.
        let v = state.check_frame(a, 1, host_now());
        assert_ne!(v, Verdict::Safe);
        assert!(got(&mut rx).is_empty());
        assert!(state.hold().is_some());
        assert_eq!(state.held_displays(), vec![1, 2]);
    }

    #[test]
    fn a_drop_starts_every_display_hold_at_the_frame_time() {
        let (state, _sys, mut rx) = held_with(Duration::from_secs(60));
        let a = stream_on(&state, 1, 3);
        stream_on(&state, 2, 3);
        let at = FrameTime {
            wall_ms: 2_468,
            uptime: Instant::now(),
        };
        state.check_frame_at(a, 1, host_now(), at);
        let starts: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|e| (e.display_id, e.started, e.wall_ms == at.wall_ms))
            .collect();
        assert!(starts.contains(&(1, true, true)), "{starts:?}");
        assert!(starts.contains(&(2, true, true)), "{starts:?}");
    }

    #[test]
    fn hides_process_with_no_sck_read_hides_a_listed_app_and_a_failed_lookup_only() {
        let sys = apps_sys();
        sys.paths.lock().unwrap().insert(40, "/usr/bin/tool".into());
        sys.starts.lock().unwrap().insert(40, [5].into());
        let state = ExclusionState::new(Arc::new(sys));
        assert!(!state.hides_process(10), "an empty list hides nothing");
        assert!(!state.hides_process(99), "not even a failed lookup");
        state.set_excluded(["com.foo".to_string()]);
        assert!(state.hides_process(10), "listed, read at call time");
        assert!(state.hides_process(11), "a helper inside a listed app");
        assert!(!state.hides_process(12), "not listed");
        assert!(!state.hides_process(40), "outside any app");
        assert!(state.hides_process(99), "lookup failed");
    }

    /// A gated state listing `com.wrap`, with Bar (pid 12) the only window
    /// owner. Bar's path names only `com.bar`, so only its SCK id can list it.
    /// `running` is the SCK read at capture start, as (pid, SCK id).
    fn wrapped(running: &[(i32, &str)]) -> (Arc<ExclusionState>, Arc<FakeSys>, StreamId) {
        let (state, sys, s) = gated(0);
        *sys.owners.lock().unwrap() = vec![12];
        state.set_excluded(["com.wrap".to_string()]);
        state.target_for(&[], running, Instant::now());
        (state, sys, s)
    }

    /// Point every stream at `set`, and complete each update before now.
    fn cover(state: &ExclusionState, set: &BTreeSet<ProcessId>) {
        let done = host_now().map(|t| t - SETTLE);
        for (s, generation, _) in state.plan_refresh(set, Instant::now()) {
            state.finish_update(s, generation, None, done);
        }
    }

    fn by_sck() -> Verdict {
        Verdict::Drop {
            kind: HoldKind::Launching,
            bundle_id: Some("com.wrap".into()),
        }
    }

    fn unknown() -> Verdict {
        Verdict::Drop {
            kind: HoldKind::Launching,
            bundle_id: None,
        }
    }

    #[test]
    fn an_app_listed_only_by_its_sck_id_is_hidden_from_metadata() {
        let (state, _sys, _s) = wrapped(&[(10, "com.foo"), (12, "com.wrap")]);
        assert!(state.hides_process(12));
        assert!(!state.hides_process(10), "the read shows it, unlisted");
    }

    #[test]
    fn an_app_listed_only_by_its_sck_id_holds_frames_until_covered() {
        let (state, _sys, s) = wrapped(&[(10, "com.foo"), (12, "com.wrap")]);
        assert_eq!(state.check_frame(s, 1, host_now()), by_sck());
        cover(&state, &BTreeSet::from([ident(12)]));
        assert_eq!(state.check_frame(s, 1, host_now()), Verdict::Safe);
    }

    #[test]
    fn an_app_launched_after_the_last_sck_read_holds_until_a_refresh_lists_it() {
        let (state, _sys, s) = wrapped(&[(10, "com.foo")]);
        assert!(state.hides_process(12), "unknown until a read shows it");
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
        assert!(
            state.take_new_blocker(),
            "the drop brings a refresh at once"
        );
        let t = state.target_for(&[], &[(10, "com.foo"), (12, "com.wrap")], Instant::now());
        assert_eq!(state.check_frame(s, 1, host_now()), by_sck());
        cover(&state, &t.set);
        assert_eq!(state.check_frame(s, 1, host_now()), Verdict::Safe);
        assert!(state.hides_process(12));
    }

    /// Two reads that lack pid 12, the second `FOLLOW_UP` after the first.
    fn check_out(state: &ExclusionState) {
        let first = Instant::now();
        state.target_for(&[], &[(10, "com.foo")], first);
        state.target_for(&[], &[(10, "com.foo")], first + FOLLOW_UP);
    }

    #[test]
    fn an_owner_no_sck_read_shows_holds_until_one_follow_up_read() {
        let (state, _sys, s) = wrapped(&[(10, "com.foo")]);
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
        assert_eq!(state.refresh_notifies(), 1);
        let first = Instant::now();
        state.target_for(&[], &[(10, "com.foo")], first);
        assert!(state.take_refresh_request());
        assert_eq!(
            state.check_frame(s, 1, host_now()),
            unknown(),
            "one read isn't enough"
        );
        assert!(state.hides_process(12));
        assert_eq!(
            state.refresh_notifies(),
            2,
            "the drop asks for the follow-up"
        );
        state.target_for(&[], &[(10, "com.foo")], first + FOLLOW_UP);
        assert!(state.take_refresh_request());
        assert_eq!(state.check_frame(s, 1, host_now()), Verdict::Safe);
        assert_eq!(state.check_frame(s, 1, host_now()), Verdict::Safe);
        assert_eq!(state.refresh_notifies(), 2, "no third refresh");
        assert!(!state.hides_process(12));
    }

    #[test]
    fn a_recheck_asks_for_the_follow_up_read_on_a_still_screen() {
        let (state, _sys, s) = wrapped(&[(10, "com.foo")]);
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
        let first = Instant::now();
        state.target_for(&[], &[(10, "com.foo")], first);
        assert!(state.take_refresh_request());
        let bar = (Some(ident(12)), BundleOf::App(vec!["com.bar".to_string()]));
        let snapshot = Snapshot {
            read_at: host_now().unwrap(),
            owners: Some(vec![bar]),
        };
        state.recheck(&snapshot);
        assert!(
            state.take_refresh_request(),
            "no frame came, so the recheck asks"
        );
        state.target_for(&[], &[(10, "com.foo")], first + FOLLOW_UP);
        state.recheck(&snapshot);
        assert_eq!(state.hold(), None);
        assert!(!state.take_refresh_request(), "checked, so no more");
    }

    /// A recheck of the windows in `owners`, read now.
    fn recheck_with(state: &ExclusionState, owners: Vec<(Option<ProcessId>, BundleOf)>) {
        state.recheck(&Snapshot {
            read_at: host_now().unwrap(),
            owners: Some(owners),
        });
    }

    #[test]
    fn a_recheck_asks_for_a_read_of_an_owner_it_sees_first() {
        let (state, _sys, s) = wrapped(&[(10, "com.foo")]);
        state.check_frame(s, 1, host_now());
        check_out(&state);
        assert!(state.take_refresh_request());
        // Pid 40 runs from no bundle, and no frame showed it.
        recheck_with(&state, vec![(Some(ident(40)), BundleOf::NoApp)]);
        assert_eq!(kind(&state), Some(HoldKind::Launching));
        assert!(state.take_refresh_request());
    }

    #[test]
    fn a_recheck_never_asks_for_a_listed_or_checked_blocker() {
        let (state, _sys, s) = wrapped(&[(10, "com.foo")]);
        state.set_excluded(["com.wrap".to_string(), "com.bar".to_string()]);
        let bar = || vec![(Some(ident(12)), BundleOf::App(vec!["com.bar".to_string()]))];
        assert_eq!(
            state.check_frame(s, 1, host_now()),
            Verdict::Drop {
                kind: HoldKind::Launching,
                bundle_id: Some("com.bar".into()),
            }
        );
        assert!(state.take_refresh_request());
        recheck_with(&state, bar());
        assert!(!state.take_refresh_request(), "listed by path, unsettled");
        check_out(&state);
        recheck_with(&state, bar());
        assert!(!state.take_refresh_request(), "listed by path, checked");
        assert_eq!(kind(&state), Some(HoldKind::Launching));
    }

    #[test]
    fn a_read_begun_before_the_sighting_does_not_count() {
        let (state, _sys, s) = wrapped(&[(10, "com.foo")]);
        let before = Instant::now();
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
        state.target_for(&[], &[(10, "com.foo")], before);
        state.target_for(&[], &[(10, "com.foo")], before + FOLLOW_UP / 2);
        state.target_for(&[], &[(10, "com.foo")], before + FOLLOW_UP);
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
    }

    #[test]
    fn the_follow_up_gap_counts_from_the_first_read_not_the_sighting() {
        let (state, _sys, s) = wrapped(&[(10, "com.foo")]);
        let first = Instant::now();
        let seen = first - 2 * FOLLOW_UP;
        state.lock().unknown.insert(ident(12), Note::Seen(seen));
        state.target_for(&[], &[(10, "com.foo")], first);
        state.target_for(&[], &[(10, "com.foo")], first + FOLLOW_UP / 2);
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
    }

    #[test]
    fn a_follow_up_read_begun_too_soon_does_not_check_it() {
        let (state, _sys, s) = wrapped(&[(10, "com.foo")]);
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
        let first = Instant::now();
        state.target_for(&[], &[(10, "com.foo")], first);
        state.target_for(&[], &[(10, "com.foo")], first + FOLLOW_UP / 2);
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
    }

    #[test]
    fn a_reused_pid_gets_its_own_check() {
        let (state, sys, s) = wrapped(&[(10, "com.foo")]);
        state.check_frame(s, 1, host_now());
        check_out(&state);
        assert_eq!(state.check_frame(s, 1, host_now()), Verdict::Safe);
        sys.starts.lock().unwrap().insert(12, [6].into());
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
        state.target_for(&[], &[(10, "com.foo")], Instant::now());
        assert!(
            !state.lock().unknown.contains_key(&ident(12)),
            "the exited process's note is gone"
        );
    }

    #[test]
    fn owners_first_seen_together_are_all_checked_by_the_same_reads() {
        let (state, sys, s) = wrapped(&[(10, "com.foo")]);
        sys.starts.lock().unwrap().insert(40, [5].into());
        sys.paths.lock().unwrap().insert(40, "/usr/bin/say".into());
        *sys.owners.lock().unwrap() = vec![12, 40];
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
        let first = Instant::now();
        state.target_for(&[], &[(10, "com.foo")], first);
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
        state.target_for(&[], &[(10, "com.foo")], first + FOLLOW_UP);
        assert_eq!(state.check_frame(s, 1, host_now()), Verdict::Safe);
        assert_eq!(
            state.refresh_notifies(),
            1,
            "one refresh request, not one each"
        );
    }

    #[test]
    fn a_checked_owner_a_read_shows_is_unchecked_once_a_read_lacks_it_again() {
        let (state, _sys, s) = wrapped(&[(10, "com.foo")]);
        state.check_frame(s, 1, host_now());
        check_out(&state);
        assert_eq!(state.check_frame(s, 1, host_now()), Verdict::Safe);
        state.target_for(&[], &[(10, "com.foo"), (12, "com.bar")], Instant::now());
        state.target_for(&[], &[(10, "com.foo")], Instant::now());
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
    }

    #[test]
    fn a_read_while_the_list_is_empty_keeps_the_sck_ids() {
        let (state, sys, s) = gated(0);
        *sys.owners.lock().unwrap() = vec![12];
        state.set_excluded(Vec::<String>::new());
        state.target_for(&[], &[(10, "com.foo"), (12, "com.wrap")], Instant::now());
        state.set_excluded(["com.wrap".to_string()]);
        assert_eq!(state.check_frame(s, 1, host_now()), by_sck());
    }

    #[test]
    fn the_ui_sck_id_never_lists_an_owner_at_the_gate() {
        let ui = crate::engine::UI_BUNDLE_ID;
        let (state, _sys, s) = wrapped(&[(10, "com.foo"), (12, ui)]);
        state.set_excluded([ui.to_string()]);
        assert_eq!(state.check_frame(s, 1, host_now()), Verdict::Safe);
        assert!(!state.hides_process(12));
    }

    #[test]
    fn a_hold_on_an_app_launched_after_the_last_read_relabels_after_a_refresh() {
        for (settled, want) in [(false, HoldKind::FilterFailed), (true, HoldKind::NotListed)] {
            let (state, _sys, s) = wrapped(&[(10, "com.foo")]);
            assert_eq!(state.check_frame(s, 1, host_now()), unknown());
            state.target_for(&[], &[(10, "com.foo"), (12, "com.wrap")], Instant::now());
            state.after_refresh(settled);
            let hold = state.hold().unwrap();
            assert_eq!(hold.kind, want, "settled: {settled}");
            assert_eq!(hold.bundle_id.as_deref(), Some("com.wrap"));
        }
    }

    #[test]
    fn a_failed_path_lookup_with_a_listed_sck_id_relabels_after_a_refresh() {
        // Pid 30 has an identity, but its path can't be read.
        let cases = [(false, HoldKind::FilterFailed), (true, HoldKind::NotListed)];
        for known_before in [true, false] {
            for (settled, want) in cases {
                let (state, sys, s) = gated(0);
                sys.starts.lock().unwrap().insert(30, [5].into());
                *sys.owners.lock().unwrap() = vec![30];
                state.set_excluded(["com.qt".to_string()]);
                let apps: &[(i32, &str)] = if known_before { &[(30, "com.qt")] } else { &[] };
                state.target_for(&[], apps, Instant::now());
                state.check_frame(s, 1, host_now());
                state.target_for(&[], &[(30, "com.qt")], Instant::now());
                state.after_refresh(settled);
                let hold = state.hold().unwrap();
                assert_eq!(
                    hold.kind, want,
                    "known before: {known_before}, settled: {settled}"
                );
                assert_eq!(hold.bundle_id.as_deref(), Some("com.qt"));
            }
        }
    }

    #[test]
    fn a_refresh_with_an_empty_list_leaves_an_unnamed_hold_alone() {
        let (state, _sys, s) = wrapped(&[(10, "com.foo")]);
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
        state.check_lock().latest = Some(Arc::new(Snapshot {
            read_at: host_now().unwrap(),
            owners: Some(vec![(None, BundleOf::LookupFailed)]),
        }));
        // The race the recheck comment names: the list emptied, but a hold
        // is still up.
        state.lock().excluded.clear();
        state.after_refresh(true);
        assert_eq!(kind(&state), Some(HoldKind::Launching));
    }

    #[test]
    fn a_full_note_table_sends_an_evicted_owner_back_to_unchecked() {
        let (state, _sys, s) = wrapped(&[(10, "com.foo")]);
        let checked: Vec<_> = (1_000..1_000 + UNKNOWN_CAP as i32).map(ident).collect();
        state.lock().unknown = checked.iter().map(|p| (*p, Note::Checked)).collect();
        assert_eq!(state.check_frame(s, 1, host_now()), unknown());
        let inner = state.lock();
        assert_eq!(inner.unknown.len(), UNKNOWN_CAP);
        assert!(
            matches!(inner.unknown[&ident(12)], Note::Seen(_)),
            "the new owner is unchecked"
        );
        let evicted: Vec<_> = checked
            .iter()
            .filter(|p| !inner.unknown.contains_key(p))
            .collect();
        assert_eq!(evicted.len(), 1);
        assert!(
            inner.sck_view().unsettled(*evicted[0]),
            "evicted means unchecked"
        );
    }

    #[test]
    fn a_hold_on_an_app_listed_only_by_its_sck_id_relabels_after_a_refresh() {
        // Pid 11's H.app id can't be read, so its path lookup is incomplete.
        let (state, sys, s) = gated(0);
        *sys.owners.lock().unwrap() = vec![11];
        state.set_excluded(["com.h".to_string()]);
        state.target_for(&[], &[(11, "com.h")], Instant::now());
        state.check_frame(s, 1, host_now());
        assert_eq!(kind(&state), Some(HoldKind::Launching));
        state.after_refresh(false);
        assert_eq!(kind(&state), Some(HoldKind::FilterFailed));
        state.after_refresh(true);
        assert_eq!(kind(&state), Some(HoldKind::NotListed), "still uncovered");
    }

    #[test]
    fn bundle_dirs_lists_every_bundle_on_the_path_outermost_first() {
        assert_eq!(
            bundle_dirs(
                "/Applications/Foo.app/Contents/Developer/Sim.app/Contents/MacOS/Sim",
                dot_app
            ),
            vec![
                Some("/Applications/Foo.app"),
                Some("/Applications/Foo.app/Contents/Developer/Sim.app")
            ]
        );
    }

    const STEAM_DIR: &str = "/Users/me/Library/Application Support/Steam/Steam.AppBundle/Steam";

    #[test]
    fn a_bundle_not_named_dot_app_is_listed_by_its_id() {
        let sys = apps_sys();
        sys.bundle_dirs.lock().unwrap().insert(STEAM_DIR.into());
        sys.starts.lock().unwrap().insert(60, [5].into());
        sys.paths
            .lock()
            .unwrap()
            .insert(60, format!("{STEAM_DIR}/Contents/MacOS/steam_osx"));
        sys.bundles.lock().unwrap().insert(
            STEAM_DIR.into(),
            [Some("com.example.game".to_string())].into(),
        );
        let state = ExclusionState::new(Arc::new(sys));
        state.set_excluded(["com.example.game".to_string()]);
        assert!(state.hides_process(60));
        assert_eq!(
            state.target_for(&[], &[(60, "")], Instant::now()).listed,
            vec![0]
        );
    }

    #[test]
    fn a_plain_folder_named_dot_app_is_not_a_bundle_and_does_not_hold() {
        let sys = apps_sys();
        sys.plain_dirs
            .lock()
            .unwrap()
            .insert("/Users/me/acme.app".into());
        sys.starts.lock().unwrap().insert(61, [5].into());
        sys.paths.lock().unwrap().insert(
            61,
            "/Users/me/acme.app/build/Acme.app/Contents/MacOS/Acme".into(),
        );
        sys.bundles.lock().unwrap().insert(
            "/Users/me/acme.app/build/Acme.app".into(),
            [Some("com.example.acme".to_string())].into(),
        );
        let sys = Arc::new(sys);
        let state = ExclusionState::new(sys.clone());
        state.set_excluded(["com.foo".to_string()]);
        assert!(!state.hides_process(61), "not a failed lookup");
        let owner = BundleCache::default().lookup(&*sys, 61);
        assert_eq!(owner.1, BundleOf::App(vec!["com.example.acme".into()]));
        let excluded = BTreeSet::from(["com.foo".to_string()]);
        assert_eq!(
            judge_owners(
                0,
                &[owner],
                &excluded,
                &CoverageBook::default(),
                SckView::default()
            )
            .0,
            Verdict::Safe
        );
    }

    /// `apps_sys` plus pid 50, an app nested inside Foo with its own id, and
    /// pid 51, one nested inside Bar.
    fn nested_sys() -> FakeSys {
        let sys = apps_sys();
        for (pid, app, id) in [
            (
                50,
                "/Applications/Foo.app/Contents/Developer/Sim.app",
                "com.foo.sim",
            ),
            (
                51,
                "/Applications/Bar.app/Contents/Developer/Kit.app",
                "com.bar.kit",
            ),
        ] {
            sys.starts.lock().unwrap().insert(pid, [5].into());
            sys.paths
                .lock()
                .unwrap()
                .insert(pid, format!("{app}/Contents/MacOS/X"));
            sys.bundles
                .lock()
                .unwrap()
                .insert(app.into(), [Some(id.to_string())].into());
        }
        sys
    }

    #[test]
    fn a_nested_app_listed_by_its_own_id_is_hidden_and_judged_excluded() {
        let state = ExclusionState::new(Arc::new(nested_sys()));
        state.set_excluded(["com.foo.sim".to_string()]);
        assert!(state.hides_process(50));
        assert!(!state.hides_process(10), "its outer app isn't listed");
        let t = state.target_for(&[], &[(10, ""), (50, "")], Instant::now());
        assert_eq!(t.listed, vec![1]);
        let excluded = BTreeSet::from(["com.foo.sim".to_string()]);
        let owner = BundleCache::default().lookup(&nested_sys(), 50);
        assert_eq!(
            judge_owners(
                0,
                &[owner],
                &excluded,
                &CoverageBook::default(),
                SckView::default()
            )
            .0,
            Verdict::Drop {
                kind: HoldKind::Launching,
                bundle_id: Some("com.foo.sim".into()),
            }
        );
    }

    #[test]
    fn a_helper_or_nested_app_inside_a_listed_outer_app_is_excluded() {
        let state = ExclusionState::new(Arc::new(nested_sys()));
        state.set_excluded(["com.foo".to_string()]);
        assert!(state.hides_process(11));
        assert!(state.hides_process(50));
        assert_eq!(
            state
                .target_for(&[], &[(11, ""), (50, ""), (12, "")], Instant::now())
                .listed,
            vec![0, 1]
        );
        let excluded = BTreeSet::from(["com.foo".to_string()]);
        let owner = BundleCache::default().lookup(&nested_sys(), 50);
        assert_eq!(
            judge_owners(
                0,
                &[owner],
                &excluded,
                &CoverageBook::default(),
                SckView::default()
            )
            .0,
            Verdict::Drop {
                kind: HoldKind::Launching,
                bundle_id: Some("com.foo".into()),
            }
        );
    }

    #[test]
    fn with_both_listed_the_hold_names_the_nested_app() {
        let excluded = BTreeSet::from(["com.foo".to_string(), "com.foo.sim".to_string()]);
        let owner = BundleCache::default().lookup(&nested_sys(), 50);
        assert_eq!(owner.1.listed_in(&excluded), Some("com.foo.sim"));
        let helper = BundleCache::default().lookup(&nested_sys(), 11);
        assert_eq!(helper.1.listed_in(&excluded), Some("com.foo"));
    }

    #[test]
    fn a_failed_inner_read_is_asked_again() {
        let sys = nested_sys();
        sys.bundles.lock().unwrap().insert(
            "/Applications/Foo.app/Contents/Developer/Sim.app".into(),
            [None, Some("com.foo.sim".to_string())].into(),
        );
        let mut cache = BundleCache::default();
        assert_eq!(
            cache.lookup(&sys, 50).1,
            BundleOf::Incomplete(vec!["com.foo".into()])
        );
        assert_eq!(
            cache.lookup(&sys, 50).1,
            BundleOf::App(vec!["com.foo".into(), "com.foo.sim".into()])
        );
    }

    #[test]
    fn an_inner_bundle_that_cannot_be_checked_is_incomplete() {
        let sys = nested_sys();
        sys.unknown_dirs
            .lock()
            .unwrap()
            .insert("/Applications/Foo.app/Contents/Developer/Sim.app".into());
        let mut cache = BundleCache::default();
        assert_eq!(
            cache.lookup(&sys, 50).1,
            BundleOf::Incomplete(vec!["com.foo".into()])
        );
        sys.unknown_dirs.lock().unwrap().clear();
        assert_eq!(
            cache.lookup(&sys, 50).1,
            BundleOf::App(vec!["com.foo".into(), "com.foo.sim".into()]),
            "not cached"
        );
    }

    /// A folder the daemon may not read: every check inside it fails.
    fn denied_sys(pid: i32, exe: &str) -> FakeSys {
        let sys = apps_sys();
        sys.starts.lock().unwrap().insert(pid, [5].into());
        sys.paths.lock().unwrap().insert(pid, exe.into());
        let mut unknown = sys.unknown_dirs.lock().unwrap();
        for (i, _) in exe.match_indices('/') {
            let dir = &exe[..i];
            if dir.starts_with("/Users/me/Documents") {
                unknown.insert(dir.to_string());
            }
        }
        drop(unknown);
        sys
    }

    #[test]
    fn an_app_in_a_folder_that_cannot_be_checked_fails_the_lookup() {
        let sys = denied_sys(60, "/Users/me/Documents/Foo.app/Contents/MacOS/Foo");
        let mut cache = BundleCache::default();
        assert_eq!(cache.lookup(&sys, 60).1, BundleOf::LookupFailed);
        sys.unknown_dirs.lock().unwrap().clear();
        sys.bundles.lock().unwrap().insert(
            "/Users/me/Documents/Foo.app".into(),
            [Some("com.foo".to_string())].into(),
        );
        assert_eq!(
            cache.lookup(&sys, 60).1,
            BundleOf::App(vec!["com.foo".into()]),
            "not cached"
        );
    }

    #[test]
    fn an_upper_case_app_in_a_folder_that_cannot_be_checked_fails_the_lookup() {
        let sys = denied_sys(62, "/Users/me/Documents/Foo.APP/Contents/MacOS/Foo");
        let mut cache = BundleCache::default();
        assert_eq!(cache.lookup(&sys, 62).1, BundleOf::LookupFailed);
    }

    #[test]
    fn a_tool_in_a_folder_that_cannot_be_checked_is_no_app() {
        let sys = denied_sys(61, "/Users/me/Documents/proj/target/debug/tool");
        let mut cache = BundleCache::default();
        assert_eq!(cache.lookup(&sys, 61).1, BundleOf::NoApp);
    }

    #[test]
    fn a_folder_inside_the_outer_bundle_that_cannot_be_checked_is_incomplete() {
        let sys = nested_sys();
        sys.unknown_dirs
            .lock()
            .unwrap()
            .insert("/Applications/Foo.app/Contents/Developer".into());
        let mut cache = BundleCache::default();
        assert_eq!(
            cache.lookup(&sys, 50).1,
            BundleOf::Incomplete(vec!["com.foo".into(), "com.foo.sim".into()])
        );
    }

    #[test]
    fn a_failed_inner_read_drops_the_frame_until_it_reads() {
        let sys = Arc::new(nested_sys());
        sys.bundles.lock().unwrap().insert(
            "/Applications/Foo.app/Contents/Developer/Sim.app".into(),
            [None, None, Some("com.foo.sim".to_string())].into(),
        );
        *sys.owners.lock().unwrap() = vec![50];
        let state = Arc::new(ExclusionState::new(sys.clone()));
        state.set_excluded(["com.foo.sim".to_string()]);
        let a = stream_on(&state, 1, 3);
        assert!(matches!(
            state.check_frame(a, 1, host_now()),
            Verdict::Drop { .. }
        ));
        assert_eq!(kind(&state), Some(HoldKind::LookupFailed));
        assert!(state.hides_process(50));
        state.check_frame(a, 1, host_now());
        assert_eq!(
            state.hold().map(|h| (h.kind, h.bundle_id)),
            Some((HoldKind::Launching, Some("com.foo.sim".to_string())))
        );
    }

    #[test]
    fn a_failed_inner_read_under_a_listed_outer_app_still_targets_it() {
        let sys = nested_sys();
        sys.bundles.lock().unwrap().insert(
            "/Applications/Foo.app/Contents/Developer/Sim.app".into(),
            [None].into(),
        );
        let state = ExclusionState::new(Arc::new(sys));
        state.set_excluded(["com.foo".to_string()]);
        assert_eq!(
            state.target_for(&[], &[(50, "")], Instant::now()).listed,
            vec![0]
        );
    }

    #[test]
    fn a_settled_refresh_that_misses_a_nested_app_marks_it_not_listed() {
        let sys = Arc::new(nested_sys());
        *sys.owners.lock().unwrap() = vec![50];
        let state = Arc::new(ExclusionState::new(sys.clone()));
        state.set_excluded(["com.foo.sim".to_string()]);
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        assert_eq!(kind(&state), Some(HoldKind::Launching));
        state.after_refresh(true);
        assert_eq!(kind(&state), Some(HoldKind::NotListed));
    }

    #[test]
    fn an_unlisted_nested_app_inside_an_unlisted_outer_app_passes() {
        let state = ExclusionState::new(Arc::new(nested_sys()));
        state.set_excluded(["com.foo".to_string()]);
        assert!(!state.hides_process(51));
        assert!(
            state
                .target_for(&[], &[(51, "")], Instant::now())
                .listed
                .is_empty()
        );
    }

    #[test]
    fn a_pause_clears_the_exclusion_hold() {
        let (state, _sys, _rx) = held_with(Duration::from_secs(60));
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        assert_eq!(kind(&state), Some(HoldKind::Launching));
        state.retire_all(&[a]);
        state.on_capture_stopped();
        assert_eq!(state.hold(), None);
        state.set_settings_unreadable(true);
        state.on_capture_stopped();
        assert_eq!(kind(&state), Some(HoldKind::SettingsUnreadable));
    }

    #[test]
    fn the_checker_reads_no_windows_while_no_stream_runs() {
        let (state, sys, _rx) = held();
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        assert!(
            wait_for(|| sys.reads.load(Ordering::SeqCst) >= 2),
            "rechecks run"
        );
        state.retire_all(&[a]);
        state.on_capture_stopped();
        std::thread::sleep(Duration::from_millis(50));
        let reads = sys.reads.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(sys.reads.load(Ordering::SeqCst), reads);
    }

    #[test]
    fn a_hold_starts_at_its_frame_time() {
        let (state, _sys, _rx) = held_with(Duration::from_secs(60));
        let a = stream_on(&state, 1, 3);
        let at = FrameTime {
            wall_ms: 1_357,
            uptime: Instant::now(),
        };
        state.check_frame_at(a, 1, None, at);
        assert_eq!(state.hold().unwrap().since_ms, 1_357);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_park_checker_gives_check_slow() {
        let (state, sys, _rx) = held_with(Duration::from_secs(60));
        let a = stream_on(&state, 1, 3);
        state.debug_park_checker();
        assert_eq!(
            state.check_frame(a, 1, host_now()),
            Verdict::Drop {
                kind: HoldKind::CheckSlow,
                bundle_id: None,
            }
        );
        assert_eq!(sys.reads.load(Ordering::SeqCst), 0);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_hide_from_lookup_gives_not_listed() {
        let (state, _sys, _rx) = held_with(Duration::from_secs(60));
        state.debug_hide_from_lookup();
        let t = state.target_for(&[], &[(10, "")], Instant::now());
        assert!(t.listed.is_empty() && t.set.is_empty());
        let a = stream_on(&state, 1, 3);
        state.check_frame(a, 1, host_now());
        assert_eq!(kind(&state), Some(HoldKind::Launching));
        state.after_refresh(true);
        assert_eq!(kind(&state), Some(HoldKind::NotListed));
    }
}
