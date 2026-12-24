//! Runs OCR on stored screenshots that never got it (CHR-214).
//!
//! A row is pending while `Storage::pending_ocr` returns it, so a restart
//! resumes with nothing extra stored.

use std::collections::HashSet;
use std::sync::Arc;

use chronicle_storage::{MAX_OCR_ATTEMPTS, PendingOcr, Storage};

use crate::ocr_worker::OcrClient;
use crate::pipeline::sinks::LiveOcr;
use crate::pipeline::{OcrOutcome, record_ocr};

/// Rows read per query.
const BATCH: u32 = 32;
/// Failures in a row that end a pass.
const MAX_FAILURES_IN_A_ROW: u32 = 3;
/// Rows given up in one pass that are worth a warning. The screenshots folder
/// may have been moved.
const MANY_GIVEN_UP: usize = 10;

/// The task that runs OCR on pending rows. It has its own OCR child, so an
/// image that hangs here can't hold up live OCR.
pub(crate) struct OcrBackfill {
    storage: Arc<Storage>,
    ocr: OcrClient,
    live: Arc<LiveOcr>,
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
        if self.gave_up >= MANY_GIVEN_UP {
            log::warn!(
                "OCR backfill gave up {} screenshots whose image files are missing",
                self.gave_up
            );
        }
    }
}

impl OcrBackfill {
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
                        log::warn!("OCR backfill could not list pending screenshots: {e}");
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

    /// Runs OCR on one row and records the outcome. `None` means that the row
    /// is no longer pending at `attempts`.
    async fn try_row(&mut self, row: &PendingOcr, attempts: u32) -> Option<OcrOutcome> {
        if !self
            .storage
            .media_manager()
            .is_screenshot_path(&row.image_path)
        {
            return Some(OcrOutcome::Skipped);
        }
        loop {
            self.ocr.ready().await;
            // Before the row check, so a live job for this row has recorded its
            // outcome by then.
            self.live.idle().await;
            match self
                .storage
                .needs_ocr(row.id, &row.image_path, attempts)
                .await
            {
                Ok(true) => {}
                Ok(false) => return None,
                Err(e) => {
                    log::warn!("OCR backfill could not check screenshot {}: {e}", row.id);
                    return Some(OcrOutcome::Stop);
                }
            }
            // Checked last. A live job that arrives later overlaps this image.
            if self.live.is_idle() {
                break;
            }
        }
        let result = self.ocr.extract(&row.image_path).await;
        Some(record_ocr(&self.storage, row.id, &row.image_path, result).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use chronicle_storage::StorageConfig;
    use tokio::sync::mpsc;

    use crate::ocr_worker;
    use crate::pipeline::ocr_loop;
    use crate::pipeline::sinks::{OcrJob, OcrSink, TokioOcrSink};
    use crate::pipeline::tests::{insert_test_screenshot, ocr_state, store_image, temp_storage};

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
            live: Arc::new(live),
        }
    }

    /// Stores one image per item, oldest first. Returns the row ids.
    async fn store_all(storage: &Storage, contents: &[&[u8]]) -> Vec<i64> {
        let mut rows = Vec::new();
        for (i, bytes) in contents.iter().enumerate() {
            let (row, _) = store_image(storage, 1_700_000_000_000 + i as i64, bytes).await;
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
        store_all(&storage, &[b"bad", b"bad"]).await;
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
        store_all(&storage, &[b"bad", b"bad"]).await;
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
}
