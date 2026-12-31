//! Measures the reads for assistants on 30 days of made-up data, and what they
//! do to capture's inserts. Needs an estimated 8 GB of temporary space. Run it alone:
//!   cargo run --release -p chronicle-storage --example measure_assist_reads
//!
//! With the one argument `waiting`, it runs the waiting check instead: 3 days of
//! made-up data and 200,000 pictures that still wait for text. Every read must
//! stay under the 5-second stop. The check is meant to run in a VM, so its
//! lines say VM. It never takes a path.
//!
//! It works in the temporary directory, which `TMPDIR` sets. It first deletes
//! folders that a killed run left there. It opens only the folder it makes
//! there, and deletes it at the end.
//!
//! The store was just written, so its pages are in memory. After hours of other
//! work, a first read takes longer.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chronicle_storage::{
    AssistError, AssistItem, AssistScope, AssistSearch, AssistText, ScreenshotMetadata,
    SearchFilter, Storage, StorageConfig,
};
use rusqlite::{Connection, params};

type Fallible<T> = Result<T, Box<dyn std::error::Error>>;

const PREFIX: &str = "chronicle-measure-assist-";
const MARKER: &str = "made-by-measure-assist-reads";

const DAYS: i64 = 30;
/// The first part to build and measure.
const FIRST_DAYS: i64 = 3;
const DAY: i64 = 86_400_000;
const HOUR: i64 = 3_600_000;
const HOURS_A_DAY: i64 = 8;
/// The second half of a day is calm: only a clock changes, once a minute.
const HALF: i64 = HOURS_A_DAY / 2 * HOUR;
const INTERVAL: i64 = 2_000;
const SOUNDS_A_DAY: i64 = 3_334;
/// Lines in a picture. Each is about 60 characters long.
const LINES: usize = 55;
/// A word in every picture and transcript of the made-up days.
const EVERYWHERE: &str = "harbor";
/// A word in about 1 of 2,000 pictures of screens that are not calm.
const RARE: &str = "zyzzyva";
const BUDGET: usize = 80_000;

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        ((self.0 >> 33) % n as u64) as usize
    }
}

/// 100 words of two letters. Every picture of the made-up days has all of them,
/// so a search for them is slow.
fn short_words() -> String {
    let words: Vec<String> = ('a'..='z')
        .flat_map(|a| ('a'..='d').map(move |b| format!("{a}{b}")))
        .take(100)
        .collect();
    words.join(" ")
}

/// Text from 40,000 made-up words, with the first ones used most.
struct Words {
    random: Random,
    words: Vec<String>,
    short: String,
}

impl Words {
    fn new() -> Self {
        let mut random = Random(11);
        let mut words: Vec<String> = ["deploy", "failed"].map(String::from).into();
        while words.len() < 40_000 {
            let len = 3 + random.below(8);
            words.push(
                (0..len)
                    .map(|_| (b'a' + random.below(26) as u8) as char)
                    .collect(),
            );
        }
        Self {
            random,
            words,
            short: short_words(),
        }
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        while line.len() < 56 {
            let common = self.random.below(3) == 0;
            let word = self
                .random
                .below(if common { 200 } else { self.words.len() });
            line.push_str(&self.words[word]);
            line.push(' ');
        }
        line
    }
}

/// One display's screen. While it is not calm, a window stays for up to 7
/// minutes, and one line changes from picture to picture.
struct Screen {
    lines: Vec<String>,
    title: String,
    left: usize,
}

impl Screen {
    fn next(&mut self, words: &mut Words, at: i64) -> String {
        let calm = at >= HALF;
        if self.left == 0 && !calm {
            self.left = 5 + words.random.below(205);
            self.title = format!("window {}", words.random.below(400));
            self.lines = (0..LINES).map(|_| words.line()).collect();
        }
        if calm {
            self.left = 0;
            self.lines[LINES - 1] = format!("clock {}", at / 60_000);
        } else {
            self.left -= 1;
            let line = words.random.below(LINES);
            self.lines[line] = words.line();
        }
        let rare = if !calm && words.random.below(2_000) == 0 {
            RARE
        } else {
            ""
        };
        let short = &words.short;
        format!("{EVERYWHERE} {rare}\n{short}\n{}", self.lines.join("\n"))
    }
}

/// Add the days in `days`, counted from `start`.
fn build(db: &Path, start: i64, days: std::ops::Range<i64>, words: &mut Words) -> Fallible<()> {
    let conn = Connection::open(db)?;
    conn.pragma_update(None, "synchronous", "OFF")?;
    // The made-up spans count from the start, as if they had always been kept.
    conn.execute(
        "UPDATE config SET value = '0' WHERE key = 'spans_since'",
        [],
    )?;
    let mut screens = ["1", "2"].map(|id| {
        let screen = Screen {
            lines: Vec::new(),
            title: String::new(),
            left: 0,
        };
        (id, screen)
    });
    for day in days {
        let from = start + day * DAY;
        let tx = conn.unchecked_transaction()?;
        for id in ["1", "2"] {
            tx.execute(
                "INSERT INTO capture_spans (display_id, start_timestamp, end_timestamp, end_reason)
                 VALUES (?1, ?2, ?3, 'quit')",
                params![id, from, from + HOURS_A_DAY * HOUR],
            )?;
        }
        let mut shot = tx.prepare(
            "INSERT INTO screenshots (timestamp, display_id, app_name, window_title, image_path,
                 ocr_text, ocr_completed_at)
             VALUES (?1, ?2, 'Application', ?3, '/made-up/' || ?1 || ?2, ?4, 1)",
        )?;
        for n in 0..HOURS_A_DAY * HOUR / INTERVAL {
            for (id, screen) in &mut screens {
                let text = screen.next(words, n * INTERVAL);
                shot.execute(params![from + n * INTERVAL, *id, screen.title, text])?;
            }
        }
        let mut sound = tx.prepare(
            "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path,
                 transcript, whisper_model)
             VALUES (?1, ?1 + 30000, ?2, '/made-up/' || ?1, ?3, 'base')",
        )?;
        for n in 0..SOUNDS_A_DAY {
            let at = from + n * (HOURS_A_DAY * HOUR / SOUNDS_A_DAY);
            let text: Vec<String> = (0..8).map(|_| words.line()).collect();
            let source = if n % 2 == 0 { "mic" } else { "system" };
            sound.execute(params![
                at,
                source,
                format!("{EVERYWHERE} {}", text.join(""))
            ])?;
        }
        drop((shot, sound));
        tx.commit()?;
        println!("day {} is built", day + 1);
    }
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    Ok(())
}

/// Pictures that still wait for text in the waiting check, across all days.
const WAITING: i64 = 200_000;

/// Add `WAITING` pictures without text on display 3, spread over `DAYS` days
/// from `start`.
fn add_waiting(db: &Path, start: i64) -> Fallible<()> {
    let conn = Connection::open(db)?;
    conn.pragma_update(None, "synchronous", "OFF")?;
    let tx = conn.unchecked_transaction()?;
    let mut shot = tx.prepare(
        "INSERT INTO screenshots (timestamp, display_id, app_name, window_title, image_path)
         VALUES (?1, '3', 'Application', 'waiting', '/made-up/waiting/' || ?1)",
    )?;
    let step = DAYS * DAY / WAITING;
    for n in 0..WAITING {
        shot.execute(params![start + n * step])?;
    }
    drop(shot);
    tx.commit()?;
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    Ok(())
}

/// Prints a waiting-check result and returns whether every read stayed under
/// the 5-second stop.
fn report_waiting(what: &str, times: &mut [Duration], stopped: usize, counted: u32) -> bool {
    let (median, slowest) = (ms(percentile(times, 50)), ms(percentile(times, 100)));
    let within = stopped == 0 && slowest < 5_000.0;
    let verdict = if within { "ok" } else { "MISSED" };
    println!(
        "VM, {WAITING} waiting, {what}: median {median:.1} ms, slowest {slowest:.1} ms, {stopped} stopped, up to {counted} waiting counted, under 5 s: {verdict}"
    );
    within
}

/// The waiting check: the first days of made-up data, and `WAITING` pictures
/// without text.
async fn run_waiting(folder: &Path) -> Fallible<bool> {
    let storage = Storage::open(StorageConfig {
        base_dir: folder.to_path_buf(),
        pool_size: 4,
    })
    .await?;
    let db = folder.join("chronicle.db");
    let now = now_ms();
    let start = now - (DAYS + 2) * DAY;
    build(&db, start, 0..FIRST_DAYS, &mut Words::new())?;
    add_waiting(&db, start)?;
    println!("{WAITING} waiting pictures are added");
    let reader = storage.assist_reader();
    let mut random = Random(31);
    let mut within = true;
    for (name, length) in [("1 hour", HOUR), ("1 day", DAY), ("all days", DAYS * DAY)] {
        let (mut times, mut stopped, mut counted) = (Vec::new(), 0, 0);
        for _ in 0..20 {
            let from = if length == DAYS * DAY {
                start
            } else {
                some_time(&mut random, start, FIRST_DAYS)
            };
            let request = AssistSearch {
                query: EVERYWHERE,
                from_ms: from,
                to_ms: from + length,
                filter: SearchFilter::All,
                limit: 20,
                offset: 0,
            };
            let began = Instant::now();
            match unless_stopped(reader.search_at(&request, &scope(), now))? {
                Some(found) => counted = counted.max(found.not_ready.pictures),
                None => stopped += 1,
            }
            times.push(began.elapsed());
        }
        within &= report_waiting(&format!("search in {name}"), &mut times, stopped, counted);
    }
    let (mut times, mut stopped, mut counted) = (Vec::new(), 0, 0);
    for day in 0..FIRST_DAYS {
        let from = start + day * DAY + HALF;
        let request = AssistText {
            from_ms: from,
            to_ms: from + 4 * HOUR,
            at_ms: from + 2 * HOUR,
            filter: SearchFilter::ScreenOnly,
        };
        let began = Instant::now();
        match unless_stopped(reader.read_text_at(&request, &scope(), now))? {
            Some(read) => counted = counted.max(read.not_ready.pictures),
            None => stopped += 1,
        }
        times.push(began.elapsed());
    }
    within &= report_waiting("text of 4 calm hours", &mut times, stopped, counted);
    Ok(within)
}

fn item_size(item: &AssistItem) -> usize {
    serde_json::to_string(&item.text).map_or(usize::MAX, |t| t.len())
        + item.app.as_ref().map_or(0, String::len)
        + item.window_title.as_ref().map_or(0, String::len)
        + 160
}

fn scope() -> AssistScope<'static> {
    AssistScope {
        earliest_ms: None,
        budget: BUDGET,
        item_size: &item_size,
        max_transcribe_attempts: 3,
        capture_interval_ms: INTERVAL,
    }
}

fn percentile(times: &mut [Duration], of_100: usize) -> Duration {
    times.sort_unstable();
    times[(times.len() * of_100).div_ceil(100) - 1]
}

fn ms(time: Duration) -> f64 {
    time.as_secs_f64() * 1_000.0
}

/// The present, in clock milliseconds.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Prints a result and returns whether it is within its target.
fn report(what: &str, times: &mut [Duration], target_ms: f64) -> bool {
    let first = ms(times[0]);
    let (median, p95) = (ms(percentile(times, 50)), ms(percentile(times, 95)));
    let slowest = ms(percentile(times, 100));
    let within = p95 < target_ms;
    let verdict = if within { "ok" } else { "MISSED" };
    println!(
        "{what}: median {median:.1} ms, p95 {p95:.1} ms, first {first:.1} ms, slowest {slowest:.1} ms, under {target_ms} ms: {verdict}"
    );
    within
}

/// The result of a read, or `None` when it hit the 5-second stop. Its time then
/// misses every target.
fn unless_stopped<T>(result: Result<T, AssistError>) -> Fallible<Option<T>> {
    match result {
        Ok(read) => Ok(Some(read)),
        Err(AssistError::TooSlow) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// A time in the middle of a recorded day.
fn some_time(random: &mut Random, start: i64, days: i64) -> i64 {
    let day = random.below(days as usize) as i64;
    start + day * DAY + HOUR + random.below(6 * HOUR as usize) as i64
}

/// A search for 100 short words in all days. The offset makes it read every
/// match, so that it hits the 5-second stop on 30 days.
fn slow_search(short: &str, from_ms: i64, to_ms: i64) -> AssistSearch<'_> {
    AssistSearch {
        query: short,
        from_ms,
        to_ms,
        filter: SearchFilter::All,
        limit: 20,
        offset: 1_000_000,
    }
}

fn measure_reads(storage: &Storage, start: i64, days: i64) -> Fallible<bool> {
    let reader = storage.assist_reader();
    let mut random = Random(23);
    let mut within = true;
    let end = start + days * DAY;
    let both = "deploy failed";
    for (name, length) in [("1 hour", HOUR), ("1 day", DAY), ("all days", days * DAY)] {
        for query in [RARE, EVERYWHERE, both] {
            let mut times = Vec::new();
            for _ in 0..40 {
                let from = if length == days * DAY {
                    start
                } else {
                    some_time(&mut random, start, days).min(end - length)
                };
                let request = AssistSearch {
                    query,
                    from_ms: from,
                    to_ms: from + length,
                    filter: SearchFilter::All,
                    limit: 20,
                    offset: 0,
                };
                let started = Instant::now();
                unless_stopped(reader.search_at(&request, &scope(), now_ms()))?;
                times.push(started.elapsed());
            }
            within &= report(&format!("search {query:?} in {name}"), &mut times, 200.0);
        }
    }
    for (name, length, target) in [
        ("15 minutes", HOUR / 4, 200.0),
        ("4 hours", 4 * HOUR, 1_000.0),
    ] {
        // Sound would fill the budget long before 4 hours of calm screens are read.
        for (kind, half, filter) in [
            ("changing", 0, SearchFilter::All),
            ("calm", HALF, SearchFilter::ScreenOnly),
        ] {
            for at_end in [false, true] {
                let (mut times, mut covered) = (Vec::new(), Vec::new());
                for _ in 0..40 {
                    let day = random.below(days as usize) as i64;
                    let from = start
                        + day * DAY
                        + half
                        + random.below((HALF - length) as usize + 1) as i64;
                    let request = AssistText {
                        from_ms: from,
                        to_ms: from + length,
                        at_ms: from + if at_end { length } else { length / 2 },
                        filter,
                    };
                    let started = Instant::now();
                    let read = unless_stopped(reader.read_text_at(&request, &scope(), now_ms()))?;
                    times.push(started.elapsed());
                    covered.push(read.map_or(0, |r| r.covered.1 - r.covered.0));
                }
                covered.sort_unstable();
                let place = if at_end { "end" } else { "middle" };
                let minutes = covered[covered.len() / 2] as f64 / 60_000.0;
                within &= report(
                    &format!(
                        "text of {name} of {kind} screens from the {place}, {minutes:.0} minutes covered"
                    ),
                    &mut times,
                    target,
                );
            }
        }
    }
    Ok(within)
}

/// Times text reads of 4 hours of one display. Two columns swap places in every
/// tenth picture, which makes the pictures hard to compare.
/// No target applies to them.
async fn measure_hard_screens(folder: &Path, start: i64) -> Fallible<()> {
    let mut words = Words::new();
    for lines in [LINES, 600] {
        let folder = folder.join(format!("hard-{lines}"));
        std::fs::create_dir(&folder)?;
        let storage = Storage::open(StorageConfig {
            base_dir: folder.clone(),
            pool_size: 1,
        })
        .await?;
        let page: Vec<String> = (0..lines).map(|_| words.line()).collect();
        let swapped = [&page[lines / 2..], &page[..lines / 2]].concat();
        let conn = Connection::open(folder.join("chronicle.db"))?;
        conn.pragma_update(None, "synchronous", "OFF")?;
        let tx = conn.unchecked_transaction()?;
        for n in 0..4 * HOUR / INTERVAL {
            let page = if n % 10 == 9 { &swapped } else { &page };
            tx.execute(
                "INSERT INTO screenshots (timestamp, display_id, app_name, window_title,
                     image_path, ocr_text, ocr_completed_at)
                 VALUES (?1, '1', 'Application', 'hard', '/made-up/' || ?1, ?2, 1)",
                params![
                    start + n * INTERVAL,
                    format!("clock {}\n{}", n / 30, page.join("\n"))
                ],
            )?;
        }
        tx.commit()?;
        let request = AssistText {
            from_ms: start,
            to_ms: start + 4 * HOUR,
            at_ms: start + 2 * HOUR,
            filter: SearchFilter::ScreenOnly,
        };
        // So large that only the time can stop a read.
        let scope = AssistScope {
            budget: 10 * BUDGET,
            ..scope()
        };
        let (mut times, mut whole, mut stopped) = (Vec::new(), 0, 0);
        for _ in 0..5 {
            let started = Instant::now();
            match storage
                .assist_reader()
                .read_text_at(&request, &scope, now_ms())
            {
                Ok(read) => whole += i32::from(read.covered == (request.from_ms, request.to_ms)),
                Err(AssistError::TooSlow) => stopped += 1,
                Err(e) => return Err(e.into()),
            }
            times.push(started.elapsed());
        }
        println!(
            "no target, two columns that swap, {lines} lines: median {:.0} ms, slowest {:.0} ms, {whole} of 5 covered all, {stopped} gave an error",
            ms(percentile(&mut times, 50)),
            ms(percentile(&mut times, 100)),
        );
    }
    Ok(())
}

/// The time of each picture insert, through the connection pool as capture does.
async fn insert_times(storage: &Storage, from: i64) -> Fallible<Vec<Duration>> {
    let mut words = Words::new();
    let mut times = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    for n in 0..600 {
        let text: Vec<String> = (0..LINES).map(|_| words.line()).collect();
        tick.tick().await;
        let picture = ScreenshotMetadata {
            timestamp: from + n * 100,
            display_id: "1".into(),
            app_name: Some("Application".into()),
            app_bundle_id: None,
            window_title: Some("inserted".into()),
            image_path: format!("/made-up/inserted/{from}/{n}"),
            ocr_text: Some(text.join("\n")),
            phash: None,
            resolution: None,
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
        };
        let started = Instant::now();
        storage.insert_screenshot(picture).await?;
        times.push(started.elapsed());
    }
    Ok(times)
}

/// What [`read_without_pause`] did.
#[derive(Default)]
struct Counts {
    /// Each round is a search, a text read and a search for the short words.
    rounds: u32,
    /// Searches for the short words that hit the 5-second stop.
    short_stopped: u32,
    /// Other reads that hit it.
    others_stopped: u32,
}

/// Reads one after the other until `stop`.
fn read_without_pause(storage: &Storage, start: i64, end: i64, stop: &AtomicBool) -> Counts {
    let reader = storage.assist_reader();
    let short = short_words();
    let mut counts = Counts::default();
    let stopped = |result: Result<_, AssistError>| match result {
        Ok(_) => 0,
        Err(AssistError::TooSlow) => 1,
        Err(e) => panic!("a read failed: {e}"),
    };
    let everywhere = AssistSearch {
        query: EVERYWHERE,
        from_ms: start,
        to_ms: end,
        filter: SearchFilter::All,
        limit: 20,
        offset: 0,
    };
    while !stop.load(Ordering::Relaxed) {
        counts.others_stopped += stopped(reader.search_at(&everywhere, &scope(), now_ms()));
        // Of calm screens without sound, so that the budget lasts long.
        let text = AssistText {
            from_ms: start + HALF,
            to_ms: start + 2 * HALF,
            at_ms: start + HALF + HALF / 2,
            filter: SearchFilter::ScreenOnly,
        };
        counts.others_stopped += stopped(reader.read_text_at(&text, &scope(), now_ms()));
        counts.short_stopped +=
            stopped(reader.search_at(&slow_search(&short, start, end), &scope(), now_ms()));
        counts.rounds += 1;
    }
    counts
}

async fn measure_inserts(storage: &Arc<Storage>, start: i64) -> Fallible<bool> {
    let end = start + DAYS * DAY;
    let mut before = insert_times(storage, end).await?;
    let stop = Arc::new(AtomicBool::new(false));
    let reads = {
        let (storage, stop) = (Arc::clone(storage), Arc::clone(&stop));
        std::thread::spawn(move || read_without_pause(&storage, start, end, &stop))
    };
    let beside = insert_times(storage, end + HOUR).await;
    stop.store(true, Ordering::Relaxed);
    let counts = reads.join().map_err(|_| "the reads panicked")?;
    let mut beside = beside?;
    // The first inserts after the build can be slow, so the inserts beside the
    // reads are compared with the better of two runs.
    let mut after = insert_times(storage, end + 2 * HOUR).await?;
    println!("{} rounds of reads ran beside the inserts", counts.rounds);
    println!(
        "5-second stops: {} searches for 100 short words, {} other reads",
        counts.short_stopped, counts.others_stopped
    );
    let print = |name: &str, times: &mut [Duration]| {
        let (p95, slowest) = (ms(percentile(times, 95)), ms(percentile(times, 100)));
        println!("inserts {name}: p95 {p95:.1} ms, slowest {slowest:.1} ms");
        (p95, slowest)
    };
    let first = print("alone, before", &mut before);
    let second = print("alone, after", &mut after);
    let (p95, slowest) = print("beside reads", &mut beside);
    let within = p95 - first.0.min(second.0) <= 10.0 && slowest - first.1.min(second.1) <= 100.0;
    println!("inserts: {}", if within { "ok" } else { "MISSED" });
    let stopped = counts.short_stopped > 0;
    if !stopped {
        println!("MISSED: no search for 100 short words reached the 5-second stop");
    }
    Ok(within && stopped)
}

/// Remove what a killed run left: folders in the temporary directory with this
/// program's prefix and its marker. A run that is still going holds a lock on
/// its marker.
fn remove_leftovers(temp: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(temp)? {
        let entry = entry?;
        let ours = entry.file_name().to_string_lossy().starts_with(PREFIX);
        // Neither `file_type` nor `symlink_metadata` follows a link.
        let marker = entry.path().join(MARKER);
        let marked = marker.symlink_metadata().is_ok_and(|m| m.is_file());
        if ours && entry.file_type()?.is_dir() && marked {
            match File::open(&marker)?.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Error(e)) => return Err(e),
            }
            println!("removing {}", entry.path().display());
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

async fn run(folder: &Path) -> Fallible<bool> {
    let storage = Arc::new(
        Storage::open(StorageConfig {
            base_dir: folder.to_path_buf(),
            pool_size: 4,
        })
        .await?,
    );
    let db = folder.join("chronicle.db");
    // Far enough back that the inserts at the end are in the past too.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    let start = now.as_millis() as i64 - (DAYS + 2) * DAY;
    let mut words = Words::new();

    let started = Instant::now();
    build(&db, start, 0..FIRST_DAYS, &mut words)?;
    println!("{FIRST_DAYS} days took {:.0?}", started.elapsed());
    let within = measure_reads(&storage, start, FIRST_DAYS)?;
    measure_hard_screens(folder, start).await?;
    let short = short_words();
    let started = Instant::now();
    let end = start + FIRST_DAYS * DAY;
    unless_stopped(storage.assist_reader().search_at(
        &slow_search(&short, start, end),
        &scope(),
        now_ms(),
    ))?;
    println!(
        "search for 100 short words in {FIRST_DAYS} days: {:.0} ms. It has to reach 5 s on {DAYS} days",
        ms(started.elapsed())
    );
    if !within {
        println!("a target is missed on {FIRST_DAYS} days, so the rest is not built");
        return Ok(false);
    }
    let started = Instant::now();
    build(&db, start, FIRST_DAYS..DAYS, &mut words)?;
    let size = std::fs::metadata(&db)?.len() as f64 / 1e9;
    println!(
        "the other {} days took {:.0?}, and the store has {size:.1} GB",
        DAYS - FIRST_DAYS,
        started.elapsed()
    );
    let reads = measure_reads(&storage, start, DAYS)?;
    let inserts = measure_inserts(&storage, start).await?;
    Ok(reads && inserts)
}

#[tokio::main]
async fn main() -> Fallible<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let waiting = match args.as_slice() {
        [] => false,
        [one] if one.to_str() == Some("waiting") => true,
        _ => return Err("the only argument the program takes is \"waiting\"".into()),
    };
    let temp = std::env::temp_dir();
    remove_leftovers(&temp)?;
    let folder = tempfile::Builder::new().prefix(PREFIX).tempdir_in(&temp)?;
    let marker = File::create(folder.path().join(MARKER))?;
    marker.lock()?;
    println!("using {}", folder.path().display());
    let within = if waiting {
        run_waiting(folder.path()).await
    } else {
        run(folder.path()).await
    };
    if let Err(e) = &within {
        println!("stopped: {e}");
    }
    folder.close()?;
    if !within? {
        return Err("a target is missed".into());
    }
    Ok(())
}
