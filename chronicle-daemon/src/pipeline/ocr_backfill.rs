//! Runs OCR on stored screenshots that never got it (CHR-214).
//!
//! A row is pending while `Storage::pending_ocr` returns it, so a restart
//! resumes with nothing extra stored.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chronicle_ipc::CancellationToken;
use chronicle_storage::{MAX_OCR_ATTEMPTS, PendingOcr, Storage};

use crate::ocr_worker::OcrClient;
use crate::pipeline::sinks::LiveOcr;
use crate::pipeline::{OcrLogs, OcrOutcome, record_ocr};

/// Rows read per query.
const BATCH: u32 = 32;
/// Failures in a row that end a pass.
const MAX_FAILURES_IN_A_ROW: u32 = 3;
/// How often to read the power source again, on battery or in a wait for live
/// OCR.
const POWER_RECHECK: Duration = Duration::from_secs(60);
/// Rows given up in one pass that are worth a warning. The screenshots folder
/// may have been moved.
const MANY_GIVEN_UP: usize = 10;

const FIRST_PASS_WAIT: Duration = Duration::from_secs(600);
const MAX_PASS_WAIT: Duration = Duration::from_secs(3600);

/// The wait after a pass, when the last `failing_passes` passes failed.
fn pass_wait(failing_passes: u32) -> Duration {
    FIRST_PASS_WAIT
        .saturating_mul(2u32.saturating_pow(failing_passes.saturating_sub(1)))
        .min(MAX_PASS_WAIT)
}

/// The daemon's binary, as it was on disk when this was made.
struct Exe {
    path: PathBuf,
    id: Option<(u64, u64, u64, i64, i64)>,
}

impl Exe {
    fn at(path: PathBuf) -> Self {
        let id = Self::id(&path);
        Self { path, id }
    }

    fn id(path: &Path) -> Option<(u64, u64, u64, i64, i64)> {
        let file = std::fs::metadata(path).ok()?;
        Some((
            file.dev(),
            file.ino(),
            file.size(),
            file.mtime(),
            file.mtime_nsec(),
        ))
    }

    /// Stays true once the file has changed or could not be read.
    fn has_changed(&mut self) -> bool {
        if Self::id(&self.path) != self.id {
            self.id = None;
        }
        self.id.is_none()
    }
}

/// The task that runs OCR on pending rows. It has its own OCR child, so an
/// image that hangs here can't hold up live OCR.
pub(crate) struct OcrBackfill {
    storage: Arc<Storage>,
    ocr: OcrClient,
    exe: Exe,
    live: Arc<LiveOcr>,
    on_external_power: Box<dyn Fn() -> bool + Send>,
    power_recheck: Duration,
    logs: OcrLogs,
}

/// What one pass did.
#[derive(Debug, Default, PartialEq, Eq)]
struct PassReport {
    completed: usize,
    failed: usize,
    gave_up: usize,
    /// Rows skipped because their path is outside the screenshots folder.
    outside: usize,
    /// It ended before it ran out of rows.
    stopped: bool,
}

impl PassReport {
    fn log(&self) {
        if *self != Self::default() {
            #[expect(clippy::disallowed_macros, reason = "once per pass")]
            {
                log::info!(
                    "OCR backfill pass: {} completed, {} failed, {} given up, \
                     {} outside the screenshots folder, ended early: {}",
                    self.completed,
                    self.failed,
                    self.gave_up,
                    self.outside,
                    self.stopped
                );
            }
        }
        if self.gave_up >= MANY_GIVEN_UP {
            #[expect(clippy::disallowed_macros, reason = "once per pass")]
            {
                log::warn!(
                    "OCR backfill gave up {} screenshots whose image files are missing",
                    self.gave_up
                );
            }
        }
    }

    /// Passes in a row that failed, this one included. `before` is the count
    /// before it. A completed image resets it, even in a pass that ended early.
    fn failing_passes(&self, before: u32) -> u32 {
        if self.completed > 0 {
            0
        } else if self.failed > 0 || self.stopped {
            before.saturating_add(1)
        } else {
            before
        }
    }
}

impl OcrBackfill {
    pub(crate) fn new(storage: Arc<Storage>, live: Arc<LiveOcr>) -> Self {
        Self {
            storage,
            ocr: OcrClient::always_held_down(),
            exe: Exe::at(std::env::current_exe().unwrap_or_default()),
            live,
            on_external_power: Box::new(crate::power::on_external_power),
            power_recheck: POWER_RECHECK,
            logs: OcrLogs::default(),
        }
    }

    /// Runs passes until `cancel` fires. The first starts at once. Returning
    /// drops the OCR call in progress and the client, which kills the child.
    pub(crate) async fn run(mut self, cancel: CancellationToken) {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            _ = self.passes() => {}
        }
        #[expect(clippy::disallowed_macros, reason = "once per task end")]
        {
            log::info!("OCR backfill exiting");
        }
    }

    async fn passes(&mut self) {
        let mut failing_passes = 0;
        loop {
            failing_passes = self.pass().await.failing_passes(failing_passes);
            tokio::time::sleep(pass_wait(failing_passes)).await;
        }
    }

    /// One walk over the pending rows, then ends the child.
    async fn pass(&mut self) -> PassReport {
        let mut report = PassReport::default();
        self.walk(&mut report).await;
        self.ocr.end().await;
        report.log();
        report
    }

    /// Fewest attempts first, then newest first. Tries each row at most once.
    async fn walk(&mut self, report: &mut PassReport) {
        let mut failed = HashSet::new();
        let mut failures_in_a_row = 0;
        for attempts in 0..MAX_OCR_ATTEMPTS {
            let mut below_id = i64::MAX;
            loop {
                let rows = match self.storage.pending_ocr(attempts, below_id, BATCH).await {
                    Ok(rows) => rows,
                    Err(e) => {
                        #[expect(
                            clippy::disallowed_macros,
                            reason = "ends the pass, once per pass"
                        )]
                        {
                            log::warn!("OCR backfill could not list pending screenshots: {e}");
                        }
                        report.stopped = true;
                        return;
                    }
                };
                let Some(last) = rows.last() else { break };
                below_id = last.id;
                for row in rows {
                    // It failed at a lower count in this pass.
                    if failed.contains(&row.id) {
                        continue;
                    }
                    match self.try_row(&row, attempts).await {
                        None => {}
                        Some(OcrOutcome::Completed) => {
                            report.completed += 1;
                            failures_in_a_row = 0;
                        }
                        Some(OcrOutcome::Failed) => {
                            report.failed += 1;
                            failed.insert(row.id);
                            failures_in_a_row += 1;
                            if failures_in_a_row == MAX_FAILURES_IN_A_ROW {
                                report.stopped = true;
                                return;
                            }
                        }
                        Some(OcrOutcome::GaveUp) => report.gave_up += 1,
                        Some(OcrOutcome::Skipped) => report.outside += 1,
                        Some(OcrOutcome::Stop) => {
                            report.stopped = true;
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Returns once the Mac is on external power. Ends the child before it
    /// waits.
    async fn external_power(&mut self) {
        if (self.on_external_power)() {
            return;
        }
        #[expect(clippy::disallowed_macros, reason = "once per power change")]
        {
            log::info!("OCR backfill is paused until external power is back");
        }
        self.ocr.end().await;
        while !(self.on_external_power)() {
            tokio::time::sleep(self.power_recheck).await;
        }
        #[expect(clippy::disallowed_macros, reason = "once per power change")]
        {
            log::info!("OCR backfill resumes on external power");
        }
    }

    /// Runs OCR on one row and records the outcome. `None` means that the row
    /// is no longer pending at `attempts`.
    async fn try_row(&mut self, row: &PendingOcr, attempts: u32) -> Option<OcrOutcome> {
        if !self
            .storage
            .media_manager()
            .is_screenshot_path(&row.ocr_path)
        {
            return Some(OcrOutcome::Skipped);
        }
        loop {
            self.ocr.ready().await;
            self.external_power().await;
            // Before the row check, so a live job for this row has recorded its
            // outcome by then.
            if tokio::time::timeout(self.power_recheck, self.live.idle())
                .await
                .is_err()
            {
                // A long wait checks the power source again.
                continue;
            }
            match self
                .storage
                .needs_ocr(row.id, &row.ocr_path, attempts)
                .await
            {
                Ok(true) => {}
                Ok(false) => return None,
                Err(e) => {
                    #[expect(clippy::disallowed_macros, reason = "ends the pass, once per pass")]
                    {
                        log::warn!("OCR backfill could not check screenshot {}: {e}", row.id);
                    }
                    return Some(OcrOutcome::Stop);
                }
            }
            // Checked last. A live job that arrives later overlaps this image.
            if (self.on_external_power)() && self.live.is_idle() {
                break;
            }
        }
        // A child of another build could write over the model cache that the
        // live worker is using (ADR-023).
        if self.exe.has_changed() {
            #[expect(clippy::disallowed_macros, reason = "ends the pass, once per pass")]
            {
                log::warn!(
                    "OCR backfill is off until the daemon restarts: \
                     its binary has changed or can't be read"
                );
            }
            return Some(OcrOutcome::Stop);
        }
        let result = self.ocr.extract(&row.ocr_path).await;
        Some(record_ocr(&self.storage, &self.logs, row.id, &row.ocr_path, result).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use chronicle_storage::StorageConfig;
    use tokio::sync::mpsc;

    use crate::ocr_worker;
    use crate::pipeline::ocr_loop;
    use crate::pipeline::sinks::{OcrJob, OcrSink, TokioOcrSink};
    use crate::pipeline::tests::{
        insert_test_screenshot, ocr_state, store_image, store_video, temp_storage,
    };

    const LONG: Duration = Duration::from_secs(600);

    /// Answers each image with `saw <bytes>`. Bytes that hold `bad` get an
    /// error, and bytes that hold `hang` get no reply.
    const SCRIPT: &str = r#"
while read -r len; do
    data=$(dd bs=1 count="$len" 2>/dev/null)
    case "$data" in
        *hang*) exec sleep 600 ;;
        *bad*) printf '{"error":"bad image"}\n' ;;
        *) printf '{"text":"saw %s"}\n' "$data" ;;
    esac
done"#;

    /// `SCRIPT`, with each worker adding its pid to `pids` first.
    fn with_pids(pids: &Path) -> String {
        format!("echo $$ >> '{}'\n{SCRIPT}", pids.display())
    }

    fn read_pids(pids: &Path) -> Vec<i32> {
        std::fs::read_to_string(pids)
            .unwrap_or_default()
            .lines()
            .map(|line| line.parse().unwrap())
            .collect()
    }

    fn is_running(pid: i32) -> bool {
        // SAFETY: signal 0 sends nothing.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(30), "{what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A backfill whose worker runs `script`, with live OCR idle.
    fn backfill(storage: &Arc<Storage>, script: &str) -> OcrBackfill {
        let live = LiveOcr::new();
        live.finish();
        OcrBackfill {
            storage: Arc::clone(storage),
            ocr: ocr_worker::scripted(script, LONG, LONG),
            exe: Exe::at(std::env::current_exe().unwrap()),
            live: Arc::new(live),
            on_external_power: Box::new(|| true),
            power_recheck: POWER_RECHECK,
            logs: OcrLogs::default(),
        }
    }

    /// Stores one image per item, oldest first. Returns the row ids.
    async fn store_all(storage: &Storage, contents: &[&[u8]]) -> Vec<i64> {
        store_all_from(storage, 1_700_000_000_000, contents).await
    }

    /// Like `store_all`, from `start`. Each call needs its own times, since a
    /// path is refused while its file exists.
    async fn store_all_from(storage: &Storage, start: i64, contents: &[&[u8]]) -> Vec<i64> {
        let mut rows = Vec::new();
        for (i, bytes) in contents.iter().enumerate() {
            let (row, _) = store_image(storage, start + i as i64, bytes).await;
            rows.push(row);
        }
        rows
    }

    /// Queries on the screenshots table fail while it has another name.
    fn rename_table(storage: &Storage, from: &str, to: &str) {
        rusqlite::Connection::open(storage.base_dir().join("chronicle.db"))
            .unwrap()
            .execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
            .unwrap();
    }

    fn attempts(storage: &Storage, rows: &[i64]) -> Vec<i64> {
        rows.iter().map(|&row| ocr_state(storage, row).2).collect()
    }

    #[tokio::test]
    async fn a_pass_makes_text_searchable_and_ends_its_child() {
        let (storage, dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"zebra", b"walrus"]).await;
        let pids = dir.path().join("pids");
        assert!(
            storage
                .search("zebra", chronicle_storage::SearchFilter::ScreenOnly, 10, 0)
                .await
                .unwrap()
                .is_empty()
        );

        // Kept until the end, because dropping it would kill the child too.
        let mut backfill = backfill(&storage, &with_pids(&pids));
        let report = backfill.pass().await;

        assert_eq!(
            report,
            PassReport {
                completed: 2,
                ..PassReport::default()
            }
        );
        assert_eq!(
            ocr_state(&storage, rows[0]),
            (true, Some("saw zebra".into()), 0)
        );
        let found = storage
            .search("zebra", chronicle_storage::SearchFilter::ScreenOnly, 10, 0)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        let pids = read_pids(&pids);
        assert_eq!(pids.len(), 1, "one child for the whole pass");
        assert!(!is_running(pids[0]));
        drop(backfill);
    }

    #[tokio::test]
    async fn the_backfill_never_runs_at_normal_priority() {
        let (storage, _dir) = temp_storage().await;
        let backfill = OcrBackfill::new(storage, Arc::new(LiveOcr::new()));
        assert!(backfill.ocr.is_never_plain());
    }

    #[tokio::test]
    async fn a_pass_with_no_rows_launches_no_child() {
        let (storage, dir) = temp_storage().await;
        let pids = dir.path().join("pids");
        let report = backfill(&storage, &with_pids(&pids)).pass().await;
        assert_eq!(report, PassReport::default());
        assert!(!pids.exists());
    }

    #[tokio::test]
    async fn no_image_starts_until_live_ocr_is_idle() {
        let (storage, dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"a"]).await;
        let pids = dir.path().join("pids");
        let live = Arc::new(LiveOcr::new());
        let mut backfill = OcrBackfill {
            live: Arc::clone(&live),
            ..backfill(&storage, &with_pids(&pids))
        };
        let pass = tokio::spawn(async move { backfill.pass().await });

        wait_for("it never waited", || live.has_waiter()).await;
        assert!(!pids.exists(), "the live loop has not started");

        // A queued job that no loop has seen.
        let (tx, _queue) = mpsc::channel(1);
        let sink = TokioOcrSink::new(tx, Arc::clone(&live));
        sink.try_enqueue(OcrJob {
            row_id: 99,
            image_path: PathBuf::from("/a.heif"),
        });
        live.finish(); // the loop's own count
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!pids.exists(), "a job is queued");

        live.finish();
        assert_eq!(pass.await.unwrap().completed, 1);
        assert!(ocr_state(&storage, rows[0]).0);
    }

    #[tokio::test]
    async fn a_row_that_live_ocr_finishes_first_is_not_run() {
        let (storage, dir) = temp_storage().await;
        let (row, path) = store_image(&storage, 1, b"a").await;
        let pids = dir.path().join("pids");
        let live = Arc::new(LiveOcr::new());
        let mut backfill = OcrBackfill {
            live: Arc::clone(&live),
            ..backfill(&storage, &with_pids(&pids))
        };
        let pass = tokio::spawn(async move { backfill.pass().await });
        wait_for("it never waited", || live.has_waiter()).await;

        storage
            .complete_ocr(row, &path, "live".into())
            .await
            .unwrap();
        live.finish();

        assert_eq!(pass.await.unwrap(), PassReport::default());
        assert!(!pids.exists());
    }

    #[tokio::test]
    async fn a_row_that_fails_live_meanwhile_goes_after_rows_with_fewer_attempts() {
        let (storage, dir) = temp_storage().await;
        store_all(&storage, &[b"older"]).await;
        let (newer, path) = store_image(&storage, 1_800_000_000_000, b"newer").await;
        let order = dir.path().join("order");
        let script = SCRIPT.replace(
            "    case",
            &format!("    echo \"$data\" >> '{}'\n    case", order.display()),
        );
        let live = Arc::new(LiveOcr::new());
        let mut backfill = OcrBackfill {
            live: Arc::clone(&live),
            ..backfill(&storage, &script)
        };
        let pass = tokio::spawn(async move { backfill.pass().await });
        wait_for("it never waited", || live.has_waiter()).await;

        storage.record_failed_ocr(newer, &path).await.unwrap();
        live.finish();

        assert_eq!(pass.await.unwrap().completed, 2);
        assert_eq!(std::fs::read_to_string(&order).unwrap(), "older\nnewer\n");
    }

    #[tokio::test]
    async fn a_hung_backfill_image_does_not_stop_a_live_job() {
        let (storage, dir) = temp_storage().await;
        let hung = store_all(&storage, &[b"hang"]).await;
        let pids = dir.path().join("pids");
        let live = Arc::new(LiveOcr::new());
        let (tx, ocr_rx) = mpsc::channel(1);
        let sink = TokioOcrSink::new(tx, Arc::clone(&live));
        let looping = tokio::spawn(ocr_loop(
            storage.clone(),
            ocr_rx,
            ocr_worker::scripted(SCRIPT, LONG, LONG),
            Arc::clone(&live),
        ));
        let mut backfill = OcrBackfill {
            live,
            ..backfill(&storage, &with_pids(&pids))
        };
        let pass = tokio::spawn(async move { backfill.pass().await });
        wait_for("the backfill worker never started", || pids.exists()).await;

        let (row_id, image_path) = store_image(&storage, 1_800_000_000_000, b"live").await;
        sink.try_enqueue(OcrJob { row_id, image_path });
        wait_for("the live job never finished", || {
            ocr_state(&storage, row_id) == (true, Some("saw live".into()), 0)
        })
        .await;

        assert!(!pass.is_finished(), "the backfill image is still hung");
        assert_eq!(ocr_state(&storage, hung[0]), (false, None, 0));
        pass.abort();
        looping.abort();
    }

    #[tokio::test]
    async fn a_live_job_lets_the_running_image_finish_and_holds_the_next() {
        let (storage, dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"older", b"newer"]).await;
        let (order, go) = (dir.path().join("order"), dir.path().join("go"));
        let script = SCRIPT.replace(
            "    case",
            &format!(
                "    echo \"$data\" >> '{}'\n    while [ ! -e '{}' ]; do sleep 0.02; done\n    case",
                order.display(),
                go.display()
            ),
        );
        let started = || std::fs::read_to_string(&order).unwrap_or_default();
        let live = Arc::new(LiveOcr::new());
        live.finish();
        let mut backfill = OcrBackfill {
            live: Arc::clone(&live),
            ..backfill(&storage, &script)
        };
        let pass = tokio::spawn(async move { backfill.pass().await });
        wait_for("the first image never started", || started() == "newer\n").await;

        let (tx, _queue) = mpsc::channel(1);
        let sink = TokioOcrSink::new(tx, Arc::clone(&live));
        sink.try_enqueue(OcrJob {
            row_id: 99,
            image_path: PathBuf::from("/a.heif"),
        });
        std::fs::write(&go, b"").unwrap();
        wait_for("the running image never finished", || {
            ocr_state(&storage, rows[1]) == (true, Some("saw newer".into()), 0)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(started(), "newer\n", "the next image waits for live OCR");
        assert_eq!(ocr_state(&storage, rows[0]), (false, None, 0));

        live.finish();
        assert_eq!(pass.await.unwrap().completed, 2);
    }

    #[tokio::test]
    async fn three_failures_in_a_row_end_the_pass() {
        let (storage, _dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"bad" as &[u8]; 10]).await;
        let report = backfill(&storage, SCRIPT).pass().await;
        assert_eq!(
            report,
            PassReport {
                failed: 3,
                stopped: true,
                ..PassReport::default()
            }
        );
        assert_eq!(attempts(&storage, &rows), [0, 0, 0, 0, 0, 0, 0, 1, 1, 1]);
    }

    #[tokio::test]
    async fn a_completed_image_ends_a_run_of_failures() {
        let (storage, _dir) = temp_storage().await;
        let contents: [&[u8]; 6] = [b"a", b"bad", b"bad", b"b", b"bad", b"bad"];
        let rows = store_all(&storage, &contents).await;
        let report = backfill(&storage, SCRIPT).pass().await;
        assert_eq!((report.completed, report.failed), (2, 4));
        assert!(!report.stopped);
        assert_eq!(
            attempts(&storage, &rows),
            [0, 1, 1, 0, 1, 1],
            "a row that failed is not tried again in the same pass"
        );
    }

    #[tokio::test]
    async fn a_run_of_failures_spans_attempt_counts() {
        let (storage, _dir) = temp_storage().await;
        let mut rows = Vec::new();
        for (i, (bytes, tries)) in [(b"a" as &[u8], 2), (b"bad", 2), (b"bad", 1), (b"bad", 0)]
            .into_iter()
            .enumerate()
        {
            let (row, path) = store_image(&storage, 1_700_000_000_000 + i as i64, bytes).await;
            for _ in 0..tries {
                storage.record_failed_ocr(row, &path).await.unwrap();
            }
            rows.push(row);
        }
        let report = backfill(&storage, SCRIPT).pass().await;
        assert_eq!(
            (report.completed, report.failed, report.stopped),
            (0, 3, true)
        );
        assert_eq!(attempts(&storage, &rows), [2, 3, 2, 1]);
    }

    #[tokio::test]
    async fn a_row_no_longer_pending_does_not_end_a_run_of_failures() {
        let (storage, _dir) = temp_storage().await;
        let old = store_all(&storage, &[b"a", b"bad"]).await;
        let (done, path) = store_image(&storage, 1_800_000_000_000, b"b").await;
        store_all_from(&storage, 1_900_000_000_000, &[b"bad", b"bad"]).await;
        let live = Arc::new(LiveOcr::new());
        let mut backfill = OcrBackfill {
            live: Arc::clone(&live),
            ..backfill(&storage, SCRIPT)
        };
        let pass = tokio::spawn(async move { backfill.pass().await });
        wait_for("it never waited", || live.has_waiter()).await;
        storage
            .complete_ocr(done, &path, "live".into())
            .await
            .unwrap();
        live.finish();
        let report = pass.await.unwrap();
        assert_eq!(
            (report.completed, report.failed, report.stopped),
            (0, 3, true)
        );
        assert_eq!(ocr_state(&storage, old[0]), (false, None, 0));
    }

    #[tokio::test]
    async fn the_next_pass_starts_with_rows_that_have_not_failed() {
        let (storage, _dir) = temp_storage().await;
        // The newest image gives text first. A worker with no text would put the
        // next launch into the 30 s back-off.
        let contents: [&[u8]; 6] = [b"a", b"b", b"bad", b"bad", b"bad", b"c"];
        let rows = store_all(&storage, &contents).await;
        let mut backfill = backfill(&storage, SCRIPT);
        backfill.pass().await;
        assert_eq!(attempts(&storage, &rows), [0, 0, 1, 1, 1, 0]);
        assert!(!ocr_state(&storage, rows[1]).0);

        let report = backfill.pass().await;
        assert_eq!((report.completed, report.failed), (2, 3));
        assert_eq!(attempts(&storage, &rows), [0, 0, 2, 2, 2, 0]);
    }

    #[tokio::test]
    async fn a_pass_reads_past_its_first_batch() {
        let (storage, _dir) = temp_storage().await;
        store_all(&storage, &[b"a"]).await;
        // These stay pending, so a page that overlaps another counts one twice.
        for i in 0..BATCH + 1 {
            insert_test_screenshot(&storage, &format!("/outside/{i}.heif"), 1).await;
        }
        let report = backfill(&storage, SCRIPT).pass().await;
        assert_eq!(
            report,
            PassReport {
                completed: 1,
                outside: BATCH as usize + 1,
                ..PassReport::default()
            }
        );
    }

    #[tokio::test]
    async fn a_skipped_or_given_up_row_does_not_end_a_run_of_failures() {
        let (storage, _dir) = temp_storage().await;
        let old = store_all(&storage, &[b"a", b"bad"]).await;
        let (_, gone) = store_image(&storage, 1_800_000_000_000, b"b").await;
        std::fs::remove_file(gone).unwrap();
        insert_test_screenshot(&storage, "/outside.heif", 1).await;
        store_all_from(&storage, 1_900_000_000_000, &[b"bad", b"bad"]).await;
        let report = backfill(&storage, SCRIPT).pass().await;
        assert_eq!(
            report,
            PassReport {
                failed: 3,
                gave_up: 1,
                outside: 1,
                stopped: true,
                ..PassReport::default()
            }
        );
        assert_eq!(ocr_state(&storage, old[0]), (false, None, 0));
    }

    #[tokio::test]
    async fn a_missing_image_is_given_up_and_the_pass_goes_on() {
        let (storage, _dir) = temp_storage().await;
        let old = store_all(&storage, &[b"a"]).await;
        // 1 day later, so this image has a date folder of its own.
        let (gone, path) = store_image(&storage, 1_700_086_400_000, b"b").await;
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();

        let report = backfill(&storage, SCRIPT).pass().await;

        assert_eq!(
            report,
            PassReport {
                completed: 1,
                gave_up: 1,
                ..PassReport::default()
            }
        );
        assert_eq!(ocr_state(&storage, gone), (false, None, 3));
        assert!(ocr_state(&storage, old[0]).0);
    }

    #[tokio::test]
    async fn a_missing_screenshots_folder_ends_the_pass_and_changes_no_row() {
        let (storage, dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"a" as &[u8]; 10]).await;
        std::fs::remove_dir_all(dir.path().join("screenshots")).unwrap();
        let report = backfill(&storage, SCRIPT).pass().await;
        assert_eq!(
            report,
            PassReport {
                stopped: true,
                ..PassReport::default()
            }
        );
        assert_eq!(attempts(&storage, &rows), [0; 10]);
    }

    #[tokio::test]
    async fn a_row_outside_the_folder_is_skipped_even_if_its_file_exists() {
        let (storage, _dir) = temp_storage().await;
        let inside = store_all(&storage, &[b"a"]).await;
        let elsewhere = tempfile::NamedTempFile::new().unwrap();
        let path = elsewhere.path().to_str().unwrap();
        let outside = insert_test_screenshot(&storage, path, 1).await;
        let report = backfill(&storage, SCRIPT).pass().await;
        assert_eq!(
            report,
            PassReport {
                completed: 1,
                outside: 1,
                ..PassReport::default()
            }
        );
        assert_eq!(ocr_state(&storage, outside), (false, None, 0));
        assert!(ocr_state(&storage, inside[0]).0);
    }

    #[tokio::test]
    async fn rows_run_when_the_data_root_is_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real"), dir.path().join("link"));
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let config = StorageConfig {
            base_dir: link,
            pool_size: 2,
        };
        let storage = Arc::new(Storage::open(config).await.unwrap());
        store_all(&storage, &[b"a"]).await;
        assert_eq!(backfill(&storage, SCRIPT).pass().await.completed, 1);
    }

    #[tokio::test]
    async fn a_worker_that_does_not_launch_ends_the_pass() {
        let (storage, _dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"a", b"b"]).await;
        let mut backfill = OcrBackfill {
            ocr: ocr_worker::unlaunchable(),
            ..backfill(&storage, SCRIPT)
        };
        let report = backfill.pass().await;
        assert!(report.stopped);
        assert_eq!(attempts(&storage, &rows), [0, 0]);
    }

    #[tokio::test]
    async fn a_failed_write_ends_the_pass() {
        let (storage, dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"older", b"newer"]).await;
        rusqlite::Connection::open(dir.path().join("chronicle.db"))
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER no_write BEFORE UPDATE ON screenshots WHEN OLD.id = {}
                 BEGIN SELECT RAISE(ABORT, 'no write'); END",
                rows[1]
            ))
            .unwrap();
        let report = backfill(&storage, SCRIPT).pass().await;
        assert_eq!(
            report,
            PassReport {
                stopped: true,
                ..PassReport::default()
            }
        );
        for row in rows {
            assert_eq!(ocr_state(&storage, row), (false, None, 0));
        }
    }

    #[tokio::test]
    async fn a_failed_query_ends_the_pass() {
        let (storage, _dir) = temp_storage().await;
        rename_table(&storage, "screenshots", "moved");
        assert!(backfill(&storage, SCRIPT).pass().await.stopped);
    }

    fn report(completed: usize, failed: usize, stopped: bool) -> PassReport {
        PassReport {
            completed,
            failed,
            stopped,
            ..PassReport::default()
        }
    }

    #[test]
    fn the_wait_doubles_to_an_hour_and_a_completed_image_resets_it() {
        let mut failing_passes = 0;
        let mut wait_after = |report: PassReport| {
            failing_passes = report.failing_passes(failing_passes);
            pass_wait(failing_passes).as_secs() / 60
        };
        assert_eq!(wait_after(report(0, 0, false)), 10);
        for minutes in [10, 20, 40, 60, 60] {
            assert_eq!(wait_after(report(0, 3, true)), minutes);
        }
        assert_eq!(wait_after(report(1, 3, true)), 10);
        assert_eq!(wait_after(report(0, 1, false)), 10);
        assert_eq!(wait_after(report(0, 0, true)), 20, "an early end counts");
        let only_gave_up = PassReport {
            gave_up: 2,
            outside: 1,
            ..PassReport::default()
        };
        assert_eq!(wait_after(only_gave_up), 20, "the wait stays as it was");
        assert_eq!(wait_after(report(0, 0, false)), 20);
        assert_eq!(wait_after(report(0, 1, false)), 40);
        assert_eq!(pass_wait(u32::MAX), MAX_PASS_WAIT);
    }

    /// The task and its `launched` workers share one 1 s deadline.
    async fn assert_cancel_ends(
        task: tokio::task::JoinHandle<()>,
        cancel: &CancellationToken,
        pids: &Path,
        launched: usize,
    ) {
        assert!(!task.is_finished());
        let pids = read_pids(pids);
        assert_eq!(pids.len(), launched);
        cancel.cancel();
        let limit = tokio::time::Instant::now() + Duration::from_secs(1);
        tokio::time::timeout_at(limit, task)
            .await
            .expect("the task outlived the cancel")
            .unwrap();
        let gone = async {
            while pids.iter().any(|&pid| is_running(pid)) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout_at(limit, gone)
            .await
            .expect("a worker outlived the task");
    }

    #[tokio::test]
    async fn a_cancel_during_ocr_ends_the_task_and_costs_no_attempt() {
        let (storage, dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"a"]).await;
        let pids = dir.path().join("pids");
        // Adds its pid once it holds the image, and never replies.
        let script = format!(
            "read -r len; dd bs=1 count=\"$len\" >/dev/null 2>&1; echo $$ >> '{}'; exec sleep 600",
            pids.display()
        );
        let cancel = CancellationToken::new();
        let task = tokio::spawn(backfill(&storage, &script).run(cancel.clone()));
        wait_for("no worker took the image", || !read_pids(&pids).is_empty()).await;
        assert_cancel_ends(task, &cancel, &pids, 1).await;
        assert_eq!(ocr_state(&storage, rows[0]), (false, None, 0));
    }

    #[tokio::test]
    async fn a_cancel_during_the_image_read_ends_the_task() {
        use std::os::unix::fs::OpenOptionsExt;
        let (storage, dir) = temp_storage().await;
        let (_, stuck) = store_image(&storage, 1, b"").await;
        std::fs::remove_file(&stuck).unwrap();
        let fifo = std::ffi::CString::new(stuck.to_str().unwrap()).unwrap();
        // SAFETY: `fifo` is a valid C string for its call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        store_image(&storage, 2, b"a").await;
        let pids = dir.path().join("pids");
        let cancel = CancellationToken::new();
        let task = tokio::spawn(backfill(&storage, &with_pids(&pids)).run(cancel.clone()));
        // This open works only while a reader has the FIFO open. The read then
        // blocks until `writer` drops.
        let mut writer = None;
        wait_for("the read never started", || {
            writer = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&stuck)
                .ok();
            writer.is_some()
        })
        .await;
        assert_cancel_ends(task, &cancel, &pids, 1).await;
    }

    #[tokio::test]
    async fn a_cancel_while_live_ocr_is_busy_ends_the_task() {
        let (storage, dir) = temp_storage().await;
        store_all(&storage, &[b"a"]).await;
        let pids = dir.path().join("pids");
        let live = Arc::new(LiveOcr::new());
        let backfill = OcrBackfill {
            live: Arc::clone(&live),
            ..backfill(&storage, &with_pids(&pids))
        };
        let cancel = CancellationToken::new();
        let task = tokio::spawn(backfill.run(cancel.clone()));
        wait_for("it never waited", || live.has_waiter()).await;
        assert_cancel_ends(task, &cancel, &pids, 0).await;
    }

    #[tokio::test]
    async fn a_cancel_during_the_back_off_ends_the_task() {
        let (storage, dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"a", b"b"]).await;
        let pids = dir.path().join("pids");
        // Exits before any text, so the next launch waits 30 s.
        let script = format!(
            "echo $$ >> '{}'; read -r len; dd bs=1 count=\"$len\" >/dev/null 2>&1",
            pids.display()
        );
        let cancel = CancellationToken::new();
        let task = tokio::spawn(backfill(&storage, &script).run(cancel.clone()));
        wait_for("the first image never failed", || {
            ocr_state(&storage, rows[1]).2 == 1
        })
        .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_cancel_ends(task, &cancel, &pids, 1).await;
        assert_eq!(attempts(&storage, &rows), [0, 1]);
    }

    #[tokio::test]
    async fn a_cancel_while_the_child_is_being_ended_ends_the_task() {
        let (storage, dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"a"]).await;
        let pids = dir.path().join("pids");
        // Ignores end of file, so ending it takes 5 s.
        let script = format!(
            "echo $$ >> '{}'; read -r len; dd bs=1 count=\"$len\" >/dev/null 2>&1; printf '{{\"text\":\"t\"}}\\n'; exec sleep 600",
            pids.display()
        );
        let cancel = CancellationToken::new();
        let task = tokio::spawn(backfill(&storage, &script).run(cancel.clone()));
        wait_for("the image never ran", || ocr_state(&storage, rows[0]).0).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(is_running(read_pids(&pids)[0]));
        assert_cancel_ends(task, &cancel, &pids, 1).await;
    }

    #[tokio::test]
    async fn a_cancel_between_passes_ends_the_task() {
        let (storage, dir) = temp_storage().await;
        let pids = dir.path().join("pids");
        let cancel = CancellationToken::new();
        let task = tokio::spawn(backfill(&storage, &with_pids(&pids)).run(cancel.clone()));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_cancel_ends(task, &cancel, &pids, 0).await;
    }

    #[tokio::test]
    async fn a_binary_that_cannot_be_read_ends_each_pass_until_a_restart() {
        let (storage, dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"a"]).await;
        let pids = dir.path().join("pids");
        let (app, away) = (dir.path().join("app"), dir.path().join("away"));

        // Missing when the daemon starts.
        let mut never_read = OcrBackfill {
            exe: Exe::at(app.clone()),
            ..backfill(&storage, &with_pids(&pids))
        };
        assert_eq!(never_read.pass().await, report(0, 0, true));

        // Missing for one pass, and then the same file again.
        std::fs::write(&app, b"old").unwrap();
        let mut moved = OcrBackfill {
            exe: Exe::at(app.clone()),
            ..backfill(&storage, &with_pids(&pids))
        };
        std::fs::rename(&app, &away).unwrap();
        assert_eq!(moved.pass().await, report(0, 0, true));
        std::fs::rename(&away, &app).unwrap();
        assert_eq!(moved.pass().await, report(0, 0, true));

        assert!(!pids.exists(), "a child started");
        assert_eq!(ocr_state(&storage, rows[0]), (false, None, 0));
    }

    #[tokio::test]
    async fn an_app_update_ends_each_pass_and_changes_no_row() {
        let (storage, dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"a"]).await;
        let pids = dir.path().join("pids");
        let (app, update) = (dir.path().join("app"), dir.path().join("update"));
        std::fs::write(&app, b"old").unwrap();
        std::fs::write(&update, b"new").unwrap();
        let mut backfill = OcrBackfill {
            exe: Exe::at(app.clone()),
            ..backfill(&storage, &with_pids(&pids))
        };
        std::fs::rename(&update, &app).unwrap();
        assert_eq!(backfill.pass().await, report(0, 0, true));
        std::fs::remove_file(&app).unwrap();
        assert_eq!(backfill.pass().await, report(0, 0, true));
        assert!(!pids.exists(), "a child started from the new app");
        assert_eq!(ocr_state(&storage, rows[0]), (false, None, 0));
    }

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[tokio::test]
    async fn no_image_starts_on_battery_power() {
        let (storage, dir) = temp_storage().await;
        store_all(&storage, &[b"a"]).await;
        let pids = dir.path().join("pids");
        let plugged_in = Arc::new(AtomicBool::new(false));
        let checks = Arc::new(AtomicUsize::new(0));
        let (source, count) = (Arc::clone(&plugged_in), Arc::clone(&checks));
        let mut backfill = OcrBackfill {
            on_external_power: Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
                source.load(Ordering::SeqCst)
            }),
            power_recheck: Duration::from_millis(50),
            ..backfill(&storage, &with_pids(&pids))
        };
        let pass = tokio::spawn(async move { backfill.pass().await });

        wait_for("it never checked again", || {
            checks.load(Ordering::SeqCst) >= 4
        })
        .await;
        assert!(!pids.exists(), "a child started on battery power");

        plugged_in.store(true, Ordering::SeqCst);
        assert_eq!(pass.await.unwrap().completed, 1);
    }

    #[tokio::test]
    async fn power_lost_during_the_row_check_stops_the_image() {
        let (storage, _dir) = temp_storage().await;
        store_all(&storage, &[b"a"]).await;
        let checks = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&checks);
        let mut backfill = OcrBackfill {
            // Check 1 is before the row check, and check 2 is after it.
            on_external_power: Box::new(move || count.fetch_add(1, Ordering::SeqCst) != 1),
            ..backfill(&storage, SCRIPT)
        };
        assert_eq!(backfill.pass().await.completed, 1);
        assert_eq!(checks.load(Ordering::SeqCst), 4, "it checked both again");
    }

    #[tokio::test]
    async fn a_live_job_during_the_row_check_holds_the_image() {
        let (storage, dir) = temp_storage().await;
        store_all(&storage, &[b"a"]).await;
        let pids = dir.path().join("pids");
        let live = Arc::new(LiveOcr::new());
        live.finish();
        let (tx, _queue) = mpsc::channel(1);
        let sink = TokioOcrSink::new(tx, Arc::clone(&live));
        let checks = AtomicUsize::new(0);
        let mut backfill = OcrBackfill {
            live: Arc::clone(&live),
            // Check 2 is after the row check.
            on_external_power: Box::new(move || {
                if checks.fetch_add(1, Ordering::SeqCst) == 1 {
                    sink.try_enqueue(OcrJob {
                        row_id: 99,
                        image_path: PathBuf::from("/a.heif"),
                    });
                }
                true
            }),
            ..backfill(&storage, &with_pids(&pids))
        };
        let pass = tokio::spawn(async move { backfill.pass().await });

        wait_for("it never waited for the live job", || live.has_waiter()).await;
        assert!(!pids.exists(), "a child started during a live job");
        live.finish();
        assert_eq!(pass.await.unwrap().completed, 1);
    }

    #[tokio::test]
    async fn unplugging_ends_the_child_and_the_pass_resumes_later() {
        let (storage, dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"a", b"b"]).await;
        let pids = dir.path().join("pids");
        let replugged = Arc::new(AtomicBool::new(false));
        let (source, db, newest) = (Arc::clone(&replugged), Arc::clone(&storage), rows[1]);
        let mut backfill = OcrBackfill {
            // Unplugged once the first image is done.
            on_external_power: Box::new(move || {
                source.load(Ordering::SeqCst) || !ocr_state(&db, newest).0
            }),
            power_recheck: Duration::from_millis(50),
            ..backfill(&storage, &with_pids(&pids))
        };
        let pass = tokio::spawn(async move { backfill.pass().await });

        wait_for("the first child never ended", || {
            read_pids(&pids)
                .first()
                .is_some_and(|&pid| !is_running(pid))
        })
        .await;
        assert_eq!(ocr_state(&storage, rows[0]), (false, None, 0));
        assert_eq!(read_pids(&pids).len(), 1);

        replugged.store(true, Ordering::SeqCst);
        assert_eq!(pass.await.unwrap().completed, 2);
        assert_eq!(read_pids(&pids).len(), 2);
    }

    #[tokio::test]
    async fn unplugging_during_an_image_lets_it_finish_each_time() {
        let (storage, dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"c", b"b", b"a"]).await;
        let (pids, order) = (dir.path().join("pids"), dir.path().join("order"));
        // Each image waits for a file with its own name.
        let script = with_pids(&pids).replace(
            "    case",
            &format!(
                "    echo \"$data\" >> '{}'\n    while [ ! -e '{}'/go-\"$data\" ]; do sleep 0.02; done\n    case",
                order.display(),
                dir.path().display()
            ),
        );
        let started = || std::fs::read_to_string(&order).unwrap_or_default();
        let plugged_in = Arc::new(AtomicBool::new(true));
        let source = Arc::clone(&plugged_in);
        let mut backfill = OcrBackfill {
            on_external_power: Box::new(move || source.load(Ordering::SeqCst)),
            power_recheck: Duration::from_millis(50),
            ..backfill(&storage, &script)
        };
        let pass = tokio::spawn(async move { backfill.pass().await });

        for (image, row, order) in [("a", rows[2], "a\n"), ("b", rows[1], "a\nb\n")] {
            wait_for("the image never started", || started() == order).await;
            plugged_in.store(false, Ordering::SeqCst);
            std::fs::write(dir.path().join(format!("go-{image}")), b"").unwrap();
            wait_for("the child never ended", || {
                read_pids(&pids).last().is_some_and(|&pid| !is_running(pid))
            })
            .await;
            assert_eq!(
                ocr_state(&storage, row),
                (true, Some(format!("saw {image}")), 0)
            );
            assert_eq!(started(), order, "no image starts on battery power");
            plugged_in.store(true, Ordering::SeqCst);
        }

        std::fs::write(dir.path().join("go-c"), b"").unwrap();
        assert_eq!(pass.await.unwrap(), report(3, 0, false));
        assert_eq!(read_pids(&pids).len(), 3, "one child each time");
    }

    #[tokio::test]
    async fn unplugging_ends_the_child_during_a_long_live_wait() {
        let (storage, dir) = temp_storage().await;
        let rows = store_all(&storage, &[b"a", b"b"]).await;
        let pids = dir.path().join("pids");
        let live = Arc::new(LiveOcr::new());
        live.finish();
        let (tx, _queue) = mpsc::channel(1);
        let sink = TokioOcrSink::new(tx, Arc::clone(&live));
        let plugged_in = Arc::new(AtomicBool::new(true));
        let source = Arc::clone(&plugged_in);
        let checks = AtomicUsize::new(0);
        let mut backfill = OcrBackfill {
            live: Arc::clone(&live),
            // Check 3 is the second image's first.
            on_external_power: Box::new(move || {
                if checks.fetch_add(1, Ordering::SeqCst) == 2 {
                    sink.try_enqueue(OcrJob {
                        row_id: 99,
                        image_path: PathBuf::from("/a.heif"),
                    });
                }
                source.load(Ordering::SeqCst)
            }),
            power_recheck: Duration::from_millis(50),
            ..backfill(&storage, &with_pids(&pids))
        };
        let pass = tokio::spawn(async move { backfill.pass().await });

        wait_for("it never waited for the live job", || live.has_waiter()).await;
        plugged_in.store(false, Ordering::SeqCst);
        wait_for("the child never ended", || !is_running(read_pids(&pids)[0])).await;
        assert_eq!(ocr_state(&storage, rows[0]), (false, None, 0));

        plugged_in.store(true, Ordering::SeqCst);
        live.finish();
        assert_eq!(pass.await.unwrap().completed, 2);
    }

    #[tokio::test]
    async fn a_failed_row_check_ends_the_pass() {
        let (storage, _dir) = temp_storage().await;
        store_all(&storage, &[b"a", b"b"]).await;
        let (checks, db) = (AtomicUsize::new(0), Arc::clone(&storage));
        let mut backfill = OcrBackfill {
            // Only the first row's check fails.
            on_external_power: Box::new(move || {
                match checks.fetch_add(1, Ordering::SeqCst) {
                    0 => rename_table(&db, "screenshots", "moved"),
                    1 => rename_table(&db, "moved", "screenshots"),
                    _ => {}
                }
                true
            }),
            ..backfill(&storage, SCRIPT)
        };
        assert_eq!(backfill.pass().await, report(0, 0, true));
    }

    #[tokio::test]
    async fn a_cancel_on_battery_power_ends_the_task() {
        let (storage, dir) = temp_storage().await;
        store_all(&storage, &[b"a"]).await;
        let pids = dir.path().join("pids");
        let checks = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&checks);
        let backfill = OcrBackfill {
            on_external_power: Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
                false
            }),
            ..backfill(&storage, &with_pids(&pids))
        };
        let cancel = CancellationToken::new();
        let task = tokio::spawn(backfill.run(cancel.clone()));
        wait_for("it never waited", || checks.load(Ordering::SeqCst) >= 2).await;
        assert_cancel_ends(task, &cancel, &pids, 0).await;
    }

    #[tokio::test(start_paused = true)]
    async fn failing_passes_start_further_and_further_apart() {
        let (storage, dir) = temp_storage().await;
        store_all(&storage, &[b"a"]).await;
        std::fs::remove_dir_all(dir.path().join("screenshots")).unwrap();
        let checks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&checks);
        let start = tokio::time::Instant::now();
        let backfill = OcrBackfill {
            ocr: ocr_worker::unlaunchable().read_in_process(),
            on_external_power: Box::new(move || {
                log.lock().unwrap().push(start.elapsed().as_secs() / 60);
                true
            }),
            ..backfill(&storage, SCRIPT)
        };
        let task = tokio::spawn(backfill.run(CancellationToken::new()));
        tokio::time::sleep(Duration::from_secs(200 * 60)).await;
        task.abort();
        let mut minutes = checks.lock().unwrap().clone();
        minutes.dedup();
        assert_eq!(minutes, [0, 10, 30, 70, 130, 190]);
    }

    /// Business requirement B3 of CHR-309: the backfill reads the still, and
    /// never hands a skipped row to OCR.
    #[tokio::test]
    async fn a_video_is_read_through_its_still_and_its_skipped_rows_never() {
        let (storage, _dir) = temp_storage().await;
        let (rows, still, video) = store_video(&storage, 1_700_000_000_000, b"zebra").await;
        let report = backfill(&storage, SCRIPT).pass().await;
        assert_eq!(
            report,
            PassReport {
                completed: 1,
                ..PassReport::default()
            }
        );
        assert_eq!(
            ocr_state(&storage, rows[0]),
            (true, Some("saw zebra".into()), 0)
        );
        for &row in &rows[1..] {
            assert_eq!(
                ocr_state(&storage, row),
                (true, None, 0),
                "no attempt counted"
            );
        }
        assert!(!still.exists());
        assert!(video.exists());
    }

    /// Business requirement B12 of CHR-309: still rows and video rows side by
    /// side.
    #[tokio::test]
    async fn still_rows_and_a_video_are_read_side_by_side() {
        let (storage, _dir) = temp_storage().await;
        let (still_row, image) = store_image(&storage, 1_700_000_000_000, b"walrus").await;
        let (rows, still, video) = store_video(&storage, 1_700_000_001_000, b"zebra").await;
        let report = backfill(&storage, SCRIPT).pass().await;
        assert_eq!(report.completed, 2);
        assert_eq!(
            ocr_state(&storage, still_row),
            (true, Some("saw walrus".into()), 0)
        );
        assert_eq!(
            ocr_state(&storage, rows[0]),
            (true, Some("saw zebra".into()), 0)
        );
        for &row in &rows[1..] {
            assert_eq!(ocr_state(&storage, row), (true, None, 0));
        }
        assert!(image.exists(), "a still row keeps its image");
        assert!(!still.exists());
        assert!(video.exists());
    }
}
