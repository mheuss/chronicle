//! Where Chronicle keeps its data, and the app group that names the folder.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// The App Group container ID shared by the daemon and the UI.
pub const APP_GROUP_ID: &str = "7TJEE2YF4G.chronicle";

/// Why [`data_root`] could not resolve a directory.
#[derive(Debug, thiserror::Error)]
pub enum DataRootError {
    #[error("CHRONICLE_DATA_DIR must be an absolute path, got \"{}\"", .0.display())]
    RelativeOverride(PathBuf),
    #[error("HOME must be an absolute path to find the app group container, got \"{}\"", .0.display())]
    RelativeHome(PathBuf),
}

/// Chronicle's data root: `override_dir` when it is set and not empty, else the
/// App Group container under `home`. The override comes from `CHRONICLE_DATA_DIR`.
/// A relative override or home is an error. Each process would otherwise resolve
/// it against its own working directory.
pub fn data_root(home: &Path, override_dir: Option<&OsStr>) -> Result<PathBuf, DataRootError> {
    match override_dir {
        Some(dir) if !dir.is_empty() => {
            let dir = PathBuf::from(dir);
            if dir.is_absolute() {
                Ok(dir)
            } else {
                Err(DataRootError::RelativeOverride(dir))
            }
        }
        _ if !home.is_absolute() => Err(DataRootError::RelativeHome(home.to_path_buf())),
        _ => Ok(home.join("Library/Group Containers").join(APP_GROUP_ID)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/Users/someone";
    const GROUP_ROOT: &str = "/Users/someone/Library/Group Containers/7TJEE2YF4G.chronicle";

    #[test]
    fn data_root_is_the_group_container_without_an_override() {
        assert_eq!(
            data_root(Path::new(HOME), None).unwrap(),
            PathBuf::from(GROUP_ROOT)
        );
    }

    #[test]
    fn data_root_ignores_an_empty_override() {
        assert_eq!(
            data_root(Path::new(HOME), Some(OsStr::new(""))).unwrap(),
            PathBuf::from(GROUP_ROOT)
        );
    }

    #[test]
    fn data_root_uses_an_absolute_override() {
        assert_eq!(
            data_root(Path::new(HOME), Some(OsStr::new("/tmp/chronicle-dev"))).unwrap(),
            PathBuf::from("/tmp/chronicle-dev")
        );
    }

    #[test]
    fn data_root_rejects_a_relative_override() {
        let err = data_root(Path::new(HOME), Some(OsStr::new("data"))).unwrap_err();
        assert!(matches!(&err, DataRootError::RelativeOverride(dir) if dir == Path::new("data")));
        assert_eq!(
            err.to_string(),
            "CHRONICLE_DATA_DIR must be an absolute path, got \"data\""
        );
    }

    #[test]
    fn data_root_rejects_an_empty_or_relative_home() {
        for home in ["", "home"] {
            let err = data_root(Path::new(home), None).unwrap_err();
            assert!(matches!(&err, DataRootError::RelativeHome(h) if h == Path::new(home)));
        }
        let dir = data_root(Path::new(""), Some(OsStr::new("/tmp/chronicle-dev"))).unwrap();
        assert_eq!(dir, Path::new("/tmp/chronicle-dev"));
    }
}
