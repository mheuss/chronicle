//! Decoded WAV copies of audio segments, for playback in the UI.
//!
//! Lock order: take `PlaybackCache::lock` first, then a pooled connection.
//! No caller holds a pooled connection while it waits for the lock.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{Connection, params, params_from_iter};

use crate::error::{Result, StorageError};
use crate::media::MediaManager;
use crate::playback_timeline::{
    GAP_MS, MAX_SEGMENT_MS, RANGE_MS, Row, Run, SAMPLES_PER_MS, SCAN_MS, Source, Stop, StopKind,
    Track, WINDOW_MS, dependency_interval, first_audible, mix, place_track, plan_range, range_fp,
    silence_cut, walk_run, window_levels,
};

pub(crate) const SUBDIR: &str = "playback-cache";
const CAP_BYTES: u64 = 64 * 1024 * 1024;
const RATE: u64 = 48_000;
const HEADER_LEN: u64 = 44;

/// A decoded WAV, ready to play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedPlayback {
    pub path: PathBuf,
    pub duration_ms: i64,
}

/// A range file, ready to play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeFile {
    pub path: PathBuf,
    pub from_ms: i64,
    pub to_ms: i64,
    /// The stored segments that overlap the range, oldest first.
    pub segments: Vec<Row>,
}

/// What to play from a clock time, the run around it, and where playback stops.
/// A `range` of `None` always comes with a `stop`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedRange {
    pub range: Option<RangeFile>,
    pub run: Option<Run>,
    pub stop: Option<Stop>,
}

enum Attempt {
    Done(PreparedRange),
    Replan,
}

pub(crate) fn cache_name(id: i64, start_ts: i64) -> String {
    format!("{id}-{start_ts}.wav")
}

/// The `(id, start_ts)` a cached file was written for. `None` for any other
/// name, temp files included.
pub(crate) fn parse_cache_name(name: &str) -> Option<(i64, i64)> {
    let (id, start) = name.strip_suffix(".wav")?.split_once('-')?;
    if !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let key = (id.parse().ok()?, start.parse().ok()?);
    (cache_name(key.0, key.1) == name).then_some(key)
}

/// The parts of a cached range file's name:
/// `r-<min_start>-<from>-<planned_to>-<to>-<fp>.wav`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RangeName {
    pub(crate) min_start: i64,
    pub(crate) from: i64,
    pub(crate) planned_to: i64,
    pub(crate) to: i64,
    pub(crate) fp: u64,
}

impl RangeName {
    pub(crate) fn file_name(&self) -> String {
        format!(
            "r-{}-{}-{}-{}-{:016x}.wav",
            self.min_start, self.from, self.planned_to, self.to, self.fp
        )
    }

    /// `None` for any name this would not write.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        let body = name.strip_prefix("r-")?.strip_suffix(".wav")?;
        let ([min_start, from, planned_to, to], fp) = range_fields(body)?;
        let n = Self {
            min_start,
            from,
            planned_to,
            to,
            fp,
        };
        (n.file_name() == name && n.from < n.to && n.to <= n.planned_to).then_some(n)
    }
}

/// The four numbers and the fingerprint of a range name's body, read field by
/// field. Each number is an optional `-` and then digits, followed by a `-`.
fn range_fields(body: &str) -> Option<([i64; 4], u64)> {
    let mut rest = body;
    let mut nums = [0i64; 4];
    for n in &mut nums {
        let sign = usize::from(rest.starts_with('-'));
        let digits = rest[sign..].bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        *n = rest[..sign + digits].parse().ok()?;
        rest = rest[sign + digits..].strip_prefix('-')?;
    }
    if rest.len() != 16 || !rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    Some((nums, u64::from_str_radix(rest, 16).ok()?))
}

pub(crate) enum CacheName {
    Segment { id: i64, start: i64 },
    Range(RangeName),
}

pub(crate) fn parse_any(name: &str) -> Option<CacheName> {
    parse_cache_name(name)
        .map(|(id, start)| CacheName::Segment { id, start })
        .or_else(|| RangeName::parse(name).map(CacheName::Range))
}

/// A stored row the timeline can use: longer than zero and at most
/// `MAX_SEGMENT_MS`. Capture writes none longer. A stop flush under 1 ms can
/// write an empty row, which holds no audio.
pub(crate) const VALID_ROW_SQL: &str =
    "end_timestamp > start_timestamp AND end_timestamp - start_timestamp <= 30000";
const _: () = assert!(MAX_SEGMENT_MS == 30_000, "VALID_ROW_SQL hardcodes 30000");

fn log_invalid_row(id: i64) {
    static SEEN: std::sync::OnceLock<Mutex<HashSet<i64>>> = std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    if seen.lock().map(|mut s| s.insert(id)).unwrap_or(false) {
        log::debug!("playback: segment {id} has an invalid span and is skipped");
    }
}

/// Valid rows that overlap `[lo, hi)`, with their audio paths, oldest first.
/// A row outside `VALID_ROW_SQL` is skipped with one debug line by id.
pub(crate) fn rows_overlapping(conn: &Connection, lo: i64, hi: i64) -> Result<Vec<(Row, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, start_timestamp, end_timestamp, source, audio_path FROM audio_segments \
         WHERE start_timestamp >= ?1 AND start_timestamp < ?2 AND end_timestamp > ?3 \
         ORDER BY start_timestamp, id",
    )?;
    let rows = stmt.query_map(params![lo.saturating_sub(MAX_SEGMENT_MS), hi, lo], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, start, end, source, path) = row?;
        if !end
            .checked_sub(start)
            .is_some_and(|len| len > 0 && len <= MAX_SEGMENT_MS)
        {
            log_invalid_row(id);
            continue;
        }
        if let Some(source) = Source::from_column(&source) {
            out.push((
                Row {
                    id,
                    start,
                    end,
                    source,
                },
                path,
            ));
        }
    }
    Ok(out)
}

/// The fingerprint of the rows a range file from `from` depends on.
pub(crate) fn range_fingerprint(conn: &Connection, from: i64, planned_to: i64) -> Result<u64> {
    let (lo, hi) = dependency_interval(from, planned_to);
    let rows: Vec<Row> = rows_overlapping(conn, lo.saturating_sub(1), hi)?
        .into_iter()
        .map(|(r, _)| r)
        .collect();
    Ok(range_fp(&rows, from, planned_to))
}

/// Each source's decoded rows placed on a buffer of `len` samples from `from`.
fn tracks_of(from: i64, len: usize, decoded: &[(Row, Vec<f32>)]) -> Vec<Track> {
    [Source::Mic, Source::System]
        .into_iter()
        .map(|source| {
            let mine: Vec<(Row, Vec<f32>)> = decoded
                .iter()
                .filter(|(r, _)| r.source == source)
                .cloned()
                .collect();
            Track {
                source,
                covered: mine.iter().map(|(r, _)| (r.start, r.end)).collect(),
                samples: place_track(from, len, &mine),
            }
        })
        .collect()
}

/// The stop where a run read from the snapshot ends. If a row stored since
/// then joins the run past `run_end`, the live run is longer, so the stop is
/// `End` and the caller's retry plans against the grown run.
fn stop_after_run(conn: &Connection, run_end: i64) -> Result<Stop> {
    let read = conn.unchecked_transaction()?;
    let grew: bool = read.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM audio_segments WHERE start_timestamp >= ?1 \
             AND start_timestamp <= ?2 AND end_timestamp > ?3 AND {VALID_ROW_SQL})"
        ),
        rusqlite::params![
            run_end.saturating_sub(MAX_SEGMENT_MS),
            run_end.saturating_add(GAP_MS),
            run_end
        ],
        |r| r.get(0),
    )?;
    let stop = if grew {
        Stop {
            kind: StopKind::End,
            resume_at: None,
            resume_found: false,
        }
    } else {
        stop_after(&read, run_end)?
    };
    read.commit()?;
    Ok(stop)
}

/// The first start at or after `at`: a gap stop, or the end when none exists.
fn stop_after(conn: &Connection, at: i64) -> Result<Stop> {
    let next: Option<i64> = conn.query_row(
        &format!(
            "SELECT MIN(start_timestamp) FROM audio_segments \
             WHERE start_timestamp >= ?1 AND {VALID_ROW_SQL}"
        ),
        [at],
        |r| r.get(0),
    )?;
    Ok(match next {
        Some(start) => Stop {
            kind: StopKind::Gap,
            resume_at: Some(start),
            resume_found: true,
        },
        None => Stop {
            kind: StopKind::End,
            resume_at: None,
            resume_found: false,
        },
    })
}

/// Where playback resumes after a silence that starts at `silent_from`. Scans
/// up to `SCAN_MS` of the run, one range at a time, and decodes each row once:
/// a row that runs into the next range carries its samples over. A failed
/// decode plays as silence here.
fn resume_after_silence<D>(
    conn: &Connection,
    silent_from: i64,
    run: Run,
    decode: &D,
) -> Result<Stop>
where
    D: Fn(&Path) -> std::result::Result<Vec<f32>, String>,
{
    let limit = silent_from.saturating_add(SCAN_MS).min(run.end);
    let mut at = silent_from;
    let mut carried: HashMap<i64, Option<Vec<f32>>> = HashMap::new();
    while at < limit {
        let end = at.saturating_add(RANGE_MS).min(limit);
        let mut decoded: Vec<(Row, Vec<f32>)> = Vec::new();
        let mut failed: Vec<Row> = Vec::new();
        for (row, path) in rows_overlapping(conn, at, end)? {
            let samples = match carried.remove(&row.id) {
                Some(samples) => samples,
                None => match decode(Path::new(&path)) {
                    Ok(samples) => Some(samples),
                    Err(msg) => {
                        log::warn!("playback scan: segment {} plays as silence: {msg}", row.id);
                        None
                    }
                },
            };
            match samples {
                Some(samples) => decoded.push((row, samples)),
                None => failed.push(row),
            }
        }
        let tracks = tracks_of(at, ((end - at) * SAMPLES_PER_MS) as usize, &decoded);
        if let Some(i) = first_audible(&window_levels(at, end, end, &tracks)) {
            return Ok(Stop {
                kind: StopKind::Silence,
                resume_at: Some(at + i as i64 * WINDOW_MS),
                resume_found: true,
            });
        }
        carried = decoded
            .into_iter()
            .filter(|(row, _)| row.end > end)
            .map(|(row, samples)| (row.id, Some(samples)))
            .chain(
                failed
                    .into_iter()
                    .filter(|row| row.end > end)
                    .map(|row| (row.id, None)),
            )
            .collect();
        at = end;
    }
    if limit == run.end && !run.end_capped {
        let after = stop_after_run(conn, run.end)?;
        return Ok(match after.kind {
            StopKind::Gap => Stop {
                kind: StopKind::Silence,
                ..after
            },
            _ => after,
        });
    }
    Ok(Stop {
        kind: StopKind::Silence,
        resume_at: Some(limit),
        resume_found: false,
    })
}

fn duration_ms_from_samples(samples: u64) -> i64 {
    (samples * 1_000 / RATE) as i64
}

fn duration_ms_from_len(len: u64) -> i64 {
    duration_ms_from_samples(len.saturating_sub(HEADER_LEN) / 2)
}

/// 16-bit PCM, 48 kHz, mono.
pub(crate) fn wav_bytes(samples: &[f32]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(HEADER_LEN as usize + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(RATE as u32).to_le_bytes());
    out.extend_from_slice(&(RATE as u32 * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32_767.0) as i16).to_le_bytes());
    }
    out
}

pub(crate) struct PlaybackCache {
    dir: PathBuf,
    media: MediaManager,
    lock: Mutex<()>,
    seq: AtomicU64,
    cap_bytes: AtomicU64,
    /// Range files this process wrote with every decode ok. Only these can
    /// be a range hit, so a file left from before a restart, or one written
    /// after a decode failed, is decoded again.
    fresh: Mutex<HashSet<PathBuf>>,
    #[cfg(test)]
    pub(crate) fail_row_lookup: AtomicBool,
    #[cfg(test)]
    pub(crate) after_walk: Mutex<Option<Box<dyn FnMut() + Send>>>,
}

impl PlaybackCache {
    pub(crate) fn new(media: MediaManager) -> Self {
        Self {
            dir: media.base_dir().join(SUBDIR),
            media,
            lock: Mutex::new(()),
            seq: AtomicU64::new(0),
            fresh: Mutex::new(HashSet::new()),
            cap_bytes: AtomicU64::new(CAP_BYTES),
            #[cfg(test)]
            fail_row_lookup: AtomicBool::new(false),
            #[cfg(test)]
            after_walk: Mutex::new(None),
        }
    }

    fn guard(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ensure_dir(&self) -> Result<()> {
        if let Ok(meta) = std::fs::symlink_metadata(&self.dir)
            && meta.file_type().is_symlink()
        {
            return Err(StorageError::Other(
                "playback cache folder is a symlink".into(),
            ));
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    pub(crate) fn prepare<D>(
        &self,
        pool: &Pool<SqliteConnectionManager>,
        id: i64,
        start_ts: i64,
        decode: D,
    ) -> Result<Option<PreparedPlayback>>
    where
        D: FnOnce(&Path) -> std::result::Result<Vec<f32>, String>,
    {
        let _held = self.guard();
        let conn = pool.get()?;
        let Some(audio_path) = live_audio_path(&conn, id, start_ts)? else {
            return Ok(None);
        };
        self.ensure_dir()?;
        let path = self.dir.join(cache_name(id, start_ts));
        self.media.validate_path(&path)?;

        // `validate_path` accepts a symlinked file that points outside the
        // root (CHR-203), so a hit must be a regular file.
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if !meta.file_type().is_file() => {
                self.media.delete_file(&path)?;
            }
            _ => {}
        }
        if let Ok(file) = std::fs::File::options().write(true).open(&path) {
            file.set_modified(std::time::SystemTime::now())?;
            let len = file.metadata()?.len();
            return Ok(Some(PreparedPlayback {
                path,
                duration_ms: duration_ms_from_len(len),
            }));
        }

        let samples = match decode(Path::new(&audio_path)) {
            Ok(samples) => samples,
            Err(msg) => {
                return match live_audio_path(&conn, id, start_ts)? {
                    None => Ok(None),
                    Some(_) => {
                        log::warn!("playback: segment {id} failed to decode: {msg}");
                        Err(StorageError::Decode(msg))
                    }
                };
            }
        };

        self.write_atomically(&path, &wav_bytes(&samples))?;
        self.evict_to_cap(&path);
        Ok(Some(PreparedPlayback {
            path,
            duration_ms: duration_ms_from_samples(samples.len() as u64),
        }))
    }

    /// Writes `bytes` to a temp name in the folder, then renames it to `path`.
    fn write_atomically(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let tmp = self.dir.join(format!(
            ".{name}.tmp-{}-{}",
            std::process::id(),
            self.seq.fetch_add(1, Ordering::Relaxed)
        ));
        let written = (|| -> Result<()> {
            self.media.write_new_file(&tmp, bytes)?;
            std::fs::File::open(&tmp)?.sync_all()?;
            std::fs::rename(&tmp, path)?;
            Ok(())
        })();
        if let Err(e) = written {
            if std::fs::symlink_metadata(&tmp).is_ok_and(|m| m.file_type().is_file()) {
                remove_logged(&self.media, &tmp);
            }
            return Err(e);
        }
        Ok(())
    }

    pub(crate) fn prepare_range<D>(
        &self,
        pool: &Pool<SqliteConnectionManager>,
        from: i64,
        decode: D,
    ) -> Result<PreparedRange>
    where
        D: Fn(&Path) -> std::result::Result<Vec<f32>, String>,
    {
        let _held = self.guard();
        let conn = pool.get()?;
        self.ensure_dir()?;
        if let Attempt::Done(done) = self.try_range(&conn, from, &decode, false)? {
            return Ok(done);
        }
        match self.try_range(&conn, from, &decode, true)? {
            Attempt::Done(done) => Ok(done),
            Attempt::Replan => Err(StorageError::Other("range plan changed twice".into())),
        }
    }

    /// One plan. With `last` false, a failed decode whose row is gone asks for
    /// a new plan. With `last` true, it plays as silence.
    fn try_range<D>(&self, conn: &Connection, from: i64, decode: &D, last: bool) -> Result<Attempt>
    where
        D: Fn(&Path) -> std::result::Result<Vec<f32>, String>,
    {
        // One read snapshot for the walk, the rows, and the lookbehind. It ends
        // before any decode.
        let snapshot = conn.unchecked_transaction()?;
        let walked = walk_run(from, |lo, hi| {
            rows_overlapping(&snapshot, lo, hi).map(|v| v.into_iter().map(|(r, _)| r).collect())
        })?;
        #[cfg(test)]
        if let Some(hook) = self.after_walk.lock().unwrap().as_mut() {
            hook();
        }
        let Some(run) = walked else {
            let stop = stop_after(&snapshot, from)?;
            snapshot.commit()?;
            return Ok(Attempt::Done(PreparedRange {
                range: None,
                run: None,
                stop: Some(stop),
            }));
        };
        let (_, reach) = dependency_interval(from, from.saturating_add(RANGE_MS));
        let rows = rows_overlapping(&snapshot, from, reach)?;
        let lookbehind: Vec<(Row, String)> =
            rows_overlapping(&snapshot, from.saturating_sub(1), from)?
                .into_iter()
                .filter(|(r, _)| r.end == from)
                .collect();
        snapshot.commit()?;
        let bare: Vec<Row> = rows.iter().map(|(r, _)| *r).collect();
        let plan = plan_range(&bare, run, from);
        let with_lookbehind: Vec<Row> = bare
            .iter()
            .copied()
            .chain(lookbehind.iter().map(|(r, _)| *r))
            .collect();
        let fp = range_fp(&with_lookbehind, from, plan.planned_to);

        let (to, path) = match self.find_range(from, plan.planned_to, fp) {
            Some((name, path)) => {
                if let Ok(file) = std::fs::File::options().write(true).open(&path) {
                    file.set_modified(std::time::SystemTime::now())?;
                }
                (name.to, Some(path))
            }
            None => {
                let planned: Vec<&(Row, String)> = rows
                    .iter()
                    .filter(|(r, _)| plan.placements.contains(r) || plan.lookahead.contains(r))
                    .collect();
                let mut decoded: Vec<(Row, Vec<f32>)> = Vec::new();
                let mut failed_placements = 0;
                let mut any_failed = false;
                for (row, audio_path) in planned.iter().copied() {
                    match decode(Path::new(audio_path)) {
                        Ok(samples) => decoded.push((*row, samples)),
                        Err(msg) => {
                            if !last && live_audio_path(conn, row.id, row.start)?.is_none() {
                                return Ok(Attempt::Replan);
                            }
                            log::warn!(
                                "playback range: segment {} plays as silence: {msg}",
                                row.id
                            );
                            any_failed = true;
                            if plan.placements.contains(row) {
                                failed_placements += 1;
                            }
                        }
                    }
                }
                if !plan.placements.is_empty() && failed_placements == plan.placements.len() {
                    return Err(StorageError::Decode(
                        "every segment in the range failed to decode".into(),
                    ));
                }
                // A row that ends at `from` decides whether the first segment
                // fades in. Its audio is not in the file.
                for (row, audio_path) in &lookbehind {
                    match decode(Path::new(audio_path)) {
                        Ok(samples) => decoded.push((*row, samples)),
                        Err(msg) => {
                            log::warn!("playback range: segment {} fades in unseen: {msg}", row.id);
                            any_failed = true;
                        }
                    }
                }
                let scan_len = ((plan.scan_end - from) * SAMPLES_PER_MS) as usize;
                let tracks = tracks_of(from, scan_len, &decoded);
                let levels = window_levels(from, plan.scan_end, run.end, &tracks);
                let limit = ((plan.planned_to - from + WINDOW_MS - 1) / WINDOW_MS) as usize;
                let to = silence_cut(&levels, limit)
                    .map_or(plan.planned_to, |i| from + i as i64 * WINDOW_MS);
                if to == from {
                    (to, None)
                } else {
                    let len = ((to - from) * SAMPLES_PER_MS) as usize;
                    let samples: Vec<Vec<f32>> = tracks.into_iter().map(|t| t.samples).collect();
                    let name = RangeName {
                        min_start: planned.iter().map(|(r, _)| r.start).min().unwrap_or(from),
                        from,
                        planned_to: plan.planned_to,
                        to,
                        fp,
                    };
                    let path = self.dir.join(name.file_name());
                    self.media.validate_path(&path)?;
                    self.write_atomically(&path, &wav_bytes(&mix(&samples, len)))?;
                    let mut fresh = self.fresh.lock().unwrap_or_else(|e| e.into_inner());
                    if any_failed {
                        fresh.remove(&path);
                    } else {
                        fresh.insert(path.clone());
                    }
                    drop(fresh);
                    self.evict_to_cap(&path);
                    (to, Some(path))
                }
            }
        };

        let stop = if to < plan.planned_to {
            Some(resume_after_silence(conn, to, run, decode)?)
        } else if plan.at_run_end {
            Some(stop_after_run(conn, run.end)?)
        } else {
            None
        };
        let range = path.map(|path| RangeFile {
            path,
            from_ms: from,
            to_ms: to,
            segments: plan
                .placements
                .iter()
                .copied()
                .filter(|r| r.overlaps(from, to))
                .collect(),
        });
        Ok(Attempt::Done(PreparedRange {
            range,
            run: Some(run),
            stop,
        }))
    }

    /// A cached range file for this start, plan, and fingerprint.
    fn find_range(&self, from: i64, planned_to: i64, fp: u64) -> Option<(RangeName, PathBuf)> {
        let fresh = self.fresh.lock().unwrap_or_else(|e| e.into_inner());
        std::fs::read_dir(&self.dir)
            .ok()?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter(|e| fresh.contains(&e.path()))
            .find_map(|e| {
                let name = RangeName::parse(e.file_name().to_str()?)?;
                (name.from == from && name.planned_to == planned_to && name.fp == fp)
                    .then(|| (name, e.path()))
            })
    }

    /// Deletes every regular file in the folder it can read, leaving symlinks
    /// and subfolders, and creates the folder if it is missing.
    pub(crate) fn wipe(&self) -> Result<()> {
        let _held = self.guard();
        self.ensure_dir()?;
        for entry in std::fs::read_dir(&self.dir)?.filter_map(|e| e.ok()) {
            if entry.file_type().is_ok_and(|t| t.is_file()) {
                self.delete(&entry.path());
            }
        }
        Ok(())
    }

    /// Deletes a cached file and drops it from `fresh`. Whether it succeeded.
    fn delete(&self, path: &Path) -> bool {
        let gone = remove_logged(&self.media, path);
        if gone {
            self.fresh
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(path);
        }
        gone
    }

    /// Deletes a segment file whose row is gone, a range file whose rows
    /// changed in its dependency interval, a file whose start is below
    /// `cutoff`, and any name that does not parse.
    pub(crate) fn reconcile(
        &self,
        pool: &Pool<SqliteConnectionManager>,
        cutoff: Option<i64>,
    ) -> Result<()> {
        #[cfg(test)]
        if self.fail_row_lookup.load(Ordering::SeqCst) {
            return self.reconcile_with(
                pool,
                cutoff,
                |_, _| Err(StorageError::Other("injected row lookup failure".into())),
                |_, _, _| Err(StorageError::Other("injected row lookup failure".into())),
            );
        }
        self.reconcile_with(pool, cutoff, live_keys, range_fingerprint)
    }

    pub(crate) fn reconcile_with<F, G>(
        &self,
        pool: &Pool<SqliteConnectionManager>,
        cutoff: Option<i64>,
        lookup: F,
        range_fp: G,
    ) -> Result<()>
    where
        F: FnOnce(&Connection, &[i64]) -> Result<HashSet<(i64, i64)>>,
        G: Fn(&Connection, i64, i64) -> Result<u64>,
    {
        let _held = self.guard();
        // `read_dir` follows a symlink, and an unparseable name is deleted, so a
        // linked folder would let this walk delete files elsewhere in the root.
        match std::fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(StorageError::Other(
                    "playback cache folder is a symlink".into(),
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        let entries = std::fs::read_dir(&self.dir)?;
        let mut keyed = Vec::new();
        let mut ranges: Vec<(RangeName, PathBuf)> = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            match entry.file_name().to_str().and_then(parse_any) {
                Some(CacheName::Segment { id, start }) => keyed.push(((id, start), entry.path())),
                Some(CacheName::Range(name)) => ranges.push((name, entry.path())),
                None => {
                    self.delete(&entry.path());
                }
            }
        }
        // The cutoff rule needs no database, so it runs before the lookup and
        // still holds when the lookup or `pool.get()` fails.
        keyed.retain(|((_, start), path)| {
            let expired = cutoff.is_some_and(|c| *start < c);
            if expired {
                self.delete(path);
            }
            !expired
        });
        ranges.retain(|(name, path)| {
            let expired = cutoff.is_some_and(|c| name.min_start < c);
            if expired {
                self.delete(path);
            }
            !expired
        });
        if keyed.is_empty() && ranges.is_empty() {
            return Ok(());
        }
        let conn = pool.get()?;
        if !keyed.is_empty() {
            let ids: Vec<i64> = keyed.iter().map(|((id, _), _)| *id).collect();
            let live = lookup(&conn, &ids)?;
            for ((id, start), path) in keyed {
                if !live.contains(&(id, start)) {
                    self.delete(&path);
                }
            }
        }
        for (name, path) in ranges {
            if range_fp(&conn, name.from, name.planned_to)? != name.fp {
                self.delete(&path);
            }
        }
        Ok(())
    }

    /// Deletes the oldest cached files by mtime until the folder holds at most
    /// `cap_bytes`, never `keep`, the file just written. Caller holds the lock.
    fn evict_to_cap(&self, keep: &Path) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let cap = self.cap_bytes.load(Ordering::Relaxed);
        let mut total = 0u64;
        let mut others: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
        for entry in entries.filter_map(|e| e.ok()) {
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            if entry.file_name().to_str().and_then(parse_any).is_none() {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            total += meta.len();
            if entry.path() != keep
                && let Ok(modified) = meta.modified()
            {
                others.push((modified, meta.len(), entry.path()));
            }
        }
        others.sort();
        for (_, len, path) in others {
            if total <= cap {
                break;
            }
            if self.delete(&path) {
                total -= len;
            }
        }
    }
}

fn live_audio_path(conn: &Connection, id: i64, start_ts: i64) -> Result<Option<String>> {
    match conn.query_row(
        "SELECT audio_path FROM audio_segments WHERE id = ?1 AND start_timestamp = ?2",
        params![id, start_ts],
        |r| r.get(0),
    ) {
        Ok(path) => Ok(Some(path)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn live_keys(conn: &Connection, ids: &[i64]) -> Result<HashSet<(i64, i64)>> {
    let mut live = HashSet::new();
    for chunk in ids.chunks(crate::retention::CLEANUP_BATCH_SIZE) {
        let marks = vec!["?"; chunk.len()].join(",");
        let sql = format!("SELECT id, start_timestamp FROM audio_segments WHERE id IN ({marks})");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        for row in rows {
            live.insert(row?);
        }
    }
    Ok(live)
}

/// Deletes through `MediaManager::delete_file`, which checks the path is
/// inside the data root.
/// Whether the delete succeeded.
fn remove_logged(media: &MediaManager, path: &Path) -> bool {
    match media.delete_file(path) {
        Ok(_) => true,
        Err(e) => {
            log::warn!("playback cache: failed to delete a file: {}", e.for_log());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback_timeline::{FADE_SAMPLES, GAP_MS, RANGE_MS, SCAN_MS, StopKind};
    use crate::playback_timeline::{SILENCE_MS, fingerprint};
    use crate::{AudioSegmentMetadata, Storage, StorageConfig};
    use std::os::unix::fs::MetadataExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn storage(pool_size: usize) -> (tempfile::TempDir, Storage) {
        let dir = tempfile::tempdir().unwrap();
        let s = Storage::open(StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size,
        })
        .await
        .unwrap();
        (dir, s)
    }

    async fn insert(s: &Storage, start: i64, audio_path: &str) -> i64 {
        s.insert_audio_segment(AudioSegmentMetadata {
            start_timestamp: start,
            end_timestamp: start + 30_000,
            source: "system".into(),
            audio_path: audio_path.into(),
            transcript: None,
            whisper_model: None,
            language: None,
        })
        .await
        .unwrap()
    }

    /// One second of silence at 48 kHz, counting each call.
    fn one_second(
        calls: &Arc<AtomicUsize>,
    ) -> impl FnOnce(&Path) -> std::result::Result<Vec<f32>, String> + Send + 'static {
        let calls = Arc::clone(calls);
        move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![0.0; 48_000])
        }
    }

    /// The size of a cached 1 s WAV: the header plus 48,000 16-bit samples.
    const ONE_SECOND_WAV: u64 = 44 + 96_000;

    fn cap_files(s: &Storage, n: u64) {
        s.playback
            .cap_bytes
            .store(n * ONE_SECOND_WAV, Ordering::SeqCst);
    }

    fn cache_files(s: &Storage) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(s.base_dir().join(SUBDIR))
            .map(|rd| {
                rd.map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn wav_header_is_44_bytes_pcm16_48k_mono() {
        let b = wav_bytes(&[0.0, 1.0, -1.0, 2.0]);
        assert_eq!(b.len(), 52);
        assert_eq!(&b[0..4], b"RIFF");
        assert_eq!(&b[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes([b[20], b[21]]), 1);
        assert_eq!(u16::from_le_bytes([b[22], b[23]]), 1);
        assert_eq!(u32::from_le_bytes([b[24], b[25], b[26], b[27]]), 48_000);
        assert_eq!(u16::from_le_bytes([b[34], b[35]]), 16);
        let samples: Vec<i16> = b[44..]
            .chunks(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(samples, vec![0, 32_767, -32_767, 32_767]);
    }

    #[test]
    fn cache_names_round_trip() {
        assert_eq!(
            parse_cache_name(&cache_name(42, 1_700_000_000_000)),
            Some((42, 1_700_000_000_000))
        );
    }

    #[test]
    fn parse_rejects_temp_and_foreign_names() {
        for name in [
            ".42-1.wav.tmp-1-0",
            "42-1.wav.tmp",
            "x-1.wav",
            "42.wav",
            "42-1.mp3",
            "042-1.wav",
            "42-+1.wav",
        ] {
            assert_eq!(parse_cache_name(name), None, "{name}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_returns_none_for_a_missing_row() {
        let (_d, s) = storage(2).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let r = s
            .prepare_playback(999, 1, one_second(&calls))
            .await
            .unwrap();
        assert_eq!(r, None);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_returns_none_for_a_start_mismatch() {
        let (_d, s) = storage(2).await;
        let id = insert(&s, 1_000, "audio/a.opus").await;
        let calls = Arc::new(AtomicUsize::new(0));
        let r = s
            .prepare_playback(id, 2_000, one_second(&calls))
            .await
            .unwrap();
        assert_eq!(r, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_writes_an_owner_only_wav_named_by_id_and_start() {
        let (_d, s) = storage(2).await;
        let id = insert(&s, 1_000, "audio/a.opus").await;
        let calls = Arc::new(AtomicUsize::new(0));
        let r = s
            .prepare_playback(id, 1_000, one_second(&calls))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            r.path,
            s.base_dir().join(SUBDIR).join(format!("{id}-1000.wav"))
        );
        assert_eq!(std::fs::metadata(&r.path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::metadata(s.base_dir().join(SUBDIR)).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(r.duration_ms, 1_000);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_replaces_a_symlinked_cached_wav() {
        let (_d, s) = storage(2).await;
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("x.wav");
        std::fs::write(&target, b"outside").unwrap();
        let before = std::fs::metadata(&target).unwrap().modified().unwrap();
        let id = insert(&s, 1_000, "audio/a.opus").await;
        let dir = s.base_dir().join(SUBDIR);
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join(format!("{id}-1000.wav"));
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let r = s
            .prepare_playback(id, 1_000, one_second(&calls))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.path, link);
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_file()
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"outside");
        assert_eq!(
            std::fs::metadata(&target).unwrap().modified().unwrap(),
            before
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_refuses_a_symlinked_cache_folder() {
        let (_d, s) = storage(2).await;
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), s.base_dir().join(SUBDIR)).unwrap();
        let id = insert(&s, 1_000, "audio/a.opus").await;
        let calls = Arc::new(AtomicUsize::new(0));
        assert!(
            s.prepare_playback(id, 1_000, one_second(&calls))
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_prepare_is_a_hit_with_the_same_duration() {
        let (_d, s) = storage(2).await;
        let id = insert(&s, 1_000, "audio/a.opus").await;
        let calls = Arc::new(AtomicUsize::new(0));
        let a = s
            .prepare_playback(id, 1_000, one_second(&calls))
            .await
            .unwrap();
        let b = s
            .prepare_playback(id, 1_000, one_second(&calls))
            .await
            .unwrap();
        assert_eq!(a, b);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hit_touches_mtime_so_a_replayed_file_survives_eviction() {
        let (_d, s) = storage(2).await;
        cap_files(&s, 8);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut rows = Vec::new();
        for i in 0..9 {
            let start = 1_000 * (i + 1);
            let id = insert(&s, start, &format!("audio/{i}.opus")).await;
            rows.push((id, start));
        }
        let base = std::time::SystemTime::now() - std::time::Duration::from_secs(1_000);
        for (n, (id, start)) in rows[..8].iter().enumerate() {
            let p = s
                .prepare_playback(*id, *start, one_second(&calls))
                .await
                .unwrap()
                .unwrap()
                .path;
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(base + std::time::Duration::from_secs(10 * n as u64))
                .unwrap();
        }
        let (a_id, a_start) = rows[0];
        s.prepare_playback(a_id, a_start, one_second(&calls))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 8);
        let (i_id, i_start) = rows[8];
        s.prepare_playback(i_id, i_start, one_second(&calls))
            .await
            .unwrap();
        let files = cache_files(&s);
        assert_eq!(files.len(), 8);
        assert!(files.contains(&cache_name(a_id, a_start)));
        assert!(!files.contains(&cache_name(rows[1].0, rows[1].1)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_byte_cap_keeps_eight_one_second_files() {
        let (_d, s) = storage(2).await;
        cap_files(&s, 8);
        let calls = Arc::new(AtomicUsize::new(0));
        for i in 0..10 {
            let start = 1_000 * (i + 1);
            let id = insert(&s, start, &format!("audio/{i}.opus")).await;
            s.prepare_playback(id, start, one_second(&calls))
                .await
                .unwrap();
        }
        assert_eq!(cache_files(&s).len(), 8);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_miss_evicts_as_many_files_as_the_cap_needs() {
        let (_d, s) = storage(2).await;
        let calls = Arc::new(AtomicUsize::new(0));
        for i in 0..4 {
            let start = 1_000 * (i + 1);
            let id = insert(&s, start, &format!("audio/{i}.opus")).await;
            s.prepare_playback(id, start, one_second(&calls))
                .await
                .unwrap();
        }
        cap_files(&s, 1);
        let id = insert(&s, 9_000, "audio/new.opus").await;
        s.prepare_playback(id, 9_000, one_second(&calls))
            .await
            .unwrap();
        assert_eq!(cache_files(&s), vec![cache_name(id, 9_000)]);
    }

    /// Sets the user-immutable flag on a file so its delete fails, and clears
    /// it on drop so the temp folder can go.
    struct Immutable(PathBuf);

    impl Immutable {
        #[allow(clippy::disallowed_methods, reason = "launches from a test process")]
        fn set(path: PathBuf) -> Self {
            let ok = std::process::Command::new("chflags")
                .arg("uchg")
                .arg(&path)
                .status()
                .unwrap()
                .success();
            assert!(ok, "chflags uchg failed");
            Self(path)
        }
    }

    impl Drop for Immutable {
        #[allow(clippy::disallowed_methods, reason = "launches from a test process")]
        fn drop(&mut self) {
            let _ = std::process::Command::new("chflags")
                .arg("nouchg")
                .arg(&self.0)
                .status();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_delete_does_not_stop_eviction() {
        let (_d, s) = storage(2).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let dir = s.base_dir().join(SUBDIR);
        let mut names = Vec::new();
        for (i, start) in [1_000i64, 40_000].into_iter().enumerate() {
            let id = insert(&s, start, &format!("audio/{i}.opus")).await;
            s.prepare_playback(id, start, one_second(&calls))
                .await
                .unwrap();
            let name = cache_name(id, start);
            let age = std::time::Duration::from_secs(100 - 10 * i as u64);
            std::fs::File::options()
                .write(true)
                .open(dir.join(&name))
                .unwrap()
                .set_modified(std::time::SystemTime::now() - age)
                .unwrap();
            names.push(name);
        }
        let _stuck = Immutable::set(dir.join(&names[0]));
        cap_files(&s, 2);
        let id = insert(&s, 80_000, "audio/new.opus").await;
        s.prepare_playback(id, 80_000, one_second(&calls))
            .await
            .unwrap();
        let mut want = vec![names[0].clone(), cache_name(id, 80_000)];
        want.sort();
        assert_eq!(cache_files(&s), want);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_foreign_file_neither_counts_nor_is_evicted() {
        let (_d, s) = storage(2).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let dir = s.base_dir().join(SUBDIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("notes.txt"),
            vec![0u8; 4 * ONE_SECOND_WAV as usize],
        )
        .unwrap();
        cap_files(&s, 2);
        let a = insert(&s, 1_000, "audio/a.opus").await;
        s.prepare_playback(a, 1_000, one_second(&calls))
            .await
            .unwrap();
        let b = insert(&s, 2_000, "audio/b.opus").await;
        s.prepare_playback(b, 2_000, one_second(&calls))
            .await
            .unwrap();
        assert_eq!(
            cache_files(&s),
            vec![
                cache_name(a, 1_000),
                cache_name(b, 2_000),
                "notes.txt".to_string()
            ]
        );
        let c = insert(&s, 3_000, "audio/c.opus").await;
        s.prepare_playback(c, 3_000, one_second(&calls))
            .await
            .unwrap();
        assert_eq!(
            cache_files(&s),
            vec![
                cache_name(b, 2_000),
                cache_name(c, 3_000),
                "notes.txt".to_string()
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_default_cap_is_64_mb() {
        let (_d, s) = storage(2).await;
        assert_eq!(
            s.playback.cap_bytes.load(Ordering::SeqCst),
            64 * 1024 * 1024
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_file_just_written_survives_a_cap_below_its_size() {
        let (_d, s) = storage(2).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let a = insert(&s, 1_000, "audio/a.opus").await;
        s.prepare_playback(a, 1_000, one_second(&calls))
            .await
            .unwrap();
        s.playback.cap_bytes.store(0, Ordering::SeqCst);
        let b = insert(&s, 2_000, "audio/b.opus").await;
        s.prepare_playback(b, 2_000, one_second(&calls))
            .await
            .unwrap();
        assert_eq!(cache_files(&s), vec![cache_name(b, 2_000)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_decode_failure_with_a_live_row_is_a_decode_error() {
        let (_d, s) = storage(2).await;
        let id = insert(&s, 1_000, "audio/a.opus").await;
        let r = s
            .prepare_playback(id, 1_000, |_| Err("bad".to_string()))
            .await;
        assert!(matches!(r, Err(StorageError::Decode(m)) if m == "bad"));
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_write_returns_an_error_and_caches_nothing() {
        let (_d, s) = storage(2).await;
        let id = insert(&s, 1_000, "audio/a.opus").await;
        let dir = s.base_dir().join(SUBDIR);
        std::fs::create_dir_all(&dir).unwrap();
        // A directory where the first temp file would go makes its write fail.
        let tmp = dir.join(format!(".{id}-1000.wav.tmp-{}-0", std::process::id()));
        std::fs::create_dir(&tmp).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let r = s.prepare_playback(id, 1_000, one_second(&calls)).await;
        assert!(r.is_err());
        assert!(!dir.join(cache_name(id, 1_000)).exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cached_wav_is_not_served_after_its_row_is_deleted() {
        let (_d, s) = storage(2).await;
        let id = insert(&s, 1_000, "audio/a.opus").await;
        let calls = Arc::new(AtomicUsize::new(0));
        s.prepare_playback(id, 1_000, one_second(&calls))
            .await
            .unwrap()
            .unwrap();
        let c = rusqlite::Connection::open(s.base_dir().join("chronicle.db")).unwrap();
        c.execute("DELETE FROM audio_segments WHERE id = ?1", [id])
            .unwrap();
        let r = s
            .prepare_playback(id, 1_000, one_second(&calls))
            .await
            .unwrap();
        assert_eq!(r, None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_symlink_at_the_temp_name_is_not_followed() {
        let (_d, s) = storage(2).await;
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("victim");
        std::fs::write(&target, b"outside").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let id = insert(&s, 1_000, "audio/a.opus").await;
        let dir = s.base_dir().join(SUBDIR);
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join(format!(".{id}-1000.wav.tmp-{}-0", std::process::id()));
        std::os::unix::fs::symlink(&target, &tmp).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        assert!(
            s.prepare_playback(id, 1_000, one_second(&calls))
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"outside");
        assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o777, 0o644);
        assert!(!dir.join(cache_name(id, 1_000)).exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wipe_removes_cached_temp_and_foreign_files() {
        let (_d, s) = storage(2).await;
        let id = insert(&s, 1_000, "audio/a.opus").await;
        let calls = Arc::new(AtomicUsize::new(0));
        s.prepare_playback(id, 1_000, one_second(&calls))
            .await
            .unwrap()
            .unwrap();
        let dir = s.base_dir().join(SUBDIR);
        std::fs::write(dir.join(".1-1.wav.tmp-1-0"), b"x").unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        s.wipe_playback_cache().await.unwrap();
        assert!(dir.is_dir());
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wipe_creates_the_folder_owner_only() {
        let (_d, s) = storage(2).await;
        s.wipe_playback_cache().await.unwrap();
        let dir = s.base_dir().join(SUBDIR);
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_decode_failure_after_the_row_is_deleted_returns_none() {
        let (_d, s) = storage(2).await;
        let id = insert(&s, 1_000, "audio/a.opus").await;
        let db = s.base_dir().join("chronicle.db");
        let r = s
            .prepare_playback(id, 1_000, move |_| {
                let c = rusqlite::Connection::open(&db).unwrap();
                c.execute("DELETE FROM audio_segments WHERE id = ?1", [id])
                    .unwrap();
                Err("gone".to_string())
            })
            .await
            .unwrap();
        assert_eq!(r, None);
    }
    const DAY_MS: i64 = 86_400_000;

    fn now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    /// An aged row (100 days old, `n` ms apart) with a small Opus file under
    /// `<base>/audio/`.
    async fn aged_with_opus(s: &Storage, n: i64) -> (i64, i64) {
        let start = now_ms() - 100 * DAY_MS + n;
        let dir = s.base_dir().join("audio");
        std::fs::create_dir_all(&dir).unwrap();
        let opus = dir.join(format!("{n}.opus"));
        s.media_manager().write_file(&opus, b"opus").unwrap();
        let id = insert(s, start, opus.to_str().unwrap()).await;
        (id, start)
    }

    async fn retention(s: &Storage, days: &str) {
        s.set_config("retention_days", days).await.unwrap();
    }

    fn direct(s: &Storage) -> rusqlite::Connection {
        rusqlite::Connection::open(s.base_dir().join("chronicle.db")).unwrap()
    }

    fn row_count(s: &Storage) -> i64 {
        direct(s)
            .query_row("SELECT COUNT(*) FROM audio_segments", [], |r| r.get(0))
            .unwrap()
    }

    async fn prepared(s: &Storage, id: i64, start: i64) {
        let calls = Arc::new(AtomicUsize::new(0));
        s.prepare_playback(id, start, one_second(&calls))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_deletes_a_wav_whose_row_is_gone() {
        let (_d, s) = storage(2).await;
        let start = now_ms();
        let id = insert(&s, start, "audio/a.opus").await;
        prepared(&s, id, start).await;
        direct(&s)
            .execute("DELETE FROM audio_segments WHERE id = ?1", [id])
            .unwrap();
        s.playback.reconcile(&s.pool, None).unwrap();
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_deletes_a_wav_below_the_cutoff_even_with_a_live_row() {
        let (_d, s) = storage(2).await;
        let id = insert(&s, 1_000, "audio/a.opus").await;
        prepared(&s, id, 1_000).await;
        s.playback.reconcile(&s.pool, Some(2_000)).unwrap();
        assert!(cache_files(&s).is_empty());
        assert_eq!(row_count(&s), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_keeps_a_live_wav_when_retention_is_disabled() {
        let (_d, s) = storage(2).await;
        retention(&s, "0").await;
        let (id, start) = aged_with_opus(&s, 0).await;
        prepared(&s, id, start).await;
        let stats = s
            .run_cleanup(crate::test_support::trusted_reading(&s).await)
            .await
            .unwrap();
        assert_eq!(stats.outcome, crate::CleanupOutcome::Disabled);
        assert_eq!(cache_files(&s).len(), 1);
        direct(&s)
            .execute("DELETE FROM audio_segments WHERE id = ?1", [id])
            .unwrap();
        s.run_cleanup(crate::test_support::trusted_reading(&s).await)
            .await
            .unwrap();
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_keeps_a_live_wav_when_retention_is_invalid() {
        let (_d, s) = storage(2).await;
        // set_config refuses this value, so write it the way a hand edit would.
        direct(&s)
            .execute(
                "INSERT OR REPLACE INTO config (key, value) VALUES ('retention_days', 'abc')",
                [],
            )
            .unwrap();
        let (id, start) = aged_with_opus(&s, 0).await;
        prepared(&s, id, start).await;
        let stats = s
            .run_cleanup(crate::test_support::trusted_reading(&s).await)
            .await
            .unwrap();
        assert_eq!(stats.outcome, crate::CleanupOutcome::ConfigInvalid);
        assert_eq!(cache_files(&s).len(), 1);
        direct(&s)
            .execute("DELETE FROM audio_segments WHERE id = ?1", [id])
            .unwrap();
        s.run_cleanup(crate::test_support::trusted_reading(&s).await)
            .await
            .unwrap();
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_refuses_a_symlinked_cache_folder() {
        let (_d, s) = storage(2).await;
        retention(&s, "30").await;
        let audio = s.base_dir().join("audio");
        std::fs::create_dir_all(&audio).unwrap();
        let recording = audio.join("1733000000000_7.opus");
        std::fs::write(&recording, b"opus").unwrap();
        std::os::unix::fs::symlink(&audio, s.base_dir().join(SUBDIR)).unwrap();
        assert!(s.playback.reconcile(&s.pool, None).is_err());
        s.run_cleanup(crate::test_support::trusted_reading(&s).await)
            .await
            .unwrap();
        assert!(recording.exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_deletes_a_wav_whose_id_now_has_another_start() {
        let (_d, s) = storage(2).await;
        let start = now_ms();
        let id = insert(&s, start, "audio/a.opus").await;
        prepared(&s, id, start).await;
        direct(&s)
            .execute(
                "UPDATE audio_segments SET start_timestamp = ?1 WHERE id = ?2",
                [start + 1, id],
            )
            .unwrap();
        s.playback.reconcile(&s.pool, None).unwrap();
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_deletes_unparseable_names() {
        let (_d, s) = storage(2).await;
        let dir = s.base_dir().join(SUBDIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        std::fs::write(dir.join(".1-1.wav.tmp-1-0"), b"x").unwrap();
        std::fs::write(dir.join("r-1-2-3-4-00000000deadbeef.wav"), b"x").unwrap();
        s.playback.reconcile(&s.pool, None).unwrap();
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_ordinary_cleanup_deletes_the_expired_wav() {
        let (_d, s) = storage(2).await;
        retention(&s, "30").await;
        let (id, start) = aged_with_opus(&s, 0).await;
        prepared(&s, id, start).await;
        let stats = s
            .run_cleanup(crate::test_support::trusted_reading(&s).await)
            .await
            .unwrap();
        assert_eq!(stats.audio_segments_deleted, 1);
        assert!(cache_files(&s).is_empty());
    }

    /// Forever ends the run at check 1. The 7 days that follow at check 2 must
    /// not reach the reconcile either, or it would drop the kept row's WAV.
    #[tokio::test(flavor = "multi_thread")]
    async fn forever_during_a_run_keeps_the_wav_when_a_shorter_period_follows() {
        let (_d, s) = storage(2).await;
        retention(&s, "30").await;
        let row = aged_with_opus(&s, 0).await;
        prepared(&s, row.0, row.1).await;
        let db = s.base_dir().join("chronicle.db");
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let stop: crate::StopSignal = Arc::new(move || {
            let value = match calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => "0",
                _ => "7",
            };
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute(
                "UPDATE config SET value = ?1 WHERE key = 'retention_days'",
                [value],
            )
            .unwrap();
            false
        });
        s.run_cleanup_interruptible(stop, crate::test_support::trusted_reading(&s).await)
            .await
            .unwrap();
        assert_eq!(row_count(&s), 1);
        assert_eq!(cache_files(&s).len(), 1);
    }

    /// The reconcile must not use the cutoff the run started with. It would
    /// drop the WAV of a row that the new period keeps.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_longer_period_set_during_a_run_keeps_the_wav_of_a_kept_row() {
        let (_d, s) = storage(2).await;
        retention(&s, "30").await;
        let total = crate::retention::CLEANUP_BATCH_SIZE as i64 + 1;
        let mut newest = (0, 0);
        for n in 0..total {
            newest = aged_with_opus(&s, n).await;
        }
        prepared(&s, newest.0, newest.1).await;
        let db = s.base_dir().join("chronicle.db");
        // Once the first audio batch has committed, sets a longer period.
        let stop: crate::StopSignal = Arc::new(move || {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute(
                "UPDATE config SET value = '365' WHERE key = 'retention_days'
                 AND (SELECT COUNT(*) FROM audio_segments) < ?1",
                [total],
            )
            .unwrap();
            false
        });
        s.run_cleanup_interruptible(stop, crate::test_support::trusted_reading(&s).await)
            .await
            .unwrap();
        assert_eq!(row_count(&s), 1);
        assert_eq!(cache_files(&s).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_interrupted_cleanup_still_reconciles() {
        let (_d, s) = storage(2).await;
        retention(&s, "30").await;
        let total = crate::retention::CLEANUP_BATCH_SIZE as i64 + 1;
        let mut oldest = None;
        for n in 0..total {
            let row = aged_with_opus(&s, n).await;
            oldest.get_or_insert(row);
        }
        let (id, start) = oldest.unwrap();
        prepared(&s, id, start).await;
        let db = s.base_dir().join("chronicle.db");
        // True once the first audio batch has committed.
        let stop: crate::StopSignal = Arc::new(move || {
            let c = rusqlite::Connection::open(&db).unwrap();
            let left: i64 = c
                .query_row("SELECT COUNT(*) FROM audio_segments", [], |r| r.get(0))
                .unwrap();
            left < total
        });
        let stats = s
            .run_cleanup_interruptible(stop, crate::test_support::trusted_reading(&s).await)
            .await
            .unwrap();
        assert_eq!(stats.outcome, crate::CleanupOutcome::StopObserved);
        let still: i64 = direct(&s)
            .query_row(
                "SELECT COUNT(*) FROM audio_segments WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(still, 0);
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_row_delete_still_removes_expired_wavs() {
        let (_d, s) = storage(2).await;
        retention(&s, "30").await;
        let (id, start) = aged_with_opus(&s, 0).await;
        prepared(&s, id, start).await;
        direct(&s)
            .execute_batch(
                "CREATE TRIGGER block_audio_delete BEFORE DELETE ON audio_segments \
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END",
            )
            .unwrap();
        assert!(
            s.run_cleanup(crate::test_support::trusted_reading(&s).await)
                .await
                .is_err()
        );
        assert_eq!(row_count(&s), 1);
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_wav_unlink_failure_is_retried_by_the_next_run() {
        let (_d, s) = storage(2).await;
        retention(&s, "30").await;
        let (id, start) = aged_with_opus(&s, 0).await;
        prepared(&s, id, start).await;
        let dir = s.base_dir().join(SUBDIR);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let first = s
            .run_cleanup(crate::test_support::trusted_reading(&s).await)
            .await;
        let left = cache_files(&s).len();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(first.is_ok());
        assert_eq!(left, 1);
        s.run_cleanup(crate::test_support::trusted_reading(&s).await)
            .await
            .unwrap();
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reconcile_failure_does_not_hide_the_cleanup_result() {
        let (_d, s) = storage(2).await;
        retention(&s, "30").await;
        let (id, start) = aged_with_opus(&s, 0).await;
        prepared(&s, id, start).await;
        let dir = s.base_dir().join(SUBDIR);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, b"not a folder").unwrap();
        let stats = s
            .run_cleanup(crate::test_support::trusted_reading(&s).await)
            .await
            .unwrap();
        assert_eq!(stats.audio_segments_deleted, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_lookup_failure_still_applies_the_cutoff_and_is_retried() {
        let (_d, s) = storage(2).await;
        retention(&s, "30").await;
        let (aged, aged_start) = aged_with_opus(&s, 0).await;
        prepared(&s, aged, aged_start).await;
        // A recent WAV whose row is gone: only the row lookup can remove it.
        let recent_start = now_ms();
        let recent = insert(&s, recent_start, "audio/recent.opus").await;
        prepared(&s, recent, recent_start).await;
        direct(&s)
            .execute("DELETE FROM audio_segments WHERE id = ?1", [recent])
            .unwrap();

        s.playback.fail_row_lookup.store(true, Ordering::SeqCst);
        let stats = s
            .run_cleanup(crate::test_support::trusted_reading(&s).await)
            .await
            .unwrap();
        assert_eq!(stats.audio_segments_deleted, 1);
        assert_eq!(cache_files(&s), vec![cache_name(recent, recent_start)]);

        s.playback.fail_row_lookup.store(false, Ordering::SeqCst);
        s.run_cleanup(crate::test_support::trusted_reading(&s).await)
            .await
            .unwrap();
        assert!(cache_files(&s).is_empty());
    }

    /// Runs `prepare_playback` on the aged row with a decoder that signals
    /// `entered`, waits on `barrier`, then runs `after`.
    fn held_prepare(
        s: &Arc<Storage>,
        id: i64,
        start: i64,
        barrier: &Arc<std::sync::Barrier>,
        after: impl FnOnce(&Path) -> std::result::Result<Vec<f32>, String> + Send + 'static,
    ) -> (
        std::sync::mpsc::Receiver<()>,
        tokio::task::JoinHandle<Result<Option<PreparedPlayback>>>,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        let barrier = Arc::clone(barrier);
        let s = Arc::clone(s);
        let task = tokio::spawn(async move {
            s.prepare_playback(id, start, move |p| {
                tx.send(()).unwrap();
                barrier.wait();
                after(p)
            })
            .await
        });
        (rx, task)
    }

    async fn wait_entered(rx: std::sync::mpsc::Receiver<()>) {
        tokio::task::spawn_blocking(move || rx.recv().unwrap())
            .await
            .unwrap();
    }

    async fn release(barrier: &Arc<std::sync::Barrier>) {
        let b = Arc::clone(barrier);
        tokio::task::spawn_blocking(move || {
            b.wait();
        })
        .await
        .unwrap();
    }

    /// Whether the rows were purged within 5 s. The caller releases the
    /// barrier before asserting this, so a failure cannot leave the decoder
    /// parked and hang the runtime's shutdown.
    async fn rows_gone_within_5s(s: &Storage) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while row_count(s) > 0 {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        true
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_prepare_racing_a_purge_leaves_no_wav() {
        let (_d, s) = storage(3).await;
        let s = Arc::new(s);
        retention(&s, "30").await;
        let (id, start) = aged_with_opus(&s, 0).await;
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (entered, prepare) = held_prepare(&s, id, start, &barrier, |_| Ok(vec![0.0; 48_000]));
        wait_entered(entered).await;
        let s2 = Arc::clone(&s);
        let cleanup = tokio::spawn(async move {
            s2.run_cleanup(crate::test_support::trusted_reading(&s2).await)
                .await
        });
        let gone = rows_gone_within_5s(&s).await;
        release(&barrier).await;
        assert!(gone, "rows never purged");
        prepare.await.unwrap().unwrap();
        cleanup.await.unwrap().unwrap();
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_decode_after_the_purge_deleted_the_file_returns_none() {
        let (_d, s) = storage(3).await;
        let s = Arc::new(s);
        retention(&s, "30").await;
        let (id, start) = aged_with_opus(&s, 0).await;
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (entered, prepare) = held_prepare(&s, id, start, &barrier, |p| {
            std::fs::read(p)
                .map(|_| vec![0.0; 48_000])
                .map_err(|e| e.to_string())
        });
        wait_entered(entered).await;
        let s2 = Arc::clone(&s);
        let cleanup = tokio::spawn(async move {
            s2.run_cleanup(crate::test_support::trusted_reading(&s2).await)
                .await
        });
        let gone = rows_gone_within_5s(&s).await;
        release(&barrier).await;
        assert!(gone, "rows never purged");
        assert_eq!(prepare.await.unwrap().unwrap(), None);
        cleanup.await.unwrap().unwrap();
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_and_cleanup_finish_with_one_pooled_connection() {
        let (_d, s) = storage(1).await;
        let s = Arc::new(s);
        retention(&s, "30").await;
        aged_with_opus(&s, 0).await;
        let live_start = now_ms();
        let live = insert(&s, live_start, "audio/live.opus").await;

        let barrier_a = Arc::new(std::sync::Barrier::new(2));
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let stop: crate::StopSignal = {
            let barrier_a = Arc::clone(&barrier_a);
            let held_tx = std::sync::Mutex::new(held_tx);
            Arc::new(move || {
                if first.swap(false, Ordering::SeqCst) {
                    held_tx.lock().unwrap().send(()).unwrap();
                    barrier_a.wait();
                }
                false
            })
        };
        let s2 = Arc::clone(&s);
        let cleanup = tokio::spawn(async move {
            s2.run_cleanup_interruptible(stop, crate::test_support::trusted_reading(&s2).await)
                .await
        });
        wait_entered(held_rx).await;

        let s3 = Arc::clone(&s);
        let calls = Arc::new(AtomicUsize::new(0));
        let decode = one_second(&calls);
        let prepare =
            tokio::spawn(async move { s3.prepare_playback(live, live_start, decode).await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        release(&barrier_a).await;

        let both = async {
            cleanup.await.unwrap().unwrap();
            prepare.await.unwrap().unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), both)
            .await
            .expect("prepare and cleanup deadlocked");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_decode_blocked_prepare_and_cleanup_both_finish() {
        let (_d, s) = storage(1).await;
        let s = Arc::new(s);
        retention(&s, "30").await;
        let (id, start) = aged_with_opus(&s, 0).await;
        let barrier_b = Arc::new(std::sync::Barrier::new(2));
        let (entered, prepare) = held_prepare(&s, id, start, &barrier_b, |_| Ok(vec![0.0; 48_000]));
        wait_entered(entered).await;
        let s2 = Arc::clone(&s);
        let cleanup = tokio::spawn(async move {
            s2.run_cleanup(crate::test_support::trusted_reading(&s2).await)
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        release(&barrier_b).await;
        let both = async {
            prepare.await.unwrap().unwrap();
            cleanup.await.unwrap().unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), both)
            .await
            .expect("prepare and cleanup deadlocked");
        assert!(cache_files(&s).is_empty());
    }

    fn range(min_start: i64, from: i64, planned_to: i64, to: i64, fp: u64) -> RangeName {
        RangeName {
            min_start,
            from,
            planned_to,
            to,
            fp,
        }
    }

    const EDGES: [i64; 4] = [i64::MIN, -1, 0, i64::MAX];

    #[test]
    fn range_fields_read_any_i64_in_every_position() {
        for v in EDGES {
            for pos in 0..4 {
                let mut nums = [7i64; 4];
                nums[pos] = v;
                let body = format!(
                    "{}-{}-{}-{}-{:016x}",
                    nums[0], nums[1], nums[2], nums[3], 0xabcu64
                );
                assert_eq!(range_fields(&body), Some((nums, 0xabc)), "{body}");
            }
        }
    }

    #[test]
    fn range_names_round_trip_at_the_ends_of_i64() {
        for (min_start, from, to, planned_to) in [
            (i64::MIN, i64::MIN, -1, 0),
            (-1, -1, 0, i64::MAX),
            (0, i64::MIN, -1, -1),
            (i64::MAX, 0, i64::MAX, i64::MAX),
        ] {
            let n = range(min_start, from, planned_to, to, u64::MAX);
            assert_eq!(
                RangeName::parse(&n.file_name()),
                Some(n),
                "{}",
                n.file_name()
            );
        }
    }

    #[test]
    fn range_names_with_a_doubled_sign_are_rejected() {
        let fp = format!("{:016x}", 1u64);
        for body in [
            format!("--5-0-10-10-{fp}"),
            format!("5--0-10-10-{fp}"),
            format!("5---1-10-10-{fp}"),
            format!("-0-0-10-10-{fp}"),
            format!("5-0-10-10--{fp}"),
            format!("5-0-10-10-{fp}-"),
        ] {
            assert_eq!(RangeName::parse(&format!("r-{body}.wav")), None, "{body}");
        }
    }

    #[test]
    fn range_names_round_trip() {
        let n = range(1, 2, 60_002, 30_002, 0xdead_beef);
        assert_eq!(n.file_name(), "r-1-2-60002-30002-00000000deadbeef.wav");
        assert_eq!(RangeName::parse(&n.file_name()), Some(n));
    }

    #[test]
    fn range_parse_rejects_names_it_would_not_write() {
        for name in [
            "r-1-2-3-3-00000000deadbeef",
            "r-1-2-3-3-00000000DEADBEEF.wav",
            "r-1-2-3-3-deadbeef.wav",
            "r-1-2-3-4-00000000deadbeef.wav",
            "r-1-3-3-3-00000000deadbeef.wav",
            "r-01-2-3-3-00000000deadbeef.wav",
            "r---1-2-3-3-00000000deadbeef.wav",
            "r-1-2-3-00000000deadbeef.wav",
            ".r-1-2-3-3-00000000deadbeef.wav.tmp-1-0",
        ] {
            assert_eq!(RangeName::parse(name), None, "{name}");
        }
    }

    async fn insert_row(s: &Storage, start: i64, end: i64, source: &str) -> i64 {
        s.insert_audio_segment(AudioSegmentMetadata {
            start_timestamp: start,
            end_timestamp: end,
            source: source.into(),
            audio_path: format!("audio/{source}-{start}.opus"),
            transcript: None,
            whisper_model: None,
            language: None,
        })
        .await
        .unwrap()
    }

    /// A range file written by hand, fingerprinted over the rows that overlap
    /// its dependency interval.
    fn write_range(
        s: &Storage,
        keys: &[(i64, i64)],
        from: i64,
        planned_to: i64,
        to: i64,
    ) -> String {
        let dir = s.base_dir().join(SUBDIR);
        std::fs::create_dir_all(&dir).unwrap();
        let min_start = keys.iter().map(|k| k.1).min().unwrap();
        let name = range(
            min_start,
            from,
            planned_to,
            to,
            fingerprint(keys.iter().copied()),
        )
        .file_name();
        std::fs::write(dir.join(&name), wav_bytes(&[0.0; 48])).unwrap();
        name
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_keeps_a_range_whose_rows_are_unchanged() {
        let (_d, s) = storage(2).await;
        let a = insert_row(&s, 1_000, 31_000, "system").await;
        let name = write_range(&s, &[(a, 1_000)], 1_000, 31_000, 31_000);
        s.playback.reconcile(&s.pool, None).unwrap();
        assert_eq!(cache_files(&s), vec![name]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_deletes_a_range_after_a_row_in_it_is_purged() {
        let (_d, s) = storage(2).await;
        let a = insert_row(&s, 1_000, 31_000, "system").await;
        write_range(&s, &[(a, 1_000)], 1_000, 31_000, 31_000);
        direct(&s)
            .execute("DELETE FROM audio_segments WHERE id = ?1", [a])
            .unwrap();
        s.playback.reconcile(&s.pool, None).unwrap();
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_deletes_a_range_after_a_row_lands_in_its_interval() {
        let (_d, s) = storage(2).await;
        let a = insert_row(&s, 1_000, 31_000, "system").await;
        write_range(&s, &[(a, 1_000)], 1_000, 31_000, 31_000);
        insert_row(
            &s,
            31_000 + SILENCE_MS + GAP_MS - 1_000,
            31_000 + SILENCE_MS + GAP_MS + 29_000,
            "mic",
        )
        .await;
        s.playback.reconcile(&s.pool, None).unwrap();
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_ignores_a_row_past_the_interval() {
        let (_d, s) = storage(2).await;
        let a = insert_row(&s, 1_000, 31_000, "system").await;
        let name = write_range(&s, &[(a, 1_000)], 1_000, 31_000, 31_000);
        insert_row(
            &s,
            31_000 + SILENCE_MS + GAP_MS,
            61_000 + SILENCE_MS + GAP_MS,
            "mic",
        )
        .await;
        s.playback.reconcile(&s.pool, None).unwrap();
        assert_eq!(cache_files(&s), vec![name]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_cutoff_deletes_an_expired_range_when_the_row_query_fails() {
        let (_d, s) = storage(2).await;
        let a = insert_row(&s, 1_000, 31_000, "system").await;
        let b = insert_row(&s, 900_000, 930_000, "system").await;
        write_range(&s, &[(a, 1_000)], 1_000, 31_000, 31_000);
        let kept = write_range(&s, &[(b, 900_000)], 900_000, 930_000, 930_000);
        s.playback.fail_row_lookup.store(true, Ordering::SeqCst);
        assert!(s.playback.reconcile(&s.pool, Some(500_000)).is_err());
        s.playback.fail_row_lookup.store(false, Ordering::SeqCst);
        assert_eq!(cache_files(&s), vec![kept]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_byte_cap_counts_range_files() {
        let (_d, s) = storage(2).await;
        let a = insert_row(&s, 1_000, 31_000, "system").await;
        write_range(&s, &[(a, 1_000)], 1_000, 31_000, 31_000);
        cap_files(&s, 1);
        let calls = Arc::new(AtomicUsize::new(0));
        let id = insert(&s, 100_000, "audio/x.opus").await;
        s.prepare_playback(id, 100_000, one_second(&calls))
            .await
            .unwrap();
        assert_eq!(cache_files(&s), vec![cache_name(id, 100_000)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_silence_cut_range_keeps_its_fingerprint_through_planned_to() {
        let (_d, s) = storage(2).await;
        let a = insert_row(&s, 1_000, 31_000, "system").await;
        let b = insert_row(&s, 31_000, 61_000, "system").await;
        let c = insert_row(&s, 100_000, 130_000, "mic").await;
        let keys = [(a, 1_000), (b, 31_000), (c, 100_000)];
        let name = write_range(&s, &keys, 1_000, 61_000, 20_000);
        s.playback.reconcile(&s.pool, None).unwrap();
        assert_eq!(cache_files(&s), vec![name]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_silence_cut_range_goes_when_a_row_lands_before_planned_to_plus_60_s() {
        let (_d, s) = storage(2).await;
        let a = insert_row(&s, 1_000, 31_000, "system").await;
        let b = insert_row(&s, 31_000, 61_000, "system").await;
        write_range(&s, &[(a, 1_000), (b, 31_000)], 1_000, 61_000, 20_000);
        insert_row(&s, 100_000, 130_000, "mic").await;
        s.playback.reconcile(&s.pool, None).unwrap();
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_that_starts_before_from_counts_toward_the_fingerprint() {
        let (_d, s) = storage(2).await;
        let a = insert_row(&s, 30_001, 60_001, "system").await;
        let b = insert_row(&s, 60_001, 90_001, "system").await;
        let name = write_range(&s, &[(a, 30_001), (b, 60_001)], 60_000, 90_001, 90_001);
        s.playback.reconcile(&s.pool, None).unwrap();
        assert_eq!(cache_files(&s), vec![name]);
        direct(&s)
            .execute("DELETE FROM audio_segments WHERE id = ?1", [a])
            .unwrap();
        s.playback.reconcile(&s.pool, None).unwrap();
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_that_ends_at_from_does_not_count() {
        let (_d, s) = storage(2).await;
        let b = insert_row(&s, 60_000, 90_000, "system").await;
        let name = write_range(&s, &[(b, 60_000)], 60_000, 90_000, 90_000);
        insert_row(&s, 40_000, 60_000, "mic").await;
        s.playback.reconcile(&s.pool, None).unwrap();
        assert_eq!(cache_files(&s), vec![name]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_range_cutoff_uses_min_start_not_from() {
        let (_d, s) = storage(2).await;
        let a = insert_row(&s, 50_000, 80_000, "system").await;
        let b = insert_row(&s, 80_000, 110_000, "system").await;
        write_range(&s, &[(a, 50_000), (b, 80_000)], 60_000, 110_000, 110_000);
        s.playback.fail_row_lookup.store(true, Ordering::SeqCst);
        assert!(s.playback.reconcile(&s.pool, Some(55_000)).is_ok());
        s.playback.fail_row_lookup.store(false, Ordering::SeqCst);
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_whose_min_start_equals_the_cutoff_stays() {
        let (_d, s) = storage(2).await;
        let a = insert_row(&s, 50_000, 80_000, "system").await;
        let name = write_range(&s, &[(a, 50_000)], 50_000, 80_000, 80_000);
        s.playback.reconcile(&s.pool, Some(50_000)).unwrap();
        assert_eq!(cache_files(&s), vec![name]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ranges_that_share_or_overlap_an_interval_all_stay() {
        let (_d, s) = storage(2).await;
        let a = insert_row(&s, 1_000, 31_000, "system").await;
        let b = insert_row(&s, 31_000, 61_000, "system").await;
        let c = insert_row(&s, 61_000, 91_000, "system").await;
        let all = [(a, 1_000), (b, 31_000), (c, 61_000)];
        let mut names = vec![
            write_range(&s, &all, 1_000, 61_000, 61_000),
            write_range(&s, &all, 1_000, 61_000, 40_000),
            write_range(&s, &all, 31_000, 91_000, 91_000),
        ];
        names.sort();
        s.playback.reconcile(&s.pool, None).unwrap();
        assert_eq!(cache_files(&s), names);
    }

    const T: i64 = 1_700_000_000_000;

    fn by_path(
        calls: &Arc<AtomicUsize>,
    ) -> impl Fn(&Path) -> std::result::Result<Vec<f32>, String> + Send + Sync + 'static {
        let calls = Arc::clone(calls);
        move |p: &Path| {
            calls.fetch_add(1, Ordering::SeqCst);
            let stem = p.file_stem().unwrap().to_str().unwrap();
            let mut parts = stem.split('-');
            let kind = parts.next().unwrap();
            let ms: usize = parts.next().unwrap().parse().unwrap();
            match kind {
                "loud" => Ok(vec![0.1; ms * 48]),
                "quiet" => Ok(vec![0.0; ms * 48]),
                "rise" => Ok((0..ms * 48)
                    .map(|i| if i < ms * 24 { 0.0 } else { 0.1 })
                    .collect()),
                _ => Err(format!("cannot decode {stem}")),
            }
        }
    }

    async fn seg(s: &Storage, kind: &str, start: i64, ms: i64, source: &str) -> i64 {
        s.insert_audio_segment(AudioSegmentMetadata {
            start_timestamp: start,
            end_timestamp: start + ms,
            source: source.into(),
            audio_path: format!("audio/{kind}-{ms}-{start}.opus"),
            transcript: None,
            whisper_model: None,
            language: None,
        })
        .await
        .unwrap()
    }

    async fn prep(s: &Storage, from: i64, calls: &Arc<AtomicUsize>) -> PreparedRange {
        s.prepare_playback_range(from, by_path(calls))
            .await
            .unwrap()
    }

    fn inode(path: &Path) -> u64 {
        std::fs::metadata(path).unwrap().ino()
    }

    fn samples(path: &Path) -> Vec<f32> {
        std::fs::read(path).unwrap()[44..]
            .chunks(2)
            .map(|c| f32::from(i16::from_le_bytes([c[0], c[1]])) / 32_767.0)
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_mixes_both_sources_at_their_starts() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 30_000, 30_000, "system").await;
        seg(&s, "loud", T + 12_345, 30_000, "mic").await;
        let p = prep(&s, T, &c).await;
        let r = p.range.unwrap();
        assert_eq!((r.from_ms, r.to_ms), (T, T + RANGE_MS));
        let x = samples(&r.path);
        assert!((x[12_000 * 48] - 0.1).abs() < 0.001);
        assert!((x[12_500 * 48] - 0.2).abs() < 0.001);
        assert_eq!(p.stop.unwrap().kind, StopKind::End);
        assert_eq!(p.run.unwrap().start, T);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_before_any_audio_is_a_gap_stop_at_the_first_start() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let p = prep(&s, T - 100_000, &c).await;
        assert_eq!((p.range, p.run), (None, None));
        let stop = p.stop.unwrap();
        assert_eq!(
            (stop.kind, stop.resume_at, stop.resume_found),
            (StopKind::Gap, Some(T), true)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_past_all_audio_is_an_end_stop() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let p = prep(&s, T + 30_000, &c).await;
        assert_eq!(p.range, None);
        assert_eq!(p.stop.unwrap().kind, StopKind::End);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_gap_over_10_s_ends_the_range_with_a_gap_stop() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 30_000 + GAP_MS + 1, 30_000, "system").await;
        let p = prep(&s, T, &c).await;
        assert_eq!(p.range.unwrap().to_ms, T + 30_000);
        let stop = p.stop.unwrap();
        assert_eq!(
            (stop.kind, stop.resume_at),
            (StopKind::Gap, Some(T + 30_000 + GAP_MS + 1))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_gap_of_10_s_plays_as_silence() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 20_000, "system").await;
        seg(&s, "loud", T + 20_000 + GAP_MS, 30_000, "system").await;
        let p = prep(&s, T, &c).await;
        let r = p.range.unwrap();
        assert_eq!(r.to_ms, T + RANGE_MS);
        let x = samples(&r.path);
        assert_eq!(x[25_000 * 48], 0.0);
        assert!((x[31_000 * 48] - 0.1).abs() < 0.001);
    }

    /// 20 s loud, 90 s quiet, 30 s loud.
    async fn loud_quiet_loud(s: &Storage) {
        seg(s, "loud", T, 20_000, "system").await;
        seg(s, "quiet", T + 20_000, 30_000, "system").await;
        seg(s, "quiet", T + 50_000, 30_000, "system").await;
        seg(s, "quiet", T + 80_000, 30_000, "system").await;
        seg(s, "loud", T + 110_000, 30_000, "system").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sixty_seconds_of_silence_ahead_cuts_the_range() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        loud_quiet_loud(&s).await;
        let p = prep(&s, T, &c).await;
        let first = p.range.unwrap();
        assert_eq!(first.to_ms, T + 20_000);
        let starts: Vec<i64> = first.segments.iter().map(|r| r.start).collect();
        assert_eq!(starts, [T], "only the segment before the cut is listed");
        let hit = prep(&s, T, &c).await.range.unwrap();
        assert_eq!(hit, first, "a cached range lists the same segments");
        let stop = p.stop.unwrap();
        assert_eq!(
            (stop.kind, stop.resume_at, stop.resume_found),
            (StopKind::Silence, Some(T + 110_000), true)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_at_the_start_of_silence_has_no_range() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        loud_quiet_loud(&s).await;
        let p = prep(&s, T + 20_000, &c).await;
        assert_eq!(p.range, None);
        assert_eq!(p.stop.unwrap().kind, StopKind::Silence);
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_seek_into_silence_with_under_60_s_ahead_plays_through() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        loud_quiet_loud(&s).await;
        let p = prep(&s, T + 60_000, &c).await;
        assert_eq!(p.range.unwrap().to_ms, T + 120_000);
        assert_eq!(p.stop, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn silence_that_reaches_the_run_end_gives_the_gap_stop() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "quiet", T + 30_000, 30_000, "system").await;
        seg(&s, "loud", T + 500_000, 30_000, "system").await;
        let p = prep(&s, T, &c).await;
        assert_eq!(p.range.unwrap().to_ms, T + 60_000);
        assert_eq!(p.stop.unwrap().kind, StopKind::Gap);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_audible_audio_in_the_scan_offers_skip_ahead() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 20_000, "system").await;
        for i in 0..24 {
            seg(&s, "quiet", T + 20_000 + i * 30_000, 30_000, "system").await;
        }
        let p = prep(&s, T, &c).await;
        let stop = p.stop.unwrap();
        assert_eq!(stop.kind, StopKind::Silence);
        assert_eq!(stop.resume_at, Some(T + 20_000 + SCAN_MS));
        assert!(!stop.resume_found);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_file_is_owner_only_in_an_owner_only_folder() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let r = prep(&s, T, &c).await.range.unwrap();
        assert_eq!(std::fs::metadata(&r.path).unwrap().mode() & 0o777, 0o600);
        let dir = s.base_dir().join(SUBDIR);
        assert_eq!(std::fs::metadata(dir).unwrap().mode() & 0o777, 0o700);
        assert!(r.path.starts_with(s.base_dir()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_scan_that_reaches_the_run_end_resumes_at_the_next_run() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 20_000, "system").await;
        for i in 0..4 {
            seg(&s, "quiet", T + 20_000 + i * 30_000, 30_000, "system").await;
        }
        seg(&s, "loud", T + 400_000, 30_000, "system").await;
        let stop = prep(&s, T, &c).await.stop.unwrap();
        assert_eq!(
            (stop.kind, stop.resume_at, stop.resume_found),
            (StopKind::Silence, Some(T + 400_000), true)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_landing_in_the_interval_makes_the_next_prepare_a_miss() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 30_000, 30_000, "system").await;
        prep(&s, T, &c).await;
        s.playback.reconcile(&s.pool, None).unwrap();
        seg(&s, "loud", T + 60_000, 30_000, "mic").await;
        s.playback.reconcile(&s.pool, None).unwrap();
        assert!(cache_files(&s).is_empty());
        let decoded = c.load(Ordering::SeqCst);
        prep(&s, T, &c).await;
        assert!(c.load(Ordering::SeqCst) > decoded, "a miss decodes again");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_stored_at_the_run_end_during_a_prepare_gives_end() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let db = s.base_dir().join("chronicle.db");
        *s.playback.after_walk.lock().unwrap() =
            Some(insert_late(db, "system", "loud", T + 30_000, T + 60_000));
        let first = prep(&s, T, &c).await;
        *s.playback.after_walk.lock().unwrap() = None;
        assert_eq!(first.range.unwrap().to_ms, T + 30_000);
        assert_eq!(
            first.stop.unwrap().kind,
            StopKind::End,
            "a row that joins the run ends it in End, not a 0 ms gap"
        );
        let decoded = c.load(Ordering::SeqCst);
        let second = prep(&s, T, &c).await;
        assert_eq!(second.range.unwrap().to_ms, T + 60_000);
        assert!(c.load(Ordering::SeqCst) > decoded, "a miss decodes again");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_from_a_row_with_a_negative_start_hits_and_is_evicted() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", -10_000, 30_000, "system").await;
        prep(&s, 0, &c).await;
        let decoded = c.load(Ordering::SeqCst);
        prep(&s, 0, &c).await;
        assert_eq!(c.load(Ordering::SeqCst), decoded, "the second prepare hits");
        s.playback.cap_bytes.store(1, Ordering::SeqCst);
        for from in [1_000, 2_000, 3_000] {
            prep(&s, from, &c).await;
        }
        assert_eq!(cache_files(&s).len(), 1, "eviction counts every range file");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_plays_a_row_that_starts_at_i64_min() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", i64::MIN, 1_000, "system").await;
        let p = prep(&s, i64::MIN, &c).await;
        let range = p.range.expect("the row at i64::MIN plays");
        assert_eq!(range.to_ms, i64::MIN + 1_000);
        assert_eq!(p.stop.unwrap().kind, StopKind::End);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_plays_a_run_that_ends_at_i64_max() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", i64::MAX - 1_500, 1_500, "system").await;
        let p = prep(&s, i64::MAX - 1_500, &c).await;
        assert_eq!(p.range.unwrap().to_ms, i64::MAX);
        assert_eq!(p.stop.unwrap().kind, StopKind::End);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_stored_at_i64_min_that_joins_the_run_gives_end() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", i64::MIN, 1_000, "system").await;
        seg(&s, "loud", i64::MIN + 100_000, 1_000, "system").await;
        let db = s.base_dir().join("chronicle.db");
        *s.playback.after_walk.lock().unwrap() =
            Some(insert_late(db, "mic", "loud", i64::MIN, i64::MIN + 5_000));
        let p = prep(&s, i64::MIN, &c).await;
        *s.playback.after_walk.lock().unwrap() = None;
        assert_eq!(p.range.unwrap().to_ms, i64::MIN + 1_000);
        assert_eq!(p.stop.unwrap().kind, StopKind::End);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hit_decodes_nothing_and_matches_the_miss() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 30_000, 30_000, "system").await;
        let first = prep(&s, T, &c).await;
        let decoded = c.load(Ordering::SeqCst);
        let second = prep(&s, T, &c).await;
        assert_eq!(c.load(Ordering::SeqCst), decoded);
        assert_eq!(first, second);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hit_after_audio_resumes_past_an_end_returns_a_gap() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        assert_eq!(prep(&s, T, &c).await.stop.unwrap().kind, StopKind::End);
        seg(&s, "loud", T + 200_000, 30_000, "system").await;
        let decoded = c.load(Ordering::SeqCst);
        let stop = prep(&s, T, &c).await.stop.unwrap();
        assert_eq!(c.load(Ordering::SeqCst), decoded, "a hit");
        assert_eq!(
            (stop.kind, stop.resume_at),
            (StopKind::Gap, Some(T + 200_000))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hit_after_audio_lands_in_the_scan_returns_the_new_resume() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 20_000, "system").await;
        for i in 0..6 {
            seg(&s, "quiet", T + 20_000 + i * 30_000, 30_000, "system").await;
        }
        let first = prep(&s, T, &c).await;
        assert_eq!(first.stop.unwrap().kind, StopKind::End);
        let ino = inode(&first.range.unwrap().path);
        seg(&s, "loud", T + 200_000, 30_000, "system").await;
        let second = prep(&s, T, &c).await;
        assert_eq!(inode(&second.range.unwrap().path), ino, "a hit");
        let stop = second.stop.unwrap();
        assert_eq!(
            (stop.kind, stop.resume_at, stop.resume_found),
            (StopKind::Silence, Some(T + 200_000), true)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_row_in_a_long_gap_moves_the_resume() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 500_000, 30_000, "system").await;
        assert_eq!(
            prep(&s, T, &c).await.stop.unwrap().resume_at,
            Some(T + 500_000)
        );
        seg(&s, "loud", T + 300_000, 30_000, "mic").await;
        let decoded = c.load(Ordering::SeqCst);
        assert_eq!(
            prep(&s, T, &c).await.stop.unwrap().resume_at,
            Some(T + 300_000)
        );
        assert_eq!(c.load(Ordering::SeqCst), decoded, "a hit");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_end_retry_sees_growth_in_the_run() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        for _ in 0..2 {
            let p = prep(&s, T + 30_000, &c).await;
            assert_eq!((p.range, p.stop.unwrap().kind), (None, StopKind::End));
        }
        seg(&s, "loud", T + 30_000, 30_000, "system").await;
        assert!(prep(&s, T + 30_000, &c).await.range.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_end_retry_sees_audio_after_a_long_gap() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 100_000, 30_000, "system").await;
        let p = prep(&s, T + 30_000, &c).await;
        assert_eq!(p.range, None);
        let stop = p.stop.unwrap();
        assert_eq!(
            (stop.kind, stop.resume_at),
            (StopKind::Gap, Some(T + 100_000))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_segment_with_a_live_row_plays_as_silence() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "bad", T, 30_000, "system").await;
        seg(&s, "loud", T + 30_000, 30_000, "system").await;
        let r = prep(&s, T, &c).await.range.unwrap();
        let x = samples(&r.path);
        assert_eq!(x[10_000 * 48], 0.0);
        assert!((x[40_000 * 48] - 0.1).abs() < 0.001);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_placement_failing_is_a_decode_error() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "bad", T, 30_000, "system").await;
        let r = s.prepare_playback_range(T, by_path(&c)).await;
        assert!(matches!(r, Err(StorageError::Decode(_))));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_segment_whose_row_vanished_is_planned_again() {
        let (_d, s) = storage(2).await;
        seg(&s, "loud", T, 30_000, "system").await;
        let gone = seg(&s, "bad", T + 30_000, 30_000, "mic").await;
        let db = s.base_dir().join("chronicle.db");
        let decode = move |p: &Path| {
            if p.to_str().unwrap().contains("bad-") {
                rusqlite::Connection::open(&db)
                    .unwrap()
                    .execute("DELETE FROM audio_segments WHERE id = ?1", [gone])
                    .unwrap();
                return Err("gone".to_string());
            }
            Ok(vec![0.1; 30_000 * 48])
        };
        let p = s.prepare_playback_range(T, decode).await.unwrap();
        assert_eq!(p.range.unwrap().to_ms, T + 30_000);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unchanged_silence_cut_file_survives_the_reconcile() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        loud_quiet_loud(&s).await;
        prep(&s, T, &c).await;
        let before = cache_files(&s);
        assert_eq!(before.len(), 1);
        s.playback.reconcile(&s.pool, None).unwrap();
        assert_eq!(cache_files(&s), before);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_run_walk_stops_at_24_h_on_a_30_day_history() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        let day = 86_400_000;
        let mut conn = direct(&s);
        let tx = conn.transaction().unwrap();
        for i in 0..(30 * day / 30_000) {
            let start = T + i * 30_000;
            tx.execute(
                "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path) VALUES (?1, ?2, 'system', ?3)",
                rusqlite::params![start, start + 30_000, format!("audio/loud-30000-{start}.opus")],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let at = T + 15 * day;
        let run = prep(&s, at, &c).await.run.unwrap();
        assert!(run.start_capped && run.end_capped);
        assert!(at - run.start <= day + 30_000);
        assert!(run.end - at <= day + 30_000);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_stored_mid_run_during_a_prepare_waits_for_the_next_request() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let db = s.base_dir().join("chronicle.db");
        *s.playback.after_walk.lock().unwrap() =
            Some(insert_late(db, "mic", "loud", T + 10_000, T + 20_000));
        let first = prep(&s, T, &c).await;
        *s.playback.after_walk.lock().unwrap() = None;
        assert!((samples(&first.range.unwrap().path)[15_000 * 48] - 0.1).abs() < 0.001);
        let decoded = c.load(Ordering::SeqCst);
        let second = prep(&s, T, &c).await;
        assert!(c.load(Ordering::SeqCst) > decoded, "a miss decodes again");
        assert!((samples(&second.range.unwrap().path)[15_000 * 48] - 0.2).abs() < 0.001);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_from_a_short_segment_end_fades_in() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        direct(&s)
            .execute(
                "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path) VALUES (?1, ?2, 'system', 'audio/loud-29990-short.opus')",
                rusqlite::params![T, T + 30_000],
            )
            .unwrap();
        seg(&s, "loud", T + 30_000, 30_000, "system").await;
        let x = samples(&prep(&s, T + 30_000, &c).await.range.unwrap().path);
        assert!(x[0].abs() < 0.001, "the first sample starts the fade-in");
        assert!((x[FADE_SAMPLES] - 0.1).abs() < 0.001);
    }

    /// A system row `[T - 30_000, T)` whose audio decodes 10 ms short.
    fn short_predecessor(s: &Storage) {
        direct(s)
            .execute(
                "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path) VALUES (?1, ?2, 'system', 'audio/loud-29990-short.opus')",
                rusqlite::params![T - 30_000, T],
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_predecessor_turns_a_range_hit_into_a_miss() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let first = samples(&prep(&s, T, &c).await.range.unwrap().path);
        assert!((first[0] - 0.1).abs() < 0.001, "no predecessor, no fade");
        short_predecessor(&s);
        let decoded = c.load(Ordering::SeqCst);
        let second = samples(&prep(&s, T, &c).await.range.unwrap().path);
        assert!(c.load(Ordering::SeqCst) > decoded, "a miss decodes again");
        assert!(second[0].abs() < 0.001, "the new predecessor fades it in");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unchanged_predecessor_still_hits() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        short_predecessor(&s);
        seg(&s, "loud", T, 30_000, "system").await;
        let first = prep(&s, T, &c).await;
        let decoded = c.load(Ordering::SeqCst);
        let second = prep(&s, T, &c).await;
        assert_eq!(c.load(Ordering::SeqCst), decoded);
        assert_eq!(first, second);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_predecessor_with_no_follower_of_its_source_at_from_still_hits() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 5_000, 25_000, "mic").await;
        let first = prep(&s, T, &c).await;
        direct(&s)
            .execute(
                "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path) VALUES (?1, ?2, 'mic', 'audio/loud-29990-short.opus')",
                rusqlite::params![T - 30_000, T],
            )
            .unwrap();
        let decoded = c.load(Ordering::SeqCst);
        let second = prep(&s, T, &c).await;
        assert_eq!(c.load(Ordering::SeqCst), decoded, "nothing at T fades");
        assert_eq!(first.range, second.range);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_deletes_a_range_after_a_predecessor_lands_at_its_start() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        prep(&s, T, &c).await;
        short_predecessor(&s);
        s.playback.reconcile(&s.pool, None).unwrap();
        assert!(cache_files(&s).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_keeps_a_range_whose_predecessor_is_unchanged() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        short_predecessor(&s);
        seg(&s, "loud", T, 30_000, "system").await;
        prep(&s, T, &c).await;
        let before = cache_files(&s);
        assert_eq!(before.len(), 1);
        s.playback.reconcile(&s.pool, None).unwrap();
        assert_eq!(cache_files(&s), before);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_that_survives_a_failed_wipe_never_hits() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let old = prep(&s, T, &c).await.range.unwrap().path;
        // A restart: a fresh cache with no memory of earlier writes, then a
        // startup wipe that cannot delete the old file.
        let restarted = PlaybackCache::new(MediaManager::new(s.base_dir().to_path_buf()).unwrap());
        let stuck = Immutable::set(old.clone());
        restarted.wipe().unwrap();
        drop(stuck);
        assert!(old.exists(), "the delete failed");
        let decoded = c.load(Ordering::SeqCst);
        restarted.prepare_range(&s.pool, T, by_path(&c)).unwrap();
        assert!(
            c.load(Ordering::SeqCst) > decoded,
            "the survivor is not a hit"
        );
        let decoded = c.load(Ordering::SeqCst);
        restarted.prepare_range(&s.pool, T, by_path(&c)).unwrap();
        assert_eq!(
            c.load(Ordering::SeqCst),
            decoded,
            "a clean range written after the wipe hits"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_file_from_before_a_restart_is_never_a_hit() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let old = prep(&s, T, &c).await.range.unwrap().path;
        // A restart whose wipe never reached the file.
        let restarted = PlaybackCache::new(MediaManager::new(s.base_dir().to_path_buf()).unwrap());
        assert!(old.exists());
        let decoded = c.load(Ordering::SeqCst);
        restarted.prepare_range(&s.pool, T, by_path(&c)).unwrap();
        assert!(
            c.load(Ordering::SeqCst) > decoded,
            "the old file is not a hit"
        );
        let decoded = c.load(Ordering::SeqCst);
        restarted.prepare_range(&s.pool, T, by_path(&c)).unwrap();
        assert_eq!(c.load(Ordering::SeqCst), decoded, "the rewrite is a hit");
    }

    fn is_fresh(s: &Storage, path: &Path) -> bool {
        s.playback.fresh.lock().unwrap().contains(path)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_reconcile_deletes_leaves_fresh() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let path = prep(&s, T, &c).await.range.unwrap().path;
        assert!(is_fresh(&s, &path));
        short_predecessor(&s);
        s.playback.reconcile(&s.pool, None).unwrap();
        assert!(!path.exists());
        assert!(!is_fresh(&s, &path));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_the_cutoff_deletes_leaves_fresh() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let path = prep(&s, T, &c).await.range.unwrap().path;
        s.playback.reconcile(&s.pool, Some(T + 1)).unwrap();
        assert!(!path.exists());
        assert!(!is_fresh(&s, &path));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_the_wipe_deletes_leaves_fresh() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let path = prep(&s, T, &c).await.range.unwrap().path;
        s.playback.wipe().unwrap();
        assert!(!path.exists());
        assert!(!is_fresh(&s, &path));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_eviction_deletes_leaves_fresh() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let first = prep(&s, T, &c).await.range.unwrap().path;
        s.playback.cap_bytes.store(1, Ordering::SeqCst);
        prep(&s, T + 1_000, &c).await;
        assert!(!first.exists());
        assert!(!is_fresh(&s, &first));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_write_evicts_to_the_byte_cap() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 30_000, 30_000, "system").await;
        cap_files(&s, 1);
        prep(&s, T, &c).await;
        let second = prep(&s, T + 1_000, &c).await.range.unwrap();
        let name = second
            .path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(cache_files(&s), vec![name]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_name_carries_the_earliest_row_start() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 30_000, 30_000, "system").await;
        let r = prep(&s, T + 10_000, &c).await.range.unwrap();
        let name = RangeName::parse(r.path.file_name().unwrap().to_str().unwrap()).unwrap();
        assert_eq!(name.min_start, T);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_whose_run_ends_early_survives_the_reconcile() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 100_000, 30_000, "system").await;
        prep(&s, T, &c).await;
        let before = cache_files(&s);
        assert_eq!(before.len(), 1);
        s.playback.reconcile(&s.pool, None).unwrap();
        assert_eq!(cache_files(&s), before);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn after_one_replan_a_vanished_row_plays_as_silence() {
        let (_d, s) = storage(2).await;
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "bad", T + 30_000, 30_000, "mic").await;
        let db = s.base_dir().join("chronicle.db");
        let decode = move |p: &Path| {
            if p.to_str().unwrap().contains("bad-") {
                let conn = rusqlite::Connection::open(&db).unwrap();
                let old: i64 = conn
                    .query_row(
                        "SELECT MAX(id) FROM audio_segments WHERE source = 'mic'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                conn.execute(
                    "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path) VALUES (?1, ?2, 'mic', 'audio/bad-30000-again.opus')",
                    rusqlite::params![T + 30_000, T + 60_000],
                )
                .unwrap();
                conn.execute("DELETE FROM audio_segments WHERE id = ?1", [old])
                    .unwrap();
                return Err("gone".to_string());
            }
            Ok(vec![0.1; 30_000 * 48])
        };
        let p = s.prepare_playback_range(T, decode).await.unwrap();
        assert_eq!(p.range.unwrap().to_ms, T + 60_000);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_seek_into_a_row_plays_it_once() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 30_000, 30_000, "system").await;
        let x = samples(&prep(&s, T + 10_000, &c).await.range.unwrap().path);
        assert!((x[5_000 * 48] - 0.1).abs() < 0.001);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hit_touches_the_range_file_mtime() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let r = prep(&s, T, &c).await.range.unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(&r.path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        prep(&s, T, &c).await;
        assert!(std::fs::metadata(&r.path).unwrap().modified().unwrap() > old);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_lookahead_row_is_not_a_failed_placement() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "bad", T + 30_000, 30_000, "system").await;
        seg(&s, "bad", T + 60_000, 30_000, "system").await;
        assert!(s.prepare_playback_range(T, by_path(&c)).await.is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_with_a_failed_live_row_is_decoded_again_next_time() {
        let (_d, s) = storage(2).await;
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "flaky", T + 30_000, 30_000, "system").await;
        let tries = Arc::new(AtomicUsize::new(0));
        let decoder = |tries: &Arc<AtomicUsize>| {
            let tries = Arc::clone(tries);
            move |p: &Path| {
                if p.to_str().unwrap().contains("flaky-")
                    && tries.fetch_add(1, Ordering::SeqCst) == 0
                {
                    return Err("busy".to_string());
                }
                Ok(vec![0.1; 30_000 * 48])
            }
        };
        let first = s.prepare_playback_range(T, decoder(&tries)).await.unwrap();
        assert_eq!(samples(&first.range.unwrap().path)[40_000 * 48], 0.0);
        let second = s.prepare_playback_range(T, decoder(&tries)).await.unwrap();
        assert!((samples(&second.range.unwrap().path)[40_000 * 48] - 0.1).abs() < 0.001);
        let decoded = tries.load(Ordering::SeqCst);
        s.prepare_playback_range(T, decoder(&tries)).await.unwrap();
        assert_eq!(
            tries.load(Ordering::SeqCst),
            decoded,
            "a clean file is a hit"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_rewrite_of_a_vanished_clean_range_is_not_a_hit() {
        let (_d, s) = storage(2).await;
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "flaky", T + 30_000, 30_000, "system").await;
        let fail = Arc::new(AtomicBool::new(false));
        let tries = Arc::new(AtomicUsize::new(0));
        let decoder = |fail: &Arc<AtomicBool>, tries: &Arc<AtomicUsize>| {
            let (fail, tries) = (Arc::clone(fail), Arc::clone(tries));
            move |p: &Path| {
                tries.fetch_add(1, Ordering::SeqCst);
                if p.to_str().unwrap().contains("flaky-") && fail.swap(false, Ordering::SeqCst) {
                    return Err("busy".to_string());
                }
                Ok(vec![0.1; 30_000 * 48])
            }
        };
        let clean = s
            .prepare_playback_range(T, decoder(&fail, &tries))
            .await
            .unwrap();
        std::fs::remove_file(clean.range.unwrap().path).unwrap();
        fail.store(true, Ordering::SeqCst);
        s.prepare_playback_range(T, decoder(&fail, &tries))
            .await
            .unwrap();
        let decoded = tries.load(Ordering::SeqCst);
        s.prepare_playback_range(T, decoder(&fail, &tries))
            .await
            .unwrap();
        assert!(
            tries.load(Ordering::SeqCst) > decoded,
            "the degraded rewrite is not a hit"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_that_moves_the_run_end_past_the_scan_makes_a_miss() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 30_000, 27_000, "system").await;
        seg(&s, "quiet", T + 57_000, 30_000, "system").await;
        seg(&s, "quiet", T + 87_000, 28_000, "system").await;
        let first = prep(&s, T, &c).await;
        assert_eq!((first.range.unwrap().to_ms, first.stop), (T + 60_000, None));
        seg(&s, "loud", T + 121_000, 30_000, "system").await;
        let again = prep(&s, T, &c).await;
        s.playback.wipe().unwrap();
        let fresh = prep(&s, T, &c).await;
        assert_eq!(again, fresh, "a hit matches a miss");
        assert_eq!(fresh.range.unwrap().to_ms, T + 57_000);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_at_either_end_of_time_does_not_panic() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        let late = prep(&s, i64::MAX, &c).await;
        assert_eq!((late.range, late.stop.unwrap().kind), (None, StopKind::End));
        let early = prep(&s, i64::MIN, &c).await;
        assert_eq!(early.stop.unwrap().resume_at, Some(T));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_resume_scan_decodes_each_row_once() {
        let (_d, s) = storage(2).await;
        seg(&s, "loud", T, 20_000, "system").await;
        for i in 0..24 {
            let kind = if i == 4 { "bad" } else { "quiet" };
            seg(&s, kind, T + 20_000 + i * 30_000, 30_000, "system").await;
        }
        let counts: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
        let seen = Arc::clone(&counts);
        let calls = Arc::new(AtomicUsize::new(0));
        let inner = by_path(&calls);
        let decode = move |p: &Path| {
            *seen
                .lock()
                .unwrap()
                .entry(p.to_str().unwrap().to_string())
                .or_default() += 1;
            inner(p)
        };
        let stop = s
            .prepare_playback_range(T + 500, decode)
            .await
            .unwrap()
            .stop
            .unwrap();
        assert_eq!((stop.kind, stop.resume_found), (StopKind::Silence, false));
        let counts = counts.lock().unwrap();
        for i in 4..24 {
            let kind = if i == 4 { "bad" } else { "quiet" };
            let path = format!("audio/{kind}-30000-{}.opus", T + 20_000 + i * 30_000);
            assert!(
                counts.get(&path).copied().unwrap_or(0) <= 1,
                "{path} decoded twice"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_resume_scan_hears_a_carried_row_in_the_next_chunk() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 20_000, "system").await;
        for i in 0..24 {
            let kind = if i == 2 { "rise" } else { "quiet" };
            seg(&s, kind, T + 20_000 + i * 30_000, 30_000, "system").await;
        }
        let stop = prep(&s, T + 500, &c).await.stop.unwrap();
        assert_eq!(
            (stop.kind, stop.resume_at, stop.resume_found),
            (StopKind::Silence, Some(T + 94_500), true)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_stored_during_a_resume_scan_at_the_run_end_gives_end() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 20_000, "system").await;
        seg(&s, "quiet", T + 20_000, 30_000, "system").await;
        seg(&s, "quiet", T + 50_000, 30_000, "system").await;
        let db = s.base_dir().join("chronicle.db");
        *s.playback.after_walk.lock().unwrap() =
            Some(insert_late(db, "system", "loud", T + 80_000, T + 110_000));
        let p = prep(&s, T, &c).await;
        *s.playback.after_walk.lock().unwrap() = None;
        assert_eq!(p.range.unwrap().to_ms, T + 20_000);
        assert_eq!(p.stop.unwrap().kind, StopKind::End);
    }

    fn insert_late(
        db: std::path::PathBuf,
        source: &'static str,
        kind: &'static str,
        start: i64,
        end: i64,
    ) -> Box<dyn FnMut() + Send> {
        Box::new(move || {
            rusqlite::Connection::open(&db)
                .unwrap()
                .execute(
                    "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![start, end, source, format!("audio/{kind}-{}-late.opus", end - start)],
                )
                .unwrap();
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_row_across_the_run_end_gives_end() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 42_000, 8_000, "system").await;
        let db = s.base_dir().join("chronicle.db");
        *s.playback.after_walk.lock().unwrap() =
            Some(insert_late(db, "mic", "loud", T + 25_000, T + 55_000));
        let p = prep(&s, T, &c).await;
        *s.playback.after_walk.lock().unwrap() = None;
        assert_eq!(p.range.unwrap().to_ms, T + 30_000);
        assert_eq!(p.stop.unwrap().kind, StopKind::End);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_row_across_the_run_end_during_a_resume_scan_gives_end() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 20_000, "system").await;
        seg(&s, "quiet", T + 20_000, 30_000, "system").await;
        seg(&s, "quiet", T + 50_000, 30_000, "system").await;
        seg(&s, "loud", T + 100_000, 30_000, "system").await;
        let db = s.base_dir().join("chronicle.db");
        *s.playback.after_walk.lock().unwrap() =
            Some(insert_late(db, "mic", "quiet", T + 75_000, T + 90_000));
        let p = prep(&s, T, &c).await;
        *s.playback.after_walk.lock().unwrap() = None;
        assert_eq!(p.range.unwrap().to_ms, T + 20_000);
        assert_eq!(p.stop.unwrap().kind, StopKind::End);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_row_does_not_change_a_resume_inside_the_run() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 20_000, "system").await;
        seg(&s, "quiet", T + 20_000, 30_000, "system").await;
        seg(&s, "quiet", T + 50_000, 30_000, "system").await;
        seg(&s, "loud", T + 80_000, 30_000, "system").await;
        let db = s.base_dir().join("chronicle.db");
        *s.playback.after_walk.lock().unwrap() =
            Some(insert_late(db, "system", "loud", T + 110_000, T + 140_000));
        let p = prep(&s, T, &c).await;
        *s.playback.after_walk.lock().unwrap() = None;
        assert_eq!(p.range.unwrap().to_ms, T + 20_000);
        let stop = p.stop.unwrap();
        assert_eq!(stop.kind, StopKind::Silence);
        assert_eq!(stop.resume_at, Some(T + 80_000));
        assert!(stop.resume_found);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_with_an_invalid_span_is_skipped_without_a_panic() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        let conn = rusqlite::Connection::open(s.base_dir().join("chronicle.db")).unwrap();
        for (start, end) in [
            (T, i64::MAX),
            (T + 5_000, T + 4_000),
            (T + 6_000, T + 6_000),
        ] {
            conn.execute(
                "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path) VALUES (?1, ?2, 'system', 'audio/loud-30000-bad.opus')",
                rusqlite::params![start, end],
            )
            .unwrap();
        }
        let p = prep(&s, T + 1_000, &c).await;
        assert!(p.range.is_none());
        assert!(p.run.is_none());
        assert_eq!(p.stop.unwrap().kind, StopKind::End);
        assert_eq!(c.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_empty_row_past_the_run_end_neither_joins_nor_ends_it() {
        let (_d, s) = storage(2).await;
        let c = Arc::new(AtomicUsize::new(0));
        seg(&s, "loud", T, 30_000, "system").await;
        seg(&s, "loud", T + 45_000, 30_000, "system").await;
        rusqlite::Connection::open(s.base_dir().join("chronicle.db"))
            .unwrap()
            .execute(
                "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path) VALUES (?1, ?1, 'mic', 'audio/loud-0-empty.opus')",
                rusqlite::params![T + 35_000],
            )
            .unwrap();
        let p = prep(&s, T, &c).await;
        assert_eq!(p.run.unwrap().end, T + 30_000);
        let stop = p.stop.unwrap();
        assert_eq!(stop.kind, StopKind::Gap);
        assert_eq!(stop.resume_at, Some(T + 45_000));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_uses_the_held_cutoff() {
        use crate::trusted_clock::{ClockReading, ClockState, STATE_KEY};
        let (_d, s) = storage(2).await;
        let now = now_ms();
        let checkpoint = now - 60 * DAY_MS;
        let saved = ClockState::checkpoint(&ClockReading {
            wall_ms: checkpoint,
            mono_ms: Some(1_000),
            boot: Some("a".into()),
        });
        s.set_config(STATE_KEY, &saved.to_json().unwrap())
            .await
            .unwrap();
        let start = checkpoint - DAY_MS;
        let id = insert(&s, start, "audio/a.opus").await;
        prepared(&s, id, start).await;

        let stats = s
            .run_cleanup(ClockReading {
                wall_ms: now,
                mono_ms: Some(50),
                boot: Some("b".into()),
            })
            .await
            .unwrap();

        assert_eq!(stats.audio_segments_deleted, 0);
        assert_eq!(
            cache_files(&s).len(),
            1,
            "the reconcile must use the held cutoff"
        );
    }
}
