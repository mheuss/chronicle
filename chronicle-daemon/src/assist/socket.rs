//! Opens and closes `assist.sock` with the assistant list.

use std::path::PathBuf;
use std::sync::Arc;

use chronicle_ipc::{CancellationToken, IpcServer, ServerError, ServerLimits};

use super::protocol::AssistProtocol;
use super::registry::Registry;

/// The assistants' socket, beside `ipc.sock` in the data root.
pub const ASSIST_SOCKET_NAME: &str = "assist.sock";

/// `assist.sock`. [`AssistSocket::sync`] opens it when the list holds an
/// assistant and closes it when the list is empty.
pub struct AssistSocket {
    path: PathBuf,
    server: Option<IpcServer>,
    registry: Arc<Registry>,
    protocol: Arc<AssistProtocol>,
    cancel: CancellationToken,
    limits: ServerLimits,
}

/// Whether `path` is too long for a Unix socket address.
fn too_long(path: &std::path::Path) -> bool {
    path.as_os_str().len() > crate::MAX_SOCKET_PATH_BYTES
}

impl AssistSocket {
    pub fn new(
        path: PathBuf,
        registry: Arc<Registry>,
        protocol: Arc<AssistProtocol>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            path,
            server: None,
            registry,
            protocol,
            cancel,
            limits: ServerLimits::ASSIST,
        }
    }

    #[cfg(test)]
    fn with_limits(mut self, limits: ServerLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Open the socket if the list isn't empty. Otherwise remove a socket file
    /// an earlier run left. A path too long for a socket leaves it closed,
    /// with one warning that names the limit.
    pub async fn startup(&mut self) -> Result<(), ServerError> {
        if too_long(&self.path) {
            log::warn!(
                "assist.sock stays closed: its path is over the {}-byte limit for a socket",
                crate::MAX_SOCKET_PATH_BYTES
            );
            return Ok(());
        }
        if self.registry.list_len() == 0 {
            match std::fs::remove_file(&self.path) {
                Ok(()) => log::info!("removed a stale {}", self.path.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => log::warn!("could not remove a stale {}: {e}", self.path.display()),
            }
        }
        self.sync().await
    }

    /// Open or close the socket to match the list. A caller that changed the
    /// list holds the registry's write lock. A close returns once the socket
    /// file is gone. A path too long for a socket keeps it closed.
    pub async fn sync(&mut self) -> Result<(), ServerError> {
        let wanted = self.registry.list_len() > 0 && !too_long(&self.path);
        if wanted && self.server.is_none() {
            let server = IpcServer::start_with(
                &self.path,
                self.limits,
                Arc::clone(&self.protocol),
                || Ok(()),
                self.cancel.clone(),
            )
            .await?;
            self.server = Some(server);
        } else if !wanted && let Some(server) = self.server.take() {
            server.shutdown().await;
        }
        Ok(())
    }

    /// Close the socket and wait until its file is gone.
    pub async fn shutdown(&mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::Duration;

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    use crate::assist::clock::TestClock;
    use crate::assist::protocol::LockProbe;
    use crate::assist::testing::{self, ALL, NOON_MS, TestToken};
    use crate::session_lock::LockReading;

    /// `ServerLimits::ASSIST` with a hello deadline no test can outrun.
    const TEST_LIMITS: ServerLimits = ServerLimits {
        hello_deadline: Duration::from_secs(60 * 60),
        ..ServerLimits::ASSIST
    };

    fn assist_socket(
        dir: &Path,
        registry: &Arc<Registry>,
        cancel: &CancellationToken,
    ) -> AssistSocket {
        let lock: LockProbe = Arc::new(|| LockReading::Unlocked);
        let protocol = Arc::new(AssistProtocol::new(Arc::clone(registry), lock));
        AssistSocket::new(
            dir.join(ASSIST_SOCKET_NAME),
            Arc::clone(registry),
            protocol,
            cancel.clone(),
        )
        .with_limits(TEST_LIMITS)
    }

    /// Connect, send `first` as the first line, and return the stream and the
    /// reply line.
    async fn first_line(path: &Path, first: &str) -> (BufReader<UnixStream>, String) {
        let mut stream = BufReader::new(UnixStream::connect(path).await.unwrap());
        stream
            .get_mut()
            .write_all(format!("{first}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        (stream, line)
    }

    async fn hello(path: &Path, token: &str) -> (BufReader<UnixStream>, String) {
        first_line(path, &format!(r#"{{"type":"hello","token":"{token}"}}"#)).await
    }

    /// A started socket over a database that holds one assistant, "Helper".
    async fn open_with_one(
        dir: &Path,
    ) -> (
        Arc<Registry>,
        AssistSocket,
        CancellationToken,
        i64,
        TestToken,
    ) {
        let storage = testing::open_storage(dir).await;
        let (id, token) = testing::add(&storage, "Helper", NOON_MS, ALL).await;
        let registry = Registry::load(storage, Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let mut socket = assist_socket(dir, &registry, &cancel);
        socket.startup().await.unwrap();
        (registry, socket, cancel, id, token)
    }

    #[tokio::test]
    async fn startup_with_an_empty_list_removes_a_stale_socket_file() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let registry = Registry::load(storage, Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let path = dir.path().join(ASSIST_SOCKET_NAME);
        std::fs::write(&path, b"stale").unwrap();

        let mut socket = assist_socket(dir.path(), &registry, &cancel);
        socket.startup().await.unwrap();

        assert!(!path.exists(), "the stale file is gone and nothing listens");
    }

    #[tokio::test]
    async fn startup_with_an_assistant_opens_an_owner_only_socket_that_answers_whoami() {
        let dir = tempfile::tempdir().unwrap();
        let (_registry, mut socket, _cancel, id, token) = open_with_one(dir.path()).await;
        let path = dir.path().join(ASSIST_SOCKET_NAME);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let (mut stream, ack) = hello(&path, token.as_str()).await;
        assert_eq!(ack, "{\"type\":\"hello\",\"ok\":true}\n");
        stream
            .get_mut()
            .write_all(b"{\"type\":\"whoami\"}\n")
            .await
            .unwrap();
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["type"], "whoami");
        assert_eq!(reply["data"]["id"], id);
        assert_eq!(reply["data"]["name"], "Helper");

        socket.shutdown().await;
        assert!(!path.exists(), "shutdown removes the socket file");
    }

    #[tokio::test]
    async fn a_request_before_the_hello_is_refused_as_unauthorized() {
        let dir = tempfile::tempdir().unwrap();
        let (_registry, _socket, _cancel, _id, _token) = open_with_one(dir.path()).await;
        let path = dir.path().join(ASSIST_SOCKET_NAME);

        let (mut stream, line) = first_line(&path, r#"{"type":"whoami"}"#).await;

        let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["code"], "unauthorized");
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).await.unwrap();
        assert!(
            rest.is_empty(),
            "no request is served before a token passes"
        );
    }

    #[tokio::test]
    async fn a_request_line_over_8_kib_gets_request_too_large() {
        let dir = tempfile::tempdir().unwrap();
        let (_registry, _socket, _cancel, _id, token) = open_with_one(dir.path()).await;
        let path = dir.path().join(ASSIST_SOCKET_NAME);
        let (mut stream, ack) = hello(&path, token.as_str()).await;
        assert!(ack.contains("\"ok\":true"), "{ack}");

        // The server can close before the whole line is written.
        let _ = stream.get_mut().write_all(&vec![b'x'; 8 * 1024 + 1]).await;

        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["code"], "request_too_large");
    }

    /// `ipc.sock` fits the socket limit under this root, and `assist.sock`,
    /// three bytes longer, doesn't.
    fn root_too_long_only_for_assist_sock(dir: &Path) -> std::path::PathBuf {
        let limit = crate::MAX_SOCKET_PATH_BYTES;
        let pad = limit - dir.as_os_str().len() - "/".len() - "/ipc.sock".len();
        let root = dir.join("r".repeat(pad));
        std::fs::create_dir(&root).unwrap();
        assert_eq!(root.join("ipc.sock").as_os_str().len(), limit);
        assert!(root.join(ASSIST_SOCKET_NAME).as_os_str().len() > limit);
        root
    }

    #[tokio::test]
    async fn a_root_too_long_for_assist_sock_leaves_it_closed_and_ipc_sock_answers() {
        use chronicle_ipc::{IpcServer, Request, RequestHandler, Response};

        use crate::peer_auth::ContainerSecretAuthenticator;

        struct Echo;
        impl RequestHandler for Echo {
            fn handle(&self, _req: Request) -> Response {
                Response::Error {
                    ok: false,
                    code: chronicle_ipc::ErrorCode::InvalidRequest,
                    message: "answered".to_string(),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = root_too_long_only_for_assist_sock(dir.path());
        let storage = testing::open_storage(&root).await;
        testing::add(&storage, "Helper", NOON_MS, ALL).await;
        let registry = Registry::load(storage, Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();
        assert_eq!(registry.list_len(), 1, "an assistant would open the socket");
        let cancel = CancellationToken::new();

        let mut assist = assist_socket(&root, &registry, &cancel);
        assist
            .startup()
            .await
            .expect("a path too long only for assist.sock is no error");
        assist.sync().await.unwrap();
        assert!(
            !root.join(ASSIST_SOCKET_NAME).exists(),
            "assist.sock stays closed"
        );

        let ipc_path = root.join("ipc.sock");
        let secret_path = root.join("ipc.secret");
        let _app = IpcServer::start(
            &ipc_path,
            Echo,
            Arc::new(ContainerSecretAuthenticator::new(secret_path.clone())),
            cancel.clone(),
        )
        .await
        .expect("ipc.sock starts");
        let secret = std::fs::read_to_string(&secret_path).unwrap();
        let (mut app, ack) = first_line(
            &ipc_path,
            &format!("{{\"type\":\"hello\",\"secret\":\"{secret}\"}}"),
        )
        .await;
        assert!(ack.contains("\"ok\":true"), "{ack}");
        app.get_mut()
            .write_all(b"{\"type\":\"status\"}\n")
            .await
            .unwrap();
        let mut reply = String::new();
        app.read_line(&mut reply).await.unwrap();
        assert!(reply.contains("answered"), "ipc.sock answers: {reply}");
        cancel.cancel();
    }
}
