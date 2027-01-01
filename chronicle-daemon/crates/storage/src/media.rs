use std::collections::HashSet;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Utc};

use crate::error::Result;

const FILE_MODE: u32 = 0o600;
const DIR_MODE: u32 = 0o700;

/// Sanitize a user-supplied identifier so it cannot escape the intended
/// directory. Replaces `/`, `\`, `..`, and null bytes with `_`.
fn sanitize_id(input: &str) -> String {
    input.replace("..", "_").replace(['/', '\\', '\0'], "_")
}

fn date_parts(timestamp_millis: i64) -> (i32, u32, u32) {
    let dt = DateTime::<Utc>::from_timestamp_millis(timestamp_millis)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap());
    (dt.year(), dt.month(), dt.day())
}

/// How long a failed walk waits before the next try. A folder that stays
/// unreadable would otherwise cost a full walk on every status refresh.
const FAILED_WALK_RETRY: Duration = Duration::from_secs(10 * 60);

/// The walks as [`MediaTotal::walk_mark`] saw them before a delete.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WalkMark {
    begun: u64,
    walking: bool,
}

/// The size of the media folders, kept so that reading it needs no walk.
///
/// A still or a temporary still adds its file when its row is inserted. A video
/// is counted by the growth its writer reports. A deleted temporary still and
/// the files a successful cleanup freed are subtracted. Every cleanup also
/// marks the total stale. So does an orphan sweep that deleted something. The
/// next walk replaces a stale total.
#[derive(Default)]
pub(crate) struct MediaTotal {
    state: Mutex<TotalState>,
    /// Held for a whole walk, so two never overlap.
    walk: Mutex<()>,
}

struct TotalState {
    /// `None` until a walk or a saved total gives a number.
    bytes: Option<u64>,
    stale: bool,
    /// Bytes added since the current walk began. The walk may have passed
    /// their folder already.
    added_during_walk: u64,
    /// True from a `begin_walk` that returned true until that walk ends.
    walking: bool,
    /// How many walks have begun. A deleter notes it, in a [`WalkMark`], before
    /// it deletes.
    walks_begun: u64,
    retry_at: Option<Instant>,
    failure_logged: bool,
}

impl Default for TotalState {
    fn default() -> Self {
        Self {
            bytes: None,
            stale: true,
            added_during_walk: 0,
            walking: false,
            walks_begun: 0,
            retry_at: None,
            failure_logged: false,
        }
    }
}

impl MediaTotal {
    fn state(&self) -> MutexGuard<'_, TotalState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn bytes(&self) -> Option<u64> {
        self.state().bytes
    }

    /// Use a total saved by an earlier process until a walk replaces it.
    pub(crate) fn start_from(&self, saved: u64) -> u64 {
        *self.state().bytes.get_or_insert(saved)
    }

    /// Count a file that was just stored. One that can't be read adds nothing.
    pub(crate) fn add_file(&self, path: &Path) {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            self.add(meta.len());
        }
    }

    pub(crate) fn add(&self, len: u64) {
        let mut state = self.state();
        state.bytes = state.bytes.map(|b| b.saturating_add(len));
        state.added_during_walk = state.added_during_walk.saturating_add(len);
    }

    /// Note the walks, before deleting any file. Pass the mark to
    /// [`MediaTotal::remove`].
    pub(crate) fn walk_mark(&self) -> WalkMark {
        let state = self.state();
        WalkMark {
            begun: state.walks_begun,
            walking: state.walking,
        }
    }

    /// Take a deleted file's bytes off the total. `mark` is what
    /// [`MediaTotal::walk_mark`] gave before the file was deleted. Any walk that
    /// overlapped the time from the mark to now may have counted the file or
    /// left it out. That is a walk under way at the mark, or one that began
    /// since. Walks never overlap, so a walk under way now is one of the two.
    /// After any of them the total is marked stale, and the next refresh walks
    /// again.
    pub(crate) fn remove(&self, len: u64, mark: WalkMark) {
        let mut state = self.state();
        state.bytes = state.bytes.map(|b| b.saturating_sub(len));
        if mark.walking || state.walks_begun != mark.begun {
            state.stale = true;
        }
    }

    /// Delete one file through `media` and take its bytes off the total. The
    /// walk mark is taken before the delete, as [`MediaTotal::remove`] needs.
    /// Returns the bytes freed: 0 when the file is gone.
    pub(crate) fn delete_counted(&self, media: &MediaManager, path: &Path) -> Result<u64> {
        let mark = self.walk_mark();
        let freed = media.delete_file(path)?;
        self.remove(freed, mark);
        Ok(freed)
    }

    pub(crate) fn mark_stale(&self) {
        self.state().stale = true;
    }

    /// Walk the media folders if the total is stale. Returns the new total, or
    /// `None` when there was nothing to do or the walk failed.
    pub(crate) fn refresh(&self, media: &MediaManager) -> Option<u64> {
        let _walking = self.walk.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.begin_walk(Instant::now()) {
            return None;
        }
        let screenshots = media.dir_size("screenshots");
        let audio = media.dir_size("audio");
        let walked = DirSize {
            bytes: screenshots.bytes.saturating_add(audio.bytes),
            error: screenshots.error.or(audio.error),
        };
        self.finish_walk(walked, Instant::now())
    }

    /// The stale flag is cleared here and not in `finish_walk`, so a cleanup that
    /// ends during the walk leaves the total stale.
    fn begin_walk(&self, now: Instant) -> bool {
        let mut state = self.state();
        if !state.stale || state.retry_at.is_some_and(|at| now < at) {
            return false;
        }
        state.stale = false;
        state.walking = true;
        state.walks_begun = state.walks_begun.wrapping_add(1);
        state.added_during_walk = 0;
        true
    }

    /// A file stored during the walk can be counted twice, until the next walk.
    /// Leaving it out could drop it.
    fn finish_walk(&self, walked: DirSize, now: Instant) -> Option<u64> {
        let mut state = self.state();
        state.walking = false;
        let total = walked.bytes.saturating_add(state.added_during_walk);
        if let Some(error) = walked.error {
            // With no total to keep, the part that could be read beats a zero.
            state.bytes.get_or_insert(total);
            Self::record_failure(&mut state, &error, now);
            return None;
        }
        state.bytes = Some(total);
        state.retry_at = None;
        state.failure_logged = false;
        Some(total)
    }

    /// For a walk that ended without reaching `finish_walk`. With no total to
    /// keep, counting starts at 0. Returns whether it logged the failure.
    pub(crate) fn walk_failed(&self, error: &str) -> bool {
        let mut state = self.state();
        state.walking = false;
        state.bytes.get_or_insert(0);
        Self::record_failure(&mut state, error, Instant::now())
    }

    /// Returns whether it logged the failure.
    fn record_failure(state: &mut TotalState, error: &str, now: Instant) -> bool {
        state.stale = true;
        state.retry_at = Some(now + FAILED_WALK_RETRY);
        let first = !std::mem::replace(&mut state.failure_logged, true);
        if first {
            log::warn!(
                "Can't measure the stored media: {error}. Disk use keeps its last total, \
                 and later failures aren't logged until a walk works."
            );
        }
        first
    }
}

/// Marks the total stale when dropped, so every way out of a cleanup does it.
pub(crate) struct StaleOnDrop(pub(crate) Arc<MediaTotal>);

impl Drop for StaleOnDrop {
    fn drop(&mut self) {
        self.0.mark_stale();
    }
}

/// What a walk of one media folder found.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct DirSize {
    /// The size of every file that could be read.
    pub(crate) bytes: u64,
    /// The first thing that could not be read. `bytes` is too low if set.
    pub(crate) error: Option<String>,
}

impl DirSize {
    /// A file or folder that a cleanup deleted during the walk is not an error.
    fn note(&mut self, path: &Path, e: &std::io::Error) {
        if e.kind() != std::io::ErrorKind::NotFound && self.error.is_none() {
            self.error = Some(format!("{}: {e}", path.display()));
        }
    }
}

/// Owns the base directory and all file lifecycle operations.
/// Permission policy is enforced here: files get 0o600, directories get 0o700.
#[derive(Clone)]
pub struct MediaManager {
    base_dir: PathBuf,
    canonical_base: PathBuf,
    /// Every folder `allocate_path` has returned a path in, resolved. Clones
    /// share it. It grows by one folder per media type and day.
    write_folders: Arc<Mutex<HashSet<PathBuf>>>,
}

impl MediaManager {
    pub fn new(base_dir: PathBuf) -> Result<Self> {
        let canonical_base = std::fs::canonicalize(&base_dir).map_err(|e| {
            crate::error::StorageError::Other(format!(
                "cannot canonicalize storage root {}: {}",
                base_dir.display(),
                e
            ))
        })?;
        Ok(Self {
            base_dir,
            canonical_base,
            write_folders: Arc::default(),
        })
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    fn screenshots_dir(&self) -> PathBuf {
        self.canonical_base.join("screenshots")
    }

    /// Whether `path`, as [`MediaManager::allocate_path`] writes it, is inside
    /// the screenshots folder. Compares the path only.
    pub fn is_screenshot_path(&self, path: &Path) -> bool {
        path.starts_with(self.screenshots_dir())
            && !path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
    }

    /// Whether the screenshots folder is there. False when it can't be checked.
    pub fn screenshots_dir_exists(&self) -> bool {
        self.screenshots_dir().is_dir()
    }

    /// Verify that a path resolves to a location under the storage root.
    ///
    /// Always uses canonical (resolved) paths so that symlinks and `..`
    /// segments cannot bypass the check.
    pub(crate) fn validate_path(&self, path: &Path) -> Result<()> {
        // Try to canonicalize the full path first.
        if let Ok(canonical_path) = std::fs::canonicalize(path)
            && canonical_path.starts_with(&self.canonical_base)
        {
            return Ok(());
        }

        // For paths that don't exist yet, canonicalize the parent.
        if let Some(parent) = path.parent()
            && let Ok(canonical_parent) = std::fs::canonicalize(parent)
            && canonical_parent.starts_with(&self.canonical_base)
        {
            return Ok(());
        }

        Err(crate::error::StorageError::Other(format!(
            "path outside storage root: {}",
            path.display()
        )))
    }

    /// Write bytes to path with owner-only permissions (0o600) set at creation
    /// time to avoid a window where the file is more permissive.
    pub fn write_file(&self, path: &Path, data: &[u8]) -> Result<()> {
        self.validate_path(path)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(FILE_MODE)
            .open(path)?;
        file.write_all(data)?;
        // Enforce permissions even if the file already existed.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(FILE_MODE))?;
        Ok(())
    }

    /// Create a new file with owner-only permissions and write bytes to it.
    /// Fails if anything already sits at `path`, a symlink included, so the
    /// write can never follow a planted link out of the storage root.
    pub(crate) fn write_new_file(&self, path: &Path, data: &[u8]) -> Result<()> {
        self.validate_path(path)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(path)?;
        file.write_all(data)?;
        file.set_permissions(std::fs::Permissions::from_mode(FILE_MODE))?;
        Ok(())
    }

    /// Move (rename) a file from one path to another, then set 0o600.
    /// The `from` path is not validated because it may be in a staging
    /// directory outside base_dir. The `to` path must be under base_dir.
    /// Rejects non-regular files (symlinks, directories, devices) to prevent
    /// set_permissions from following a symlink to an unintended target.
    pub fn move_file(&self, from: &Path, to: &Path) -> Result<()> {
        let from_meta = std::fs::symlink_metadata(from)?;
        if !from_meta.file_type().is_file() {
            return Err(crate::error::StorageError::Other(format!(
                "refusing to move non-regular file: {}",
                from.display()
            )));
        }
        self.validate_path(to)?;
        std::fs::rename(from, to)?;
        if let Err(e) = std::fs::set_permissions(to, std::fs::Permissions::from_mode(FILE_MODE)) {
            let _ = std::fs::remove_file(to);
            return Err(e.into());
        }
        Ok(())
    }

    /// Delete a file, returning bytes freed.
    ///
    /// `Ok(0)` is ambiguous. It comes back when the file was already gone, and
    /// also when this call deleted a zero-byte file. Summing the result is
    /// safe. After the call, `std::fs::metadata` reports `NotFound` either way,
    /// so it cannot tell them apart. To know whether a file exists, check
    /// before calling, and only trust that check if nothing else can create or
    /// delete the file in between.
    pub fn delete_file(&self, path: &Path) -> Result<u64> {
        // Validate before any I/O to avoid leaking metadata for paths outside
        // the storage root. If validation fails because the file (and its
        // parent) are already gone, that's a benign NotFound — return Ok(0).
        if let Err(e) = self.validate_path(path) {
            if !path.exists() && path.parent().map(|p| !p.exists()).unwrap_or(false) {
                return Ok(0);
            }
            return Err(e);
        }
        let size = match std::fs::metadata(path) {
            Ok(meta) => meta.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        match std::fs::remove_file(path) {
            Ok(()) => Ok(size),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(e) => Err(e.into()),
        }
    }

    /// Delete a file that no database row names, unless this process may be
    /// writing in its folder. Returns the bytes freed, or `None` if it kept the
    /// file.
    ///
    /// Every media file is written to a path from [`MediaManager::allocate_path`],
    /// which records the folder first. In any other folder the file is from an
    /// earlier process. The daemon's instance lock means that process has ended,
    /// so no row for the file can still arrive. The folder counts and not the
    /// file name, because ImageIO writes a hidden file with another name and
    /// then renames it.
    pub(crate) fn delete_orphan(&self, path: &Path) -> Result<Option<u64>> {
        // Held over the delete, so `allocate_path` can't return a path here
        // between the check and the delete.
        let write_folders = self.write_folders();
        if in_write_folder(&write_folders, path) {
            return Ok(None);
        }
        self.delete_file(path).map(Some)
    }

    /// Whether [`MediaManager::delete_orphan`] would keep `path` now.
    pub(crate) fn may_be_writing(&self, path: &Path) -> bool {
        in_write_folder(&self.write_folders(), path)
    }

    fn write_folders(&self) -> MutexGuard<'_, HashSet<PathBuf>> {
        self.write_folders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Set owner-only permissions (0o600) on an existing file.
    /// Use after external writes (e.g. encode_heif) that bypass MediaManager.
    ///
    /// Design deviation: the design specifies routing all writes through
    /// write_file(). However, encode_heif is an external function from the
    /// capture crate that writes directly to a path and cannot be wrapped.
    /// harden_file closes the permission window immediately after the write.
    pub fn harden_file(&self, path: &Path) -> Result<()> {
        self.validate_path(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(FILE_MODE))?;
        Ok(())
    }

    /// Validate that a subdir name is a simple relative component (no `/`, `\`,
    /// `..`, null bytes, or absolute paths).
    fn validate_subdir(subdir: &str) -> Result<()> {
        if subdir.is_empty()
            || subdir.contains('/')
            || subdir.contains('\\')
            || subdir.contains('\0')
            || subdir.contains("..")
            || Path::new(subdir).is_absolute()
        {
            return Err(crate::error::StorageError::Other(format!(
                "invalid subdir: {subdir}"
            )));
        }
        Ok(())
    }

    /// Every file under base_dir/subdir. A missing folder is empty.
    ///
    /// For the orphan sweep, so it is an error if the list could be incomplete.
    /// A folder that can't be read is one, and so is a symlink, because a row
    /// may name a file through it.
    pub(crate) fn walk_files(&self, subdir: &str) -> Result<Vec<PathBuf>> {
        Self::validate_subdir(subdir)?;
        let dir = self.base_dir.join(subdir);
        let mut files = Vec::new();
        match dir.symlink_metadata() {
            Ok(meta) => walk_files_recursive(&dir, meta.file_type(), &mut files)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(cannot_list(&dir, &e)),
        }
        Ok(files)
    }

    /// Sum the size (in bytes) of all files under base_dir/subdir. A missing
    /// folder is empty.
    /// Refuses to follow a symlinked root directory.
    pub(crate) fn dir_size(&self, subdir: &str) -> DirSize {
        let mut size = DirSize::default();
        if let Err(e) = Self::validate_subdir(subdir) {
            size.error = Some(e.to_string());
            return size;
        }
        let dir = self.base_dir.join(subdir);
        match dir.symlink_metadata() {
            Ok(m) if m.file_type().is_symlink() => {
                log::warn!("refusing to size symlinked directory: {}", dir.display());
            }
            Ok(_) => dir_size_recursive(&dir, &mut size),
            Err(e) => size.note(&dir, &e),
        }
        size
    }

    /// Allocate a canonical file path under base_dir/subdir/YYYY/MM/DD/.
    /// Creates parent directories with mode 0o700. From here on, the orphan
    /// sweep deletes nothing in that folder. Creates the file itself, empty and
    /// owner-only, and refuses a path where anything exists. So no two calls
    /// get one path while its file exists, and a stored file is never handed
    /// out to be written again. The caller writes over the empty file.
    pub fn allocate_path(
        &self,
        subdir: &str,
        timestamp: i64,
        id: &str,
        ext: &str,
    ) -> Result<PathBuf> {
        Self::validate_subdir(subdir)?;
        let id = sanitize_id(id);
        let (year, month, day) = date_parts(timestamp);
        let parent = self
            .base_dir
            .join(subdir)
            .join(format!("{}/{:02}/{:02}", year, month, day));

        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(DIR_MODE)
            .create(&parent)?;

        let canonical_parent = std::fs::canonicalize(&parent)?;
        if !canonical_parent.starts_with(&self.canonical_base) {
            return Err(crate::error::StorageError::Other(
                "path escaped storage root".into(),
            ));
        }
        let path = canonical_parent.join(format!("{}_{}.{}", timestamp, id, ext));
        self.write_folders().insert(canonical_parent);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(&path)?;
        Ok(path)
    }
}

/// True too when the folder can't be resolved, so that the file is kept.
fn in_write_folder(write_folders: &HashSet<PathBuf>, path: &Path) -> bool {
    match path.parent().map(std::fs::canonicalize) {
        Some(Ok(folder)) => write_folders.contains(&folder),
        _ => true,
    }
}

fn cannot_list(path: &Path, why: &dyn std::fmt::Display) -> crate::error::StorageError {
    crate::error::StorageError::Other(format!("can't list {}: {why}", path.display()))
}

fn walk_files_recursive(
    path: &Path,
    kind: std::fs::FileType,
    files: &mut Vec<PathBuf>,
) -> Result<()> {
    if kind.is_symlink() {
        return Err(cannot_list(path, &"it is a symlink"));
    }
    if kind.is_file() {
        files.push(path.to_path_buf());
    }
    if kind.is_dir() {
        for entry in std::fs::read_dir(path).map_err(|e| cannot_list(path, &e))? {
            let entry = entry.map_err(|e| cannot_list(path, &e))?;
            let kind = entry.file_type().map_err(|e| cannot_list(path, &e))?;
            walk_files_recursive(&entry.path(), kind, files)?;
        }
    }
    Ok(())
}

fn dir_size_recursive(dir: &Path, size: &mut DirSize) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => return size.note(dir, &e),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                size.note(dir, &e);
                continue;
            }
        };
        let path = entry.path();
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => dir_size_recursive(&path, size),
            Ok(ft) if ft.is_file() => match std::fs::symlink_metadata(&path) {
                Ok(meta) => size.bytes = size.bytes.saturating_add(meta.len()),
                Err(e) => size.note(&path, &e),
            },
            Ok(_) => {}
            Err(e) => size.note(&path, &e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_path_request_waits_for_an_orphan_delete() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let deleting = mgr.write_folders();
        let (tx, rx) = std::sync::mpsc::channel();
        let request = std::thread::spawn({
            let mgr = mgr.clone();
            move || tx.send(mgr.allocate_path("audio", 1_000, "mic", "opus").unwrap())
        });
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        assert!(
            !dir.path().join("audio/1970/01/01/1000_mic.opus").exists(),
            "the file is created only once its folder is recorded"
        );
        drop(deleting);

        let path = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        request.join().unwrap().unwrap();
        std::fs::write(&path, b"new").unwrap();
        assert_eq!(mgr.delete_orphan(&path).unwrap(), None);
        assert!(path.exists());
    }

    #[test]
    fn an_orphan_is_kept_when_its_folder_cannot_be_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let path = dir.path().join("audio/gone/a.opus");
        assert_eq!(mgr.delete_orphan(&path).unwrap(), None);
    }

    #[test]
    fn write_file_sets_owner_only_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let path = dir.path().join("test.dat");
        mgr.write_file(&path, b"secret data").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "file should be owner-only (0o600), got {:#o}",
            mode
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"secret data");
    }

    #[test]
    fn move_file_sets_owner_only_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();

        let src = dir.path().join("src.dat");
        std::fs::write(&src, b"audio data").unwrap();

        let dest = dir.path().join("dest.dat");
        mgr.move_file(&src, &dest).unwrap();

        assert!(!src.exists(), "source should be removed after move");
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "moved file should be 0o600, got {:#o}", mode);
        assert_eq!(std::fs::read(&dest).unwrap(), b"audio data");
    }

    #[test]
    fn delete_file_returns_bytes_freed() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let path = dir.path().join("deleteme.dat");
        std::fs::write(&path, [0u8; 256]).unwrap();

        let freed = mgr.delete_file(&path).unwrap();
        assert_eq!(freed, 256);
        assert!(!path.exists());
    }

    #[test]
    fn delete_file_returns_zero_for_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let freed = mgr.delete_file(&dir.path().join("nope.dat")).unwrap();
        assert_eq!(freed, 0);
    }

    #[test]
    fn harden_file_sets_permissions_on_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let path = dir.path().join("existing.dat");
        std::fs::write(&path, b"content").unwrap();

        mgr.harden_file(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn allocate_path_creates_dirs_with_0o700() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let ts: i64 = 1774094400000;

        let path = mgr
            .allocate_path("screenshots", ts, "display1", "heif")
            .unwrap();
        assert!(path.is_absolute());

        let parent = path.parent().unwrap();
        assert!(parent.is_dir());
        let mode = std::fs::metadata(parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "parent dir should be 0o700, got {:#o}", mode);
    }

    #[test]
    fn allocate_path_sanitizes_id() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let ts: i64 = 1774094400000;

        let path = mgr
            .allocate_path("screenshots", ts, "../evil", "heif")
            .unwrap();
        let filename = path.file_name().unwrap().to_string_lossy();
        assert!(
            !filename.contains(".."),
            "path traversal should be sanitized"
        );
    }

    #[test]
    fn allocate_path_sanitizes_traversal_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let ts: i64 = 1774094400000;

        let result = mgr.allocate_path("screenshots", ts, "../../etc/passwd", "heif");
        assert!(result.is_ok());
        let path = result.unwrap();
        let canonical_base = std::fs::canonicalize(dir.path()).unwrap();
        assert!(path.starts_with(&canonical_base));
    }

    /// Design section 1.9: a path and an offset always name one picture. The
    /// file is created with the path, so two calls can never share it while
    /// the file exists.
    #[test]
    fn allocate_path_never_shares_a_path_while_its_file_exists() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let ts: i64 = 1774094400000;
        let path = mgr.allocate_path("screenshots", ts, "d", "mov").unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.len(), 0);
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        for _ in 0..2 {
            let refused = mgr
                .allocate_path("screenshots", ts, "d", "mov")
                .unwrap_err();
            assert!(
                matches!(&refused, crate::error::StorageError::Io(e)
                    if e.kind() == std::io::ErrorKind::AlreadyExists),
                "{refused}"
            );
            assert!(!refused.to_string().contains('/'), "{refused}");
            std::fs::write(&path, b"x").unwrap();
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"x");
        let other = mgr.allocate_path("screenshots", ts, "e", "mov").unwrap();
        assert_ne!(other, path);
    }

    #[test]
    fn walk_files_collects_recursively() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let sub = dir.path().join("screenshots/2026/03/21");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("a.heif"), b"x").unwrap();
        std::fs::write(sub.join("b.heif"), b"y").unwrap();

        let files = mgr.walk_files("screenshots").unwrap();
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn walk_files_returns_empty_for_missing_subdir() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let files = mgr.walk_files("nonexistent").unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn walk_files_fails_when_the_list_could_be_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let locked = dir.path().join("audio/locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = mgr.walk_files("audio");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(unreadable.is_err());
        assert!(mgr.walk_files("audio").unwrap().is_empty());

        std::os::unix::fs::symlink(&locked, dir.path().join("audio/link")).unwrap();
        assert!(mgr.walk_files("audio").is_err());
        std::os::unix::fs::symlink(&locked, dir.path().join("screenshots")).unwrap();
        assert!(mgr.walk_files("screenshots").is_err());
    }

    fn read(bytes: u64) -> DirSize {
        DirSize { bytes, error: None }
    }

    fn failed(bytes: u64) -> DirSize {
        DirSize {
            bytes,
            error: Some("no access".into()),
        }
    }

    #[test]
    fn dir_size_reports_a_folder_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let locked = dir.path().join("audio/locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(dir.path().join("audio/a.opus"), [0u8; 100]).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let size = mgr.dir_size("audio");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(size.bytes, 100);
        assert!(size.error.unwrap().contains("locked"));
    }

    #[test]
    fn a_file_added_during_a_walk_is_not_lost() {
        let total = MediaTotal::default();
        let now = Instant::now();
        assert!(total.begin_walk(now));
        total.add(50);
        assert_eq!(total.finish_walk(read(100), now), Some(150));
        assert_eq!(total.bytes(), Some(150));

        total.mark_stale();
        assert!(total.begin_walk(now));
        assert_eq!(
            total.finish_walk(read(150), now),
            Some(150),
            "bytes added in an earlier walk must not count again"
        );
    }

    #[test]
    fn a_cleanup_that_ends_during_a_walk_leaves_the_total_stale() {
        let total = MediaTotal::default();
        let now = Instant::now();
        assert!(total.begin_walk(now));
        total.mark_stale();
        total.finish_walk(read(100), now);
        assert!(total.begin_walk(now), "a new walk is due");
        total.finish_walk(read(40), now);
        assert!(!total.begin_walk(now), "nothing is stale now");
    }

    #[test]
    fn a_walk_that_ends_before_the_subtraction_leads_to_another_walk() {
        let total = MediaTotal::default();
        let now = Instant::now();
        let before_the_delete = total.walk_mark();
        assert!(total.begin_walk(now));
        total.finish_walk(read(60), now);
        total.remove(40, before_the_delete);
        assert!(
            total.begin_walk(now),
            "the walk may already have left the deleted file out"
        );
    }

    #[test]
    fn a_walk_under_way_at_the_mark_leads_to_another_walk() {
        let total = MediaTotal::default();
        let now = Instant::now();
        assert!(total.begin_walk(now));
        let before_the_delete = total.walk_mark();
        total.finish_walk(read(60), now);
        total.remove(40, before_the_delete);
        assert!(
            total.begin_walk(now),
            "the walk may have left the deleted file out"
        );
    }

    #[test]
    fn a_counted_delete_during_a_walk_leads_to_another_walk() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let path = mgr
            .allocate_path("screenshots", 1_000, "1", "heif")
            .unwrap();
        std::fs::write(&path, [0u8; 40]).unwrap();
        let total = MediaTotal::default();
        let now = Instant::now();
        total.start_from(100);
        assert!(total.begin_walk(now));
        assert_eq!(total.delete_counted(&mgr, &path).unwrap(), 40);
        assert!(!path.exists());
        total.finish_walk(read(100), now);
        assert!(
            total.begin_walk(now),
            "the walk may have counted the deleted file"
        );
    }

    #[test]
    fn a_failed_walk_is_no_longer_under_way() {
        let total = MediaTotal::default();
        assert!(total.begin_walk(Instant::now()));
        total.walk_failed("gone");
        assert!(!total.state().walking);
    }

    /// A walk that counted a file must not undo that file's delete for good.
    #[test]
    fn a_delete_during_a_walk_leads_to_another_walk() {
        let total = MediaTotal::default();
        let now = Instant::now();
        assert!(total.begin_walk(now));
        total.finish_walk(read(100), now);
        total.remove(40, total.walk_mark());
        assert_eq!(total.bytes(), Some(60));
        assert!(
            !total.begin_walk(now),
            "a delete with no walk under way marks nothing"
        );

        total.mark_stale();
        assert!(total.begin_walk(now));
        total.remove(10, total.walk_mark());
        total.finish_walk(read(60), now);
        assert!(
            total.begin_walk(now),
            "the walk may have counted the deleted file"
        );
    }

    #[test]
    fn a_failed_walk_keeps_the_total_and_tries_again_later() {
        let total = MediaTotal::default();
        let now = Instant::now();
        total.start_from(500);
        assert!(total.begin_walk(now));
        assert_eq!(total.finish_walk(failed(100), now), None);

        assert_eq!(total.bytes(), Some(500));
        assert!(total.state().stale);
        assert!(!total.begin_walk(now), "not on the next refresh");
        assert!(total.begin_walk(now + FAILED_WALK_RETRY));
        assert_eq!(total.finish_walk(read(300), now), Some(300));
    }

    #[test]
    fn a_failed_first_walk_reports_what_it_could_read() {
        let total = MediaTotal::default();
        let now = Instant::now();
        assert!(total.begin_walk(now));
        total.finish_walk(failed(100), now);
        assert_eq!(total.bytes(), Some(100));
    }

    #[test]
    fn inserts_still_count_after_the_first_walk_crashed() {
        let total = MediaTotal::default();
        assert!(total.begin_walk(Instant::now()));
        total.walk_failed("panicked");
        total.add(50);
        assert_eq!(total.bytes(), Some(50));
    }

    #[test]
    fn a_failure_is_logged_once_until_a_walk_works() {
        let total = MediaTotal::default();
        let now = Instant::now();
        assert!(total.walk_failed("no access"));
        assert!(!total.walk_failed("no access"));
        total.finish_walk(read(1), now);
        assert!(total.walk_failed("no access"));
    }

    #[test]
    fn dir_size_sums_files() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let sub = dir.path().join("audio");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("a.opus"), [0u8; 100]).unwrap();
        std::fs::write(sub.join("b.opus"), [0u8; 200]).unwrap();

        assert_eq!(mgr.dir_size("audio"), read(300));
    }

    #[test]
    fn dir_size_returns_zero_for_missing_subdir() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        assert_eq!(mgr.dir_size("nonexistent"), read(0));
    }

    #[test]
    fn write_file_rejects_path_outside_base() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("storage")).unwrap();
        let mgr = MediaManager::new(dir.path().join("storage")).unwrap();
        let outside = dir.path().join("outside.dat");
        let result = mgr.write_file(&outside, b"data");
        assert!(result.is_err());
    }

    #[test]
    fn delete_file_rejects_path_outside_base() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("storage")).unwrap();
        let mgr = MediaManager::new(dir.path().join("storage")).unwrap();
        let outside = dir.path().join("outside.dat");
        std::fs::write(&outside, b"data").unwrap();
        let result = mgr.delete_file(&outside);
        assert!(result.is_err());
        assert!(outside.exists(), "file outside base should not be deleted");
    }

    #[test]
    fn harden_file_rejects_path_outside_base() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("storage")).unwrap();
        let mgr = MediaManager::new(dir.path().join("storage")).unwrap();
        let outside = dir.path().join("outside.dat");
        std::fs::write(&outside, b"data").unwrap();
        let result = mgr.harden_file(&outside);
        assert!(result.is_err());
    }

    #[test]
    fn move_file_rejects_destination_outside_base() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("storage")).unwrap();
        let mgr = MediaManager::new(dir.path().join("storage")).unwrap();
        let src = dir.path().join("storage/src.dat");
        std::fs::write(&src, b"data").unwrap();
        let outside_dest = dir.path().join("outside.dat");
        let result = mgr.move_file(&src, &outside_dest);
        assert!(result.is_err());
        assert!(src.exists(), "source should not be moved to outside path");
    }

    #[test]
    fn move_file_rejects_symlink_source() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();

        let real_file = dir.path().join("real.dat");
        std::fs::write(&real_file, b"target data").unwrap();
        let symlink = dir.path().join("link.dat");
        std::os::unix::fs::symlink(&real_file, &symlink).unwrap();

        let dest = dir.path().join("dest.dat");
        let result = mgr.move_file(&symlink, &dest);
        assert!(result.is_err(), "should reject symlink source");
        assert!(symlink.exists(), "symlink should not be moved");
    }

    #[test]
    fn write_file_creates_with_restricted_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        let path = dir.path().join("atomic.dat");
        mgr.write_file(&path, b"secret").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "file should be created with 0o600, got {:#o}",
            mode
        );
    }

    #[test]
    fn dir_size_refuses_symlinked_subdir() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();

        // Create a real directory with files outside the expected subdir
        let real_dir = dir.path().join("real_audio");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::write(real_dir.join("a.opus"), [0u8; 500]).unwrap();

        // Symlink the subdir to the real directory
        let symlink_dir = dir.path().join("audio");
        std::os::unix::fs::symlink(&real_dir, &symlink_dir).unwrap();

        assert_eq!(
            mgr.dir_size("audio"),
            read(0),
            "should refuse to size a symlinked subdir"
        );
    }

    #[test]
    fn screenshot_paths_are_compared_without_touching_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let media = MediaManager::new(link).unwrap();
        assert!(!media.screenshots_dir_exists());

        let path = media
            .allocate_path("screenshots", 1_700_000_000_000, "d", "heif")
            .unwrap();
        assert!(media.is_screenshot_path(&path), "the file does not exist");
        assert!(media.screenshots_dir_exists());

        let root = real.canonicalize().unwrap();
        for outside in [
            "audio/a.heif",
            "screenshots/../a.heif",
            "screenshots2/a.heif",
        ] {
            assert!(!media.is_screenshot_path(&root.join(outside)), "{outside}");
        }
    }
}
