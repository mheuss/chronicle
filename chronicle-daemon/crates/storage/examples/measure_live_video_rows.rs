//! Measures the screen queries on a made-up store the size of 30 days of live
//! video on two displays (CHR-315). It compares them with a store of 30 days of
//! stills at 2 s. That is the shape of a store today. The same code builds both.
//! Run it at background priority, with the path of a database to create:
//!
//!   taskpolicy -b cargo run --release -p chronicle-storage \
//!       --example measure_live_video_rows -- <folder>/chronicle.db [hours]
//!
//! `<folder>` must not exist. Its parent must be in the temporary directory or
//! under /private/tmp, and never in the app group container. The program makes
//! the folder, builds one store at a time in it, and deletes the folder at the
//! end. It also deletes the folder after an error, a panic, Ctrl-C or SIGTERM.
//! A signal stops the program at the next hour of building or the next timed
//! run. A second signal does nothing more, so a long step runs to its end. A
//! kill by any other signal leaves the folder. The program prints the folder's
//! path at the start.
//!
//! `hours` sets how many hours of capture are made up. It is 720 by default,
//! which is 30 days, and at most 720. A short run prints its build times, from
//! which to estimate a full one.
//!
//! Search, a 5-minute frames read and the pending OCR read are timed through
//! `Storage`. So is one retention batch. Its time runs from the stop signal's
//! call before the batch to its call after the commit. A batch picks 500 rows
//! and rounds up to whole files, so a video batch deletes about 1,200 rows and
//! a stills batch 500.
//!
//! Each measure is marked against N4, as amended on 2027-01-01. App-name and
//! window-title search have a 250 ms ceiling, and common-text search one of
//! 2.5 s. The other measures must stay within twice the stills store's p95. A
//! 720-hour run exits with an error when a measure misses. A shorter run is a
//! report only, and exits 0.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chronicle_storage::{
    APP_GROUP_ID, ClockReading, SearchFilter, SpanWrite, StopSignal, Storage, StorageConfig,
};
use rusqlite::{Connection, params};

type Fallible<T> = Result<T, Box<dyn std::error::Error>>;

const HOUR: i64 = 3_600_000;
const MINUTE: i64 = 60_000;
/// Made-up capture older than the 30-day period, for the retention batches.
const EXPIRED: i64 = 3 * HOUR;
const DISPLAYS: [&str; 2] = ["1", "2"];
/// The newest pictures of each display still wait for OCR.
const PENDING: i64 = 100;
/// A word in every picture with text.
const EVERYWHERE: &str = "harbor";
/// A word in about 1 of 2,000 pictures with text.
const RARE: &str = "zyzzyva";
const QUERIES: [&str; 4] = [RARE, EVERYWHERE, "App7", "window 123"];
const SEARCH_RUNS: usize = 20;
const FRAME_RUNS: usize = 50;
const PENDING_RUNS: usize = 50;
const BATCH_RUNS: usize = 20;

/// Set by Ctrl-C or SIGTERM. The build and the measure loops check it.
static STOP: AtomicBool = AtomicBool::new(false);

fn stop_check() -> Fallible<()> {
    if STOP.load(Ordering::Relaxed) {
        return Err("stopped by a signal".into());
    }
    Ok(())
}

/// How one made-up store is laid out.
struct Shape {
    name: &'static str,
    /// The time between two pictures of one display.
    interval: i64,
    /// The length of one video file, or 0 for a file per picture.
    file_ms: i64,
    /// One picture in this many has text.
    text_every: i64,
}

const STILLS: Shape = Shape {
    name: "stills at 2 s",
    interval: 2_000,
    file_ms: 0,
    text_every: 1,
};

const VIDEO: Shape = Shape {
    name: "video at 0.5 s",
    interval: 500,
    file_ms: 5 * MINUTE,
    text_every: 4,
};

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (self.0 >> 33) % n
    }
}

/// About 1 KB of text from 5,000 made-up words.
struct Words {
    random: Random,
    words: Vec<String>,
}

impl Words {
    fn new() -> Self {
        let mut random = Random(7);
        let words = (0..5_000)
            .map(|_| {
                let len = 3 + random.below(8);
                (0..len)
                    .map(|_| (b'a' + random.below(26) as u8) as char)
                    .collect()
            })
            .collect();
        Self { random, words }
    }

    fn text(&mut self) -> String {
        let mut text = String::from(EVERYWHERE);
        if self.random.below(2_000) == 0 {
            text.push(' ');
            text.push_str(RARE);
        }
        while text.len() < 1_000 {
            text.push(' ');
            let word = self.random.below(self.words.len() as u64) as usize;
            text.push_str(&self.words[word]);
        }
        text
    }
}

/// Deletes the folder when dropped. A panic drops it too, as the stack unwinds.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        match std::fs::remove_dir_all(&self.0) {
            Ok(()) => println!("deleted {}", self.0.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => println!("COULD NOT DELETE {}: {e}", self.0.display()),
        }
    }
}

/// The folder for the database at `db`, checked against the rules above.
fn folder_for(db: &Path) -> Fallible<PathBuf> {
    if db.file_name() != Some("chronicle.db".as_ref()) {
        return Err("the database path has to end in chronicle.db".into());
    }
    let folder = db.parent().ok_or("the database path has no folder")?;
    let name = folder.file_name().ok_or("the folder has no name")?;
    if folder.symlink_metadata().is_ok() {
        return Err(format!("{} exists; give a new folder", folder.display()).into());
    }
    let parent = std::fs::canonicalize(folder.parent().ok_or("the folder has no parent")?)?;
    let shown = parent.to_string_lossy();
    if shown.contains(APP_GROUP_ID) || shown.contains("Group Containers") {
        return Err("refusing a path in the app group container".into());
    }
    let allowed = [std::env::temp_dir(), PathBuf::from("/private/tmp")];
    let inside = allowed
        .iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .any(|root| parent.starts_with(root));
    if !inside {
        return Err("the folder has to be in the temporary directory or /private/tmp".into());
    }
    Ok(parent.join(name))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}

/// The 95th percentile of `times`, in ms.
fn p95(mut times: Vec<Duration>) -> f64 {
    times.sort();
    let at = (times.len() * 95).div_ceil(100).max(1) - 1;
    ms(times[at])
}

/// Writes `hours` of made-up capture for both displays from `start`. Returns
/// the number of rows.
fn build(db: &Path, shape: &Shape, start: i64, hours: i64) -> Fallible<i64> {
    let conn = Connection::open(db)?;
    conn.pragma_update(None, "synchronous", "OFF")?;
    conn.execute(
        "UPDATE config SET value = '0' WHERE key = 'spans_since'",
        [],
    )?;
    let mut words = Words::new();
    let per_display = hours * HOUR / shape.interval;
    let mut rows = 0;
    for hour in 0..hours {
        let tx = conn.unchecked_transaction()?;
        let mut shot = tx.prepare(
            "INSERT INTO screenshots (timestamp, display_id, app_name, window_title, image_path,
                 ocr_text, ocr_completed_at, media_offset_ms, ocr_still_path, ocr_skipped)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        let mut file = tx.prepare(
            "INSERT INTO video_files (path, display_id, opened_at, closed_at)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for n in hour * HOUR / shape.interval..(hour + 1) * HOUR / shape.interval {
            let at = start + n * shape.interval;
            for display in DISPLAYS {
                let app = format!("App{}", (at / (10 * MINUTE)) % 20);
                let title = format!("window {}", (at / MINUTE) % 400);
                let pending = n >= per_display - PENDING;
                let has_text = !pending && n % shape.text_every == 0;
                let text = has_text.then(|| words.text());
                let done = (!pending).then_some(at);
                let (path, offset, still, skipped) = if shape.file_ms == 0 {
                    (format!("/made-up/s/{at}_{display}.heif"), None, None, false)
                } else {
                    let file_start = at - (at - start) % shape.file_ms;
                    let path = format!("/made-up/v/{file_start}_{display}.mov");
                    if at == file_start {
                        let end = file_start + shape.file_ms;
                        file.execute(params![path, display, file_start, end])?;
                    }
                    let skipped = !pending && n % shape.text_every != 0;
                    // A row with text gets a still so it passes the insert
                    // check. The update below clears it, as complete_ocr would.
                    let still = if pending {
                        Some(format!("/made-up/still/{at}_{display}.heif"))
                    } else {
                        has_text.then(|| format!("/made-up/done/{at}_{display}.heif"))
                    };
                    (path, Some(at - file_start), still, skipped)
                };
                shot.execute(params![
                    at, display, app, title, path, text, done, offset, still, skipped
                ])?;
                rows += 1;
            }
        }
        drop((shot, file));
        tx.execute(
            "UPDATE screenshots SET ocr_still_path = NULL
             WHERE timestamp >= ?1 AND timestamp < ?2 AND ocr_still_path LIKE '/made-up/done/%'",
            params![start + hour * HOUR, start + (hour + 1) * HOUR],
        )?;
        tx.commit()?;
        stop_check()?;
        if (hour + 1) % 24 == 0 {
            println!("  {} of {hours} hours built", hour + 1);
        }
    }
    // Both shapes wrote their text differently, so merge the full-text index
    // before any search is timed.
    conn.execute(
        "INSERT INTO screenshots_fts(screenshots_fts) VALUES ('optimize')",
        [],
    )?;
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    Ok(rows)
}

/// What each measure is called, in the order `measure` returns them.
const NAMES: [&str; 7] = [
    "search zyzzyva (rare text)",
    "search harbor (all text)",
    "search App7 (app name)",
    "search window 123 (window title)",
    "5-minute frames read",
    "pending OCR read",
    "one retention batch",
];

/// The p95 of each measure on one store, in the order of `NAMES`.
async fn measure(folder: &Path, shape: &Shape, hours: i64) -> Fallible<Vec<f64>> {
    let storage = Storage::open(StorageConfig {
        base_dir: folder.to_path_buf(),
        pool_size: 4,
    })
    .await?;
    // Seed the clock before any row exists. Then old rows can't look like a
    // clock jump.
    let seed = now_ms();
    storage.seed_clock_state(reading(seed, seed)).await?;
    let db = folder.join("chronicle.db");
    let end = now_ms() - 30 * 24 * HOUR - EXPIRED + hours * HOUR;
    let start = end - hours * HOUR;

    let started = Instant::now();
    let rows = build(&db, shape, start, hours)?;
    let size = std::fs::metadata(&db)?.len();
    println!(
        "{}: {rows} rows in {:.0?}, database {:.2} GB",
        shape.name,
        started.elapsed(),
        size as f64 / 1e9
    );
    let spans = DISPLAYS
        .iter()
        .map(|d| SpanWrite {
            id: None,
            display_id: (*d).into(),
            start,
            end,
            reason: None,
        })
        .collect();
    storage.write_capture_spans(spans).await?;

    let mut out = Vec::new();
    for query in QUERIES {
        let mut times = Vec::new();
        for _ in 0..SEARCH_RUNS {
            stop_check()?;
            let t = Instant::now();
            storage.search(query, SearchFilter::All, 50, 0).await?;
            times.push(t.elapsed());
        }
        out.push(p95(times));
    }

    let mut random = Random(3);
    let mut times = Vec::new();
    for _ in 0..FRAME_RUNS {
        stop_check()?;
        let from = start + random.below((hours * HOUR - 5 * MINUTE) as u64) as i64;
        let t = Instant::now();
        let frames = storage
            .screen_frames("1".into(), from, from + 5 * MINUTE, 0, shape.interval)
            .await?;
        times.push(t.elapsed());
        if frames.frames.is_empty() {
            return Err("a frames read found no picture".into());
        }
    }
    out.push(p95(times));

    let mut times = Vec::new();
    for _ in 0..PENDING_RUNS {
        stop_check()?;
        let t = Instant::now();
        let pending = storage.pending_ocr(0, i64::MAX, 32).await?;
        times.push(t.elapsed());
        if pending.len() != 32 {
            return Err(format!("the pending read found {} rows", pending.len()).into());
        }
    }
    out.push(p95(times));

    out.push(batch_p95(&storage, seed).await?);
    drop(storage);
    empty(folder)?;
    Ok(out)
}

/// Removes everything in `folder`, and keeps the folder for the next store.
fn empty(folder: &Path) -> Fallible<()> {
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        if path.symlink_metadata()?.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// A reading whose wall and monotonic times have agreed since `seed`.
fn reading(seed: i64, wall: i64) -> ClockReading {
    ClockReading {
        wall_ms: wall,
        mono_ms: Some(wall - seed),
        boot: Some("measure".into()),
    }
}

/// The p95 of single retention batches, each timed from the stop signal's call
/// before it to its call after the commit. A full batch reaches that second
/// call with no pause in between.
async fn batch_p95(storage: &Storage, seed: i64) -> Fallible<f64> {
    let mut times = Vec::new();
    for _ in 0..BATCH_RUNS {
        stop_check()?;
        let calls: Arc<Mutex<Vec<Instant>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let stop: StopSignal = Arc::new(move || {
            let mut seen = seen.lock().unwrap();
            seen.push(Instant::now());
            seen.len() > 1
        });
        let stats = storage
            .run_cleanup_interruptible(stop, reading(seed, now_ms()))
            .await?;
        if stats.trusted_now_ms.is_none() || stats.screenshots_deleted < 500 {
            return Err(format!("a retention run was not one full batch: {stats:?}").into());
        }
        let calls = calls.lock().unwrap();
        times.push(calls[1] - calls[0]);
    }
    Ok(p95(times))
}

/// The outcome of one run against N4.
#[derive(Debug, PartialEq)]
enum Verdict {
    Pass,
    Fail,
    NotJudged,
}

/// N4's limit for one measure, as the 2027-01-01 amendment to the CHR-309
/// design sets it.
#[derive(Clone, Copy)]
enum Limit {
    /// At most this many times the stills p95.
    Ratio(f64),
    /// A video p95 under this many ms.
    Ceiling(f64),
}

/// The limit for each measure, in the order of `NAMES`.
const LIMITS: [Limit; 7] = [
    Limit::Ratio(2.0),
    Limit::Ceiling(2_500.0),
    Limit::Ceiling(250.0),
    Limit::Ceiling(250.0),
    Limit::Ratio(2.0),
    Limit::Ratio(2.0),
    Limit::Ratio(2.0),
];

/// N4 is stated at 30 days, so only a run of this many hours is judged.
const JUDGED_HOURS: i64 = 720;

/// One line per measure with its ratio and its mark against N4, and the
/// verdict. A run shorter than `JUDGED_HOURS` gets its marks but no verdict.
fn judge(hours: i64, stills: &[f64; 7], video: &[f64; 7]) -> (Vec<String>, Verdict) {
    let mut within = true;
    let mut lines = Vec::new();
    for (((name, limit), s), v) in NAMES.iter().zip(LIMITS).zip(stills).zip(video) {
        let ratio = v / s;
        let (ok, rule) = match limit {
            Limit::Ratio(most) => (ratio <= most, format!("limit {most}x")),
            Limit::Ceiling(under) => (*v < under, format!("ceiling {under} ms")),
        };
        within &= ok;
        let mark = if ok { "ok" } else { "MISSED" };
        lines.push(format!(
            "{name}: stills p95 {s:.1} ms, video p95 {v:.1} ms, {ratio:.2}x, {rule} {mark}"
        ));
    }
    let verdict = if hours < JUDGED_HOURS {
        lines.push("short run: not judged against N4".into());
        Verdict::NotJudged
    } else if within {
        Verdict::Pass
    } else {
        Verdict::Fail
    };
    (lines, verdict)
}

/// One p95 for each of the seven measures, or an error for any other count.
fn seven(p95s: Vec<f64>) -> Fallible<[f64; 7]> {
    p95s.try_into()
        .map_err(|p95s: Vec<f64>| format!("a store gave {} measures, not 7", p95s.len()).into())
}

async fn run(folder: &Path, hours: i64) -> Fallible<Verdict> {
    let stills = seven(measure(folder, &STILLS, hours).await?)?;
    let video = seven(measure(folder, &VIDEO, hours).await?)?;
    let (lines, verdict) = judge(hours, &stills, &video);
    for line in lines {
        println!("{line}");
    }
    Ok(verdict)
}

#[tokio::main]
async fn main() -> Fallible<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (db, hours) = match args.as_slice() {
        [db] => (db, 720),
        [db, hours] => (db, hours.parse()?),
        _ => return Err("give the database path, and optionally the hours".into()),
    };
    if !(8..=720).contains(&hours) {
        return Err("give 8 to 720 hours".into());
    }
    let folder = folder_for(Path::new(db))?;
    // Made here, so the guard only ever deletes a folder this run created.
    std::fs::create_dir(&folder)?;
    let guard = Folder(folder.clone());
    println!("using {}", folder.display());
    // Both streams exist before the first await, so no signal is missed.
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::spawn(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = term.recv() => {}
        }
        println!("stopping at the next check");
        STOP.store(true, Ordering::Relaxed);
    });
    let outcome = run(&folder, hours).await;
    drop(guard);
    if let Err(e) = &outcome {
        println!("the run failed: {e}");
    }
    if folder.exists() {
        return Err(format!("{} is still there", folder.display()).into());
    }
    if outcome? == Verdict::Fail {
        return Err("a p95 on the video store is over its N4 limit".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The p95s of CHR-315's recorded 30-day run, in the order of `NAMES`.
    const STILLS_30_DAYS: [f64; 7] = [7.5, 1278.1, 68.9, 23.6, 15.3, 0.2, 297.6];
    const VIDEO_30_DAYS: [f64; 7] = [3.9, 1670.4, 229.1, 24.3, 10.7, 0.1, 87.4];

    fn verdict(hours: i64, stills: &[f64; 7], video: &[f64; 7]) -> Verdict {
        judge(hours, stills, video).1
    }

    fn video_with(at: usize, p95: f64) -> [f64; 7] {
        let mut video = VIDEO_30_DAYS;
        video[at] = p95;
        video
    }

    #[test]
    fn the_recorded_full_run_passes_n4() {
        // App name is 3.33x its stills p95 but under its 250 ms ceiling.
        assert_eq!(verdict(720, &STILLS_30_DAYS, &VIDEO_30_DAYS), Verdict::Pass);
    }

    #[test]
    fn three_searches_are_judged_by_a_ceiling_and_the_rest_by_2x() {
        let cases = [
            (0, 15.0, Verdict::Pass),
            (0, 15.1, Verdict::Fail),
            (1, 2_499.9, Verdict::Pass),
            (1, 2_500.0, Verdict::Fail),
            (2, 249.9, Verdict::Pass),
            (2, 250.0, Verdict::Fail),
            (3, 249.9, Verdict::Pass),
            (3, 250.0, Verdict::Fail),
            (4, 30.0, Verdict::Pass),
            (4, 31.0, Verdict::Fail),
            (5, 0.39, Verdict::Pass),
            (5, 0.41, Verdict::Fail),
            (6, 590.0, Verdict::Pass),
            (6, 600.0, Verdict::Fail),
        ];
        for (at, p95, expected) in cases {
            let video = video_with(at, p95);
            assert_eq!(
                verdict(720, &STILLS_30_DAYS, &video),
                expected,
                "{} at {p95} ms",
                NAMES[at]
            );
        }
    }

    #[test]
    fn a_30_day_run_with_a_miss_fails() {
        let video = video_with(4, 100.0);
        let (lines, verdict) = judge(720, &STILLS_30_DAYS, &video);
        assert_eq!(verdict, Verdict::Fail);
        assert!(lines[4].ends_with("MISSED"), "{}", lines[4]);
    }

    #[test]
    fn a_run_shorter_than_30_days_is_never_judged() {
        let over = [1e6; 7];
        for hours in [8, 719] {
            for video in [VIDEO_30_DAYS, over] {
                let (lines, verdict) = judge(hours, &STILLS_30_DAYS, &video);
                assert_eq!(verdict, Verdict::NotJudged, "{hours} hours");
                assert_eq!(lines.last().unwrap(), "short run: not judged against N4");
            }
            let (lines, _) = judge(hours, &STILLS_30_DAYS, &over);
            assert!(lines[2].ends_with("MISSED"), "{}", lines[2]);
        }
    }
}
