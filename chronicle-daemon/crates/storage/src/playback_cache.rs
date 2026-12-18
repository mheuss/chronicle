//! Decoded WAV copies of audio segments, for playback in the UI.
//!
//! Lock order: take `PlaybackCache::lock` first, then a pooled connection.
//! No caller holds a pooled connection while it waits for the lock.

use std::collections::HashSet;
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
use crate::playback_timeline::{MAX_SEGMENT_MS, Row, Source, dependency_interval, fingerprint};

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
        let parts: Vec<&str> = body.split('-').collect();
        let &[min_start, from, planned_to, to, fp] = parts.as_slice() else {
            return None;
        };
        let num = |s: &str| -> Option<i64> {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse().ok()
        };
        if fp.len() != 16 || !fp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        let n = Self {
            min_start: num(min_start)?,
            from: num(from)?,
            planned_to: num(planned_to)?,
            to: num(to)?,
            fp: u64::from_str_radix(fp, 16).ok()?,
        };
        (n.file_name() == name && n.from < n.to && n.to <= n.planned_to).then_some(n)
    }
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

/// Rows up to `MAX_SEGMENT_MS` long that overlap `[lo, hi)`, with their audio
/// paths, oldest first.
pub(crate) fn rows_overlapping(conn: &Connection, lo: i64, hi: i64) -> Result<Vec<(Row, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, start_timestamp, end_timestamp, source, audio_path FROM audio_segments \
         WHERE start_timestamp > ?1 AND start_timestamp < ?2 AND end_timestamp > ?3 \
         ORDER BY start_timestamp, id",
    )?;
    let rows = stmt.query_map(params![lo - MAX_SEGMENT_MS, hi, lo], |r| {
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
    Ok(fingerprint(
        rows_overlapping(conn, lo, hi)?
            .iter()
            .map(|(r, _)| (r.id, r.start)),
    ))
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
    #[cfg(test)]
    pub(crate) fail_row_lookup: AtomicBool,
}

impl PlaybackCache {
    pub(crate) fn new(media: MediaManager) -> Self {
        Self {
            dir: media.base_dir().join(SUBDIR),
            media,
            lock: Mutex::new(()),
            seq: AtomicU64::new(0),
            cap_bytes: AtomicU64::new(CAP_BYTES),
            #[cfg(test)]
            fail_row_lookup: AtomicBool::new(false),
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
                    Some(_) => Err(StorageError::Decode(msg)),
                };
            }
        };

        let tmp = self.dir.join(format!(
            ".{}.tmp-{}-{}",
            cache_name(id, start_ts),
            std::process::id(),
            self.seq.fetch_add(1, Ordering::Relaxed)
        ));
        let written = (|| -> Result<()> {
            self.media.write_new_file(&tmp, &wav_bytes(&samples))?;
            std::fs::File::open(&tmp)?.sync_all()?;
            std::fs::rename(&tmp, &path)?;
            Ok(())
        })();
        if let Err(e) = written {
            if std::fs::symlink_metadata(&tmp).is_ok_and(|m| m.file_type().is_file()) {
                remove_logged(&self.media, &tmp);
            }
            return Err(e);
        }
        self.evict_to_cap(&path);
        Ok(Some(PreparedPlayback {
            path,
            duration_ms: duration_ms_from_samples(samples.len() as u64),
        }))
    }

    /// Deletes every regular file in the folder, leaving symlinks and
    /// subfolders, and creates the folder if it is missing.
    pub(crate) fn wipe(&self) -> Result<()> {
        let _held = self.guard();
        self.ensure_dir()?;
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                remove_logged(&self.media, &entry.path());
            }
        }
        Ok(())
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
                None => remove_logged(&self.media, &entry.path()),
            }
        }
        // The cutoff rule needs no database, so it runs before the lookup and
        // still holds when the lookup or `pool.get()` fails.
        keyed.retain(|((_, start), path)| {
            let expired = cutoff.is_some_and(|c| *start < c);
            if expired {
                remove_logged(&self.media, path);
            }
            !expired
        });
        ranges.retain(|(name, path)| {
            let expired = cutoff.is_some_and(|c| name.min_start < c);
            if expired {
                remove_logged(&self.media, path);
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
                    remove_logged(&self.media, &path);
                }
            }
        }
        for (name, path) in ranges {
            if range_fp(&conn, name.from, name.planned_to)? != name.fp {
                remove_logged(&self.media, &path);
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
            remove_logged(&self.media, &path);
            total -= len;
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
fn remove_logged(media: &MediaManager, path: &Path) {
    if let Err(e) = media.delete_file(path) {
        log::warn!("playback cache: failed to delete {}: {e}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let stats = s.run_cleanup().await.unwrap();
        assert_eq!(stats.outcome, crate::CleanupOutcome::Disabled);
        assert_eq!(cache_files(&s).len(), 1);
        direct(&s)
            .execute("DELETE FROM audio_segments WHERE id = ?1", [id])
            .unwrap();
        s.run_cleanup().await.unwrap();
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
        let stats = s.run_cleanup().await.unwrap();
        assert_eq!(stats.outcome, crate::CleanupOutcome::ConfigInvalid);
        assert_eq!(cache_files(&s).len(), 1);
        direct(&s)
            .execute("DELETE FROM audio_segments WHERE id = ?1", [id])
            .unwrap();
        s.run_cleanup().await.unwrap();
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
        s.run_cleanup().await.unwrap();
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
        let stats = s.run_cleanup().await.unwrap();
        assert_eq!(stats.audio_segments_deleted, 1);
        assert!(cache_files(&s).is_empty());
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
        let stats = s.run_cleanup_interruptible(stop).await.unwrap();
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
        assert!(s.run_cleanup().await.is_err());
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
        let first = s.run_cleanup().await;
        let left = cache_files(&s).len();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(first.is_ok());
        assert_eq!(left, 1);
        s.run_cleanup().await.unwrap();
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
        let stats = s.run_cleanup().await.unwrap();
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
        let stats = s.run_cleanup().await.unwrap();
        assert_eq!(stats.audio_segments_deleted, 1);
        assert_eq!(cache_files(&s), vec![cache_name(recent, recent_start)]);

        s.playback.fail_row_lookup.store(false, Ordering::SeqCst);
        s.run_cleanup().await.unwrap();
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
        let cleanup = tokio::spawn(async move { s2.run_cleanup().await });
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
        let cleanup = tokio::spawn(async move { s2.run_cleanup().await });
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
        let cleanup = tokio::spawn(async move { s2.run_cleanup_interruptible(stop).await });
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
        let cleanup = tokio::spawn(async move { s2.run_cleanup().await });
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
            "r--1-2-3-3-00000000deadbeef.wav",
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
            31_000 + SILENCE_MS - 1_000,
            31_000 + SILENCE_MS + 29_000,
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
        insert_row(&s, 31_000 + SILENCE_MS, 61_000 + SILENCE_MS, "mic").await;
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
        let a = insert_row(&s, 50_000, 80_000, "system").await;
        let b = insert_row(&s, 80_000, 110_000, "system").await;
        let name = write_range(&s, &[(a, 50_000), (b, 80_000)], 60_000, 110_000, 110_000);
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
            write_range(&s, &[(b, 31_000), (c, 61_000)], 31_000, 91_000, 91_000),
        ];
        names.sort();
        s.playback.reconcile(&s.pool, None).unwrap();
        assert_eq!(cache_files(&s), names);
    }
}
