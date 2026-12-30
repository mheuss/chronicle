//! Opens and closes `assist.sock` with the assistant list.

use std::path::PathBuf;
use std::sync::Arc;

use chronicle_ipc::{CancellationToken, IpcServer, ServerError, ServerLimits};

use super::protocol::AssistProtocol;
use super::registry::Registry;

/// The assistants' socket, beside `ipc.sock` in the data root.
pub const ASSIST_SOCKET_NAME: &str = "assist.sock";

/// `assist.sock`, open while the list holds an assistant. The first add opens
/// it just before it saves the assistant.
pub struct AssistSocket {
    path: PathBuf,
    server: Option<IpcServer>,
    registry: Arc<Registry>,
    protocol: Arc<AssistProtocol>,
    cancel: CancellationToken,
    limits: ServerLimits,
}

/// The step that failed and its cause. A bind or permissions error names the
/// full path, so a log line takes these and not the error.
pub fn failed_step(e: &ServerError) -> (&'static str, &std::io::Error) {
    match e {
        ServerError::Bind { source, .. } => ("bind", source),
        ServerError::Permissions { source, .. } => ("permissions", source),
        ServerError::SecretInstall { source } => ("install", source),
    }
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
    #[expect(clippy::disallowed_macros, reason = "once per start")]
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
                Ok(()) => log::info!("removed a stale {ASSIST_SOCKET_NAME}"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => log::warn!("could not remove a stale {ASSIST_SOCKET_NAME}: {e}"),
            }
        }
        self.sync().await
    }

    /// Open or close the socket to match the list. A caller that changed the
    /// list holds the registry's write lock. A close returns once the socket
    /// file is gone. A path too long for a socket keeps it closed.
    pub async fn sync(&mut self) -> Result<(), ServerError> {
        if self.registry.list_len() > 0 && !too_long(&self.path) {
            self.open().await?;
        } else if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
        Ok(())
    }

    /// Open the socket if it isn't open, whatever the list holds. The first
    /// add calls it before it saves, under the registry's write lock. A path
    /// too long for a socket, or a cancelled daemon, leaves it closed.
    pub async fn open(&mut self) -> Result<(), ServerError> {
        if self.server.is_none() && !too_long(&self.path) && !self.cancel.is_cancelled() {
            let server = IpcServer::start_with(
                &self.path,
                self.limits,
                Arc::clone(&self.protocol),
                || Ok(()),
                self.cancel.clone(),
            )
            .await?;
            self.server = Some(server);
        }
        Ok(())
    }

    /// Close assistant `id`'s open connections. Call it after the removal is
    /// published.
    pub fn close_assistant(&self, id: i64) {
        self.protocol.close(id);
    }

    /// Whether the daemon's shutdown token is cancelled, so the socket stays closed.
    pub fn stopping(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn is_open(&self) -> bool {
        self.server.is_some()
    }

    /// Whether the path is too long for a socket, so the socket stays closed.
    pub fn path_too_long(&self) -> bool {
        too_long(&self.path)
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
    use crate::assist::layer::Layer;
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
        let layer = Arc::new(Layer::new(Arc::clone(registry), Arc::clone(&lock)));
        let protocol = Arc::new(AssistProtocol::new(Arc::clone(registry), lock, layer));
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

    /// The code of the error reply to a hello with `token`, after which the
    /// socket closes.
    async fn refusal_code(path: &Path, token: &str) -> String {
        let (mut stream, line) = hello(path, token).await;
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty(), "the socket closes after a refusal");
        let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
        reply["code"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn the_app_socket_answers_while_assist_sock_is_flooded() {
        use chronicle_ipc::{IpcServer, Request, RequestHandler, Response, StatusData};

        use crate::peer_auth::ContainerSecretAuthenticator;

        struct StatusOnly;
        impl RequestHandler for StatusOnly {
            fn handle(&self, _req: Request) -> Response {
                Response::Status {
                    ok: true,
                    data: StatusData {
                        uptime_secs: 1,
                        version: "test".to_string(),
                        capture: Default::default(),
                        ocr: Default::default(),
                        audio: Default::default(),
                        storage: Default::default(),
                        transcription: Default::default(),
                        permissions: Default::default(),
                        assistant_reading: None,
                        exclusion_hold: None,
                    },
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let (_, first) = testing::add(&storage, "First", NOON_MS, ALL).await;
        let (_, second) = testing::add(&storage, "Second", NOON_MS, ALL).await;
        let (_, third) = testing::add(&storage, "Third", NOON_MS, ALL).await;
        let registry = Registry::load(Arc::clone(&storage), Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let mut assist = assist_socket(dir.path(), &registry, &cancel);
        assist.startup().await.unwrap();
        let assist_path = dir.path().join(ASSIST_SOCKET_NAME);

        let ipc_path = dir.path().join("ipc.sock");
        let secret_path = dir.path().join("ipc.secret");
        let _app = IpcServer::start(
            &ipc_path,
            StatusOnly,
            Arc::new(ContainerSecretAuthenticator::new(secret_path.clone())),
            cancel.clone(),
        )
        .await
        .unwrap();

        let per_assistant = TEST_LIMITS.open_per_peer.unwrap();
        let mut open = Vec::new();
        for _ in 0..per_assistant {
            let (stream, ack) = hello(&assist_path, first.as_str()).await;
            assert!(ack.contains("\"ok\":true"), "{ack}");
            open.push(stream);
        }
        assert_eq!(
            refusal_code(&assist_path, first.as_str()).await,
            "too_many_connections",
            "the per-assistant cap is full"
        );
        for _ in 0..per_assistant {
            let (stream, ack) = hello(&assist_path, second.as_str()).await;
            assert!(ack.contains("\"ok\":true"), "{ack}");
            open.push(stream);
        }
        assert_eq!(open.len(), TEST_LIMITS.open_total.unwrap());
        assert_eq!(
            refusal_code(&assist_path, third.as_str()).await,
            "too_many_connections",
            "the total cap is full"
        );

        // Fill the pending-hello cap, plus one. The hello deadline is an hour
        // out, so only the cap can close a connection at once.
        let (closed_tx, mut closed_rx) = tokio::sync::mpsc::unbounded_channel();
        for _ in 0..=TEST_LIMITS.pending {
            let mut silent = UnixStream::connect(&assist_path).await.unwrap();
            let closed_tx = closed_tx.clone();
            tokio::spawn(async move {
                let mut rest = Vec::new();
                let _ = silent.read_to_end(&mut rest).await;
                let _ = closed_tx.send(());
            });
        }
        tokio::time::timeout(Duration::from_secs(30), closed_rx.recv())
            .await
            .expect("the pending cap closes the extra connection")
            .unwrap();

        let secret = std::fs::read_to_string(&secret_path).unwrap();
        let mut app = BufReader::new(UnixStream::connect(&ipc_path).await.unwrap());
        app.get_mut()
            .write_all(
                format!(
                    "{{\"type\":\"hello\",\"secret\":\"{secret}\"}}\n{{\"type\":\"status\"}}\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut ack = String::new();
        app.read_line(&mut ack).await.unwrap();
        assert!(ack.contains("\"ok\":true"), "{ack}");
        let mut status = String::new();
        app.read_line(&mut status).await.unwrap();
        assert!(status.contains("\"type\":\"status\""), "{status}");
        cancel.cancel();
    }

    #[tokio::test]
    async fn assist_sock_exists_exactly_while_the_list_holds_an_assistant() {
        use crate::assist::registry::Entry;
        use crate::assist::testing::MIDNIGHT_MS;

        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let registry = Registry::load(Arc::clone(&storage), Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let path = dir.path().join(ASSIST_SOCKET_NAME);
        let mut socket = assist_socket(dir.path(), &registry, &cancel);
        socket.startup().await.unwrap();
        assert!(!path.exists(), "no socket while the list is empty");

        let token = TestToken::generate();
        let guard = registry.write().await;
        let id = storage
            .insert_assistant("Helper", token.hash().0, NOON_MS, None, true, true, false)
            .await
            .unwrap();
        let row = storage
            .load_assistants()
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        registry.publish(&guard, |map| {
            map.insert(
                token.hash(),
                Entry {
                    row,
                    day_start_ms: MIDNIGHT_MS,
                    tokens_today: 0,
                },
            );
        });
        socket.sync().await.unwrap();
        drop(guard);
        assert!(path.exists(), "the first assistant opens the socket");
        let (_stream, ack) = hello(&path, token.as_str()).await;
        assert!(ack.contains("\"ok\":true"), "{ack}");

        let guard = registry.write().await;
        assert!(storage.remove_assistant(id, NOON_MS + 1).await.unwrap());
        registry.publish(&guard, |map| {
            if let Some(entry) = map.get_mut(&token.hash()) {
                entry.row.removed_at_ms = Some(NOON_MS + 1);
            }
        });
        socket.sync().await.unwrap();
        drop(guard);
        assert!(
            !path.exists(),
            "removing the last assistant closes the socket"
        );
    }

    /// Say hello with `token` until a slot is free, for up to five seconds.
    async fn hello_when_free(path: &Path, token: &str) -> BufReader<UnixStream> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            // A connection the pending cap closes at once may refuse the
            // write, so a failed write is one more try, not a panic.
            let mut stream = BufReader::new(UnixStream::connect(path).await.unwrap());
            let line = format!("{{\"type\":\"hello\",\"token\":\"{token}\"}}\n");
            let mut ack = String::new();
            if stream.get_mut().write_all(line.as_bytes()).await.is_ok()
                && stream.read_line(&mut ack).await.is_ok()
                && ack.contains("\"ok\":true")
            {
                return stream;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no slot came back within 5 s: {ack}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Whether the server closes `stream` within `wait`.
    async fn closed_within(stream: &mut UnixStream, wait: Duration) -> bool {
        let mut rest = Vec::new();
        tokio::time::timeout(wait, stream.read_to_end(&mut rest))
            .await
            .is_ok()
    }

    /// Clients that never read their replies, and clients that never say
    /// hello, hold their slots only until the send timeout or their own close.
    /// Every open and pending slot then comes back, and `ipc.sock` answers
    /// while the stuck clients wait.
    // Real time: a paused clock jumps ahead while real socket reads wait.
    #[tokio::test]
    async fn every_slot_comes_back_after_a_flood_of_silent_and_unread_clients() {
        use chronicle_ipc::{IpcServer, Request, RequestHandler, Response, StatusData};

        use crate::peer_auth::ContainerSecretAuthenticator;

        struct StatusOnly;
        impl RequestHandler for StatusOnly {
            fn handle(&self, _req: Request) -> Response {
                Response::Status {
                    ok: true,
                    data: StatusData {
                        uptime_secs: 1,
                        version: "test".to_string(),
                        capture: Default::default(),
                        ocr: Default::default(),
                        audio: Default::default(),
                        storage: Default::default(),
                        transcription: Default::default(),
                        permissions: Default::default(),
                        assistant_reading: None,
                        exclusion_hold: None,
                    },
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let (_, first) = testing::add(&storage, "First", NOON_MS, ALL).await;
        let (_, second) = testing::add(&storage, "Second", NOON_MS, ALL).await;
        let (_, third) = testing::add(&storage, "Third", NOON_MS, ALL).await;
        let registry = Registry::load(Arc::clone(&storage), Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let limits = ServerLimits {
            send_timeout: Some(Duration::from_secs(1)),
            ..TEST_LIMITS
        };
        let mut assist = assist_socket(dir.path(), &registry, &cancel).with_limits(limits);
        assist.startup().await.unwrap();
        let assist_path = dir.path().join(ASSIST_SOCKET_NAME);
        let ipc_path = dir.path().join("ipc.sock");
        let secret_path = dir.path().join("ipc.secret");
        let _app = IpcServer::start(
            &ipc_path,
            StatusOnly,
            Arc::new(ContainerSecretAuthenticator::new(secret_path.clone())),
            cancel.clone(),
        )
        .await
        .unwrap();

        // Check both caps before any client is stuck, since a send timeout could
        // free a slot. Only its own cap can refuse `first`: the total has room.
        let per_assistant = limits.open_per_peer.unwrap();
        let mut accepted = Vec::new();
        for (token, refused, cap) in [
            (&first, &first, "per-assistant cap"),
            (&second, &third, "total cap"),
        ] {
            for _ in 0..per_assistant {
                let (stream, ack) = hello(&assist_path, token.as_str()).await;
                assert!(ack.contains("\"ok\":true"), "{ack}");
                accepted.push(stream);
            }
            let code = tokio::time::timeout(
                Duration::from_secs(10),
                refusal_code(&assist_path, refused.as_str()),
            )
            .await
            .unwrap_or_else(|_| panic!("the {cap} gave no refusal and close within 10 s"));
            assert_eq!(code, "too_many_connections", "{cap}");
        }

        // Each client now sends requests and never reads a reply. Its replies
        // back up until its send times out. The task hands back its stream, so
        // only the server can free the slot.
        let writers: Vec<_> = accepted
            .into_iter()
            .map(|stream| {
                let mut stream = stream.into_inner();
                tokio::spawn(async move {
                    let requests = b"{\"type\":\"whoami\"}\n".repeat(4_000);
                    let _ = stream.write_all(&requests).await;
                    stream
                })
            })
            .collect();

        // Fill the pending cap with clients that never say hello. One more is
        // closed at once.
        let mut silent = Vec::new();
        for _ in 0..limits.pending {
            silent.push(UnixStream::connect(&assist_path).await.unwrap());
        }
        let mut over = UnixStream::connect(&assist_path).await.unwrap();
        assert!(
            closed_within(&mut over, Duration::from_secs(5)).await,
            "the silent clients hold every pending slot"
        );

        let secret = std::fs::read_to_string(&secret_path).unwrap();
        let mut app = BufReader::new(UnixStream::connect(&ipc_path).await.unwrap());
        app.get_mut()
            .write_all(
                format!(
                    "{{\"type\":\"hello\",\"secret\":\"{secret}\"}}\n{{\"type\":\"status\"}}\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut ack = String::new();
        app.read_line(&mut ack).await.unwrap();
        assert!(ack.contains("\"ok\":true"), "{ack}");
        let mut status = String::new();
        app.read_line(&mut status).await.unwrap();
        assert!(status.contains("\"type\":\"status\""), "{status}");

        // The silent clients leave, which frees the pending slots a new hello
        // needs. The send timeout closes the stuck clients, and every open
        // slot comes back.
        drop(silent);
        let mut held = Vec::new();
        for token in [&first, &second] {
            for _ in 0..per_assistant {
                held.push(hello_when_free(&assist_path, token.as_str()).await);
            }
        }
        drop(held);
        drop(writers);

        // Every pending slot comes back: a full set of new silent clients is
        // held open, and one more is closed at once.
        let mut again = Vec::new();
        for _ in 0..limits.pending {
            again.push(UnixStream::connect(&assist_path).await.unwrap());
        }
        for stream in &mut again {
            assert!(
                !closed_within(stream, Duration::from_millis(200)).await,
                "a pending slot was not given back"
            );
        }
        let mut extra = UnixStream::connect(&assist_path).await.unwrap();
        assert!(
            closed_within(&mut extra, Duration::from_secs(5)).await,
            "the pending cap closes one more"
        );
        cancel.cancel();
    }

    /// Another assistant's connections stay open.
    // Real time: the connections are real sockets.
    #[tokio::test]
    async fn removing_an_assistant_closes_its_connections_and_frees_their_slots() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let (a, a_token) = testing::add(&storage, "A", NOON_MS, ALL).await;
        let (_b, b_token) = testing::add(&storage, "B", NOON_MS, ALL).await;
        let (_c, c_token) = testing::add(&storage, "C", NOON_MS, ALL).await;
        let registry = Registry::load(Arc::clone(&storage), Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let path = dir.path().join(ASSIST_SOCKET_NAME);
        let mut socket = assist_socket(dir.path(), &registry, &cancel);
        socket.startup().await.unwrap();

        let mut a_conns = Vec::new();
        let mut b_conns = Vec::new();
        for _ in 0..4 {
            a_conns.push(hello_when_free(&path, a_token.as_str()).await);
            b_conns.push(hello_when_free(&path, b_token.as_str()).await);
        }
        let (_full, refused) = hello(&path, c_token.as_str()).await;
        assert!(
            refused.contains("\"ok\":false"),
            "the total cap is full: {refused}"
        );

        let guard = registry.write().await;
        assert!(storage.remove_assistant(a, NOON_MS + 1).await.unwrap());
        registry.publish(&guard, |map| {
            if let Some(entry) = map.get_mut(&a_token.hash()) {
                entry.row.removed_at_ms = Some(NOON_MS + 1);
            }
        });
        socket.close_assistant(a);
        socket.sync().await.unwrap();
        drop(guard);

        for conn in &mut a_conns {
            assert!(
                closed_within(conn.get_mut(), Duration::from_secs(5)).await,
                "the removed assistant's connection closes"
            );
        }
        let mut c_conn = hello_when_free(&path, c_token.as_str()).await;
        for conn in b_conns.iter_mut().chain(std::iter::once(&mut c_conn)) {
            conn.get_mut()
                .write_all(b"{\"type\":\"whoami\"}\n")
                .await
                .unwrap();
            let mut line = String::new();
            conn.read_line(&mut line).await.unwrap();
            assert!(line.contains("\"type\":\"whoami\""), "still served: {line}");
        }
        let (_gone, removed) = hello(&path, a_token.as_str()).await;
        assert!(
            removed.contains("removed"),
            "a new hello is refused: {removed}"
        );
        socket.shutdown().await;
    }

    /// A request still running after shutdown must not bind the socket again.
    #[tokio::test]
    async fn an_open_after_shutdown_leaves_the_socket_closed() {
        let dir = tempfile::tempdir().unwrap();
        let (_registry, mut socket, cancel, _id, _token) = open_with_one(dir.path()).await;
        let path = dir.path().join(ASSIST_SOCKET_NAME);
        assert!(path.exists(), "open while the list holds an assistant");

        cancel.cancel();
        socket.shutdown().await;
        assert!(!path.exists());
        socket.open().await.unwrap();
        socket.sync().await.unwrap();
        assert!(!socket.is_open(), "nothing opens once the daemon stops");
        assert!(!path.exists(), "no socket file comes back");
    }
}
