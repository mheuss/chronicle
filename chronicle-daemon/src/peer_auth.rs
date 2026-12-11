//! The container-secret authenticator for the IPC handshake (CHR-219).

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chronicle_ipc::PeerAuthenticator;
use subtle::ConstantTimeEq;

/// Writes and checks the per-run secret that gates the IPC socket.
pub struct ContainerSecretAuthenticator {
    path: PathBuf,
    expected: String,
}

impl ContainerSecretAuthenticator {
    pub fn new(path: PathBuf) -> Self {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("OS CSPRNG");
        let mut expected = String::with_capacity(64);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(expected, "{b:02x}");
        }
        Self { path, expected }
    }

    #[cfg(test)]
    fn expected_for_test(&self) -> &str {
        &self.expected
    }
}

impl PeerAuthenticator for ContainerSecretAuthenticator {
    fn install(&self) -> std::io::Result<()> {
        let dir: &Path = self.path.parent().unwrap_or_else(|| Path::new("."));
        // Derive the temp name from the secret's own filename, so a different
        // secret path never collides on a hardcoded "ipc.secret.tmp".
        let mut tmp_name = self
            .path
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("ipc.secret"))
            .to_os_string();
        tmp_name.push(".tmp");
        let tmp = dir.join(tmp_name);
        let write = || -> std::io::Result<()> {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            // Set the mode explicitly: OpenOptions::mode is a no-op when a
            // leftover tmp file already exists, so fchmod regardless.
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            f.write_all(self.expected.as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, &self.path)
        };
        write().map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!("ipc.secret at {}: {e}", self.path.display()),
            )
        })
    }

    fn verify(&self, presented: &[u8]) -> bool {
        presented.ct_eq(self.expected.as_bytes()).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn install_writes_a_64_hex_char_secret_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ipc.secret");
        let auth = ContainerSecretAuthenticator::new(path.clone());
        auth.install().unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert_eq!(body.len(), 64, "32 bytes as hex");
        assert!(body.bytes().all(|b| b.is_ascii_hexdigit()));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "owner-only, got {mode:#o}");
    }

    #[test]
    fn verify_is_true_for_the_written_secret_and_false_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ipc.secret");
        let auth = ContainerSecretAuthenticator::new(path.clone());
        auth.install().unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(auth.verify(written.as_bytes()));
        assert!(!auth.verify(b"wrong"));
        assert!(!auth.verify(b""));
    }

    #[test]
    fn each_instance_generates_a_different_secret() {
        let a = ContainerSecretAuthenticator::new("/tmp/unused-a".into());
        let b = ContainerSecretAuthenticator::new("/tmp/unused-b".into());
        assert_ne!(a.expected_for_test(), b.expected_for_test());
    }

    #[test]
    fn install_derives_the_temp_name_from_the_secret_filename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("other.secret");
        let auth = ContainerSecretAuthenticator::new(path.clone());
        auth.install().unwrap();
        assert!(path.exists());
        assert!(
            !dir.path().join("ipc.secret.tmp").exists(),
            "the temp name follows the secret filename, not a hardcoded ipc.secret.tmp"
        );
    }
}
