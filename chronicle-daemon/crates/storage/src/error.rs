use thiserror::Error;

/// Errors that can occur during storage operations.
#[derive(Debug, Error)]
pub enum StorageError {
    /// SQLite query or schema error.
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    /// Connection pool exhausted or initialization failure.
    #[error("connection pool error: {0}")]
    Pool(#[from] r2d2::Error),

    /// Filesystem read/write error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// A spawned blocking task panicked or was cancelled.
    #[error("task join error: {0}")]
    Join(#[from] tokio::task::JoinError),

    /// An audio insert carried transcript text but no `whisper_model`. That
    /// row would read as both "has speech" and "needs transcription".
    #[error("audio segment has a transcript but no whisper_model")]
    TranscriptWithoutModel,

    /// The playback decoder failed for a row that still exists.
    #[error("audio decode failed: {0}")]
    Decode(String),

    /// Catch-all for errors that don't fit another variant.
    #[error("{0}")]
    Other(String),
}

impl StorageError {
    /// What went wrong, for a log line. The full text can hold a file path.
    pub fn for_log(&self) -> String {
        match self {
            Self::Database(e) => match e.sqlite_error_code() {
                Some(code) => format!("{code:?}"),
                None => "database error".into(),
            },
            Self::Pool(_) => "no connection".into(),
            Self::Io(e) => format!("{:?}", e.kind()),
            Self::Join(_) => "task failed".into(),
            Self::Decode(_) => "audio decode failed".into(),
            _ => "storage error".into(),
        }
    }
}

/// Convenience alias for results that carry a [`StorageError`].
pub type Result<T> = std::result::Result<T, StorageError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_error_converts_to_storage_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file missing");
        let storage_err: StorageError = io_err.into();
        assert!(matches!(storage_err, StorageError::Io(_)));
        assert!(storage_err.to_string().contains("file missing"));
    }

    #[test]
    fn the_text_for_a_log_never_holds_a_path() {
        let path = "/Users/someone/chronicle.db";
        let full = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL);
        let errors = [
            StorageError::Database(rusqlite::Error::SqliteFailure(full, Some(path.into()))),
            StorageError::Database(rusqlite::Error::InvalidPath(path.into())),
            StorageError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, path)),
            StorageError::Decode(path.into()),
            StorageError::Other(path.into()),
        ];
        for e in &errors {
            assert!(!e.for_log().contains('/'), "{}", e.for_log());
        }
        assert_eq!(errors[0].for_log(), "DiskFull");
        assert_eq!(errors[2].for_log(), "NotFound");
    }

    #[test]
    fn other_error_displays_message() {
        let err = StorageError::Other("something went wrong".into());
        assert_eq!(err.to_string(), "something went wrong");
    }
}
