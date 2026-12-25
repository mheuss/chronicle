use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::{ErrorCode, Hello, HelloAck, HelloTag, Request, RequestHandler, Response};

/// Maximum line length for incoming requests (64 KB).
const MAX_REQUEST_LINE: u64 = 64 * 1024;

/// A connection has this long to present its hello (design §3).
const HELLO_DEADLINE: Duration = Duration::from_secs(5);
/// The hello line may be at most this many bytes.
const MAX_HELLO_LINE: u64 = 256;
/// At most this many connections may be awaiting a hello at once.
const MAX_PENDING_HELLO: usize = 8;

/// Logs a rejected connection at most once per second (NFR-4, design §3).
/// The clock is a monotonic `Instant`, so a wall-clock change cannot silence it.
struct RejectLog {
    start: std::time::Instant,
    /// `u64::MAX` until the first line is logged.
    last_ms: std::sync::atomic::AtomicU64,
}

impl RejectLog {
    fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
            last_ms: std::sync::atomic::AtomicU64::new(u64::MAX),
        }
    }

    /// The rate-limit decision, with elapsed time passed in so a test drives it.
    fn allow(&self, elapsed: Duration) -> bool {
        use std::sync::atomic::Ordering;
        let now = elapsed.as_millis() as u64;
        let last = self.last_ms.load(Ordering::Relaxed);
        (last == u64::MAX || now.saturating_sub(last) >= 1000)
            && self
                .last_ms
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
    }

    fn maybe_log(&self, reason: &str) {
        if self.allow(self.start.elapsed()) {
            log::warn!("IPC connection rejected: {reason}");
        }
    }
}

/// The outcome of a hello handshake.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HandshakeOutcome {
    Authenticated,
    Rejected,
    TimedOut,
}

/// Read the first line as a `Hello`, verify its secret, and acknowledge.
/// It reads from the same buffered reader the request loop reuses.
/// It resets the `Take` limit before returning, so a byte after the hello is not lost.
pub(crate) async fn perform_handshake<R, W>(
    reader: &mut BufReader<tokio::io::Take<R>>,
    writer: &mut W,
    authenticator: &dyn PeerAuthenticator,
    deadline: Duration,
    max_hello_len: u64,
) -> HandshakeOutcome
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    reader.get_mut().set_limit(max_hello_len);
    let mut buf = Vec::new();
    let read = tokio::time::timeout(deadline, reader.read_until(b'\n', &mut buf)).await;
    reader.get_mut().set_limit(MAX_REQUEST_LINE);

    match read {
        Err(_) => return HandshakeOutcome::TimedOut,
        Ok(Err(_)) | Ok(Ok(0)) => return HandshakeOutcome::Rejected,
        Ok(Ok(_)) => {}
    }
    if buf.len() as u64 == max_hello_len && !buf.ends_with(b"\n") {
        return HandshakeOutcome::Rejected;
    }
    let hello: Hello = match std::str::from_utf8(&buf)
        .ok()
        .and_then(|s| serde_json::from_str(s.trim()).ok())
    {
        Some(h) => h,
        None => return HandshakeOutcome::Rejected,
    };
    if !authenticator.verify(hello.secret.as_bytes()) {
        return HandshakeOutcome::Rejected;
    }
    let ack = HelloAck {
        kind: HelloTag::Hello,
        ok: true,
    };
    let Ok(mut json) = serde_json::to_string(&ack) else {
        return HandshakeOutcome::Rejected;
    };
    json.push('\n');
    if writer.write_all(json.as_bytes()).await.is_err() {
        return HandshakeOutcome::Rejected;
    }
    HandshakeOutcome::Authenticated
}

/// Errors from the IPC server.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("failed to bind socket at {path}: {source}")]
    Bind {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to set permissions on socket at {path}: {source}")]
    Permissions {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to write the secret file: {source}")]
    SecretInstall { source: std::io::Error },
}

/// Decides whether a connecting peer may be served. The daemon supplies the
/// real one; the crate's tests supply a double (design §1).
pub trait PeerAuthenticator: Send + Sync + 'static {
    /// Write the secret file. Called once, after bind and before the first
    /// accept. An error fails the server start (design §2).
    fn install(&self) -> std::io::Result<()>;

    /// Constant-time compare of the presented secret against the expected one.
    fn verify(&self, presented: &[u8]) -> bool;
}

/// Remove the socket file, logging any failure other than "not found".
fn remove_socket_file(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("failed to remove socket file {}: {e}", path.display());
    }
}

/// Set the socket file to owner-only (`0600`). On failure, remove the
/// just-created socket file so a failed start leaves no under-permissioned
/// socket on disk, then surface the error.
fn harden_socket_permissions(path: &Path) -> Result<(), ServerError> {
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        remove_socket_file(path);
        return Err(ServerError::Permissions {
            path: path.to_path_buf(),
            source: e,
        });
    }
    Ok(())
}

/// Unix domain socket server for IPC with the Chronicle UI.
///
/// Accepts connections on a Unix socket, reads newline-delimited JSON
/// requests, dispatches to a [`RequestHandler`], and writes JSON responses.
pub struct IpcServer {
    /// Child of the caller's token; cancelling it stops only this server.
    server_token: CancellationToken,
    /// Accept-loop task handle. `shutdown()` takes it, so a later `Drop`
    /// finds `None` and skips its cancellation.
    accept_handle: Option<JoinHandle<()>>,
}

impl IpcServer {
    /// Start the IPC server.
    ///
    /// Binds to `socket_path`, spawns an accept loop as a tokio task.
    /// If a stale socket file exists, it is removed before binding.
    /// The server stops when `cancel` is triggered, and the socket file
    /// is cleaned up.
    pub async fn start(
        socket_path: &Path,
        handler: impl RequestHandler,
        authenticator: Arc<dyn PeerAuthenticator>,
        cancel: CancellationToken,
    ) -> Result<Self, ServerError> {
        // Clean up stale socket file if present
        if socket_path.exists() {
            // Try connecting to see if a daemon is already running
            match tokio::net::UnixStream::connect(socket_path).await {
                Ok(_) => {
                    // Another daemon is listening — don't clobber it
                    return Err(ServerError::Bind {
                        path: socket_path.to_path_buf(),
                        source: std::io::Error::new(
                            std::io::ErrorKind::AddrInUse,
                            "another daemon is already listening on this socket",
                        ),
                    });
                }
                Err(_) => {
                    // Nobody home — remove the stale file
                    log::info!("Removing stale socket file: {}", socket_path.display());
                    remove_socket_file(socket_path);
                }
            }
        }

        let listener = UnixListener::bind(socket_path).map_err(|e| ServerError::Bind {
            path: socket_path.to_path_buf(),
            source: e,
        })?;

        harden_socket_permissions(socket_path)?;

        if let Err(source) = authenticator.install() {
            remove_socket_file(socket_path);
            return Err(ServerError::SecretInstall { source });
        }

        log::info!("IPC server listening on {}", socket_path.display());

        let handler = Arc::new(handler);
        let path = socket_path.to_path_buf();
        let server_token = cancel.child_token();
        let task_cancel = server_token.clone();
        let pending = Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_HELLO));
        let reject_log = Arc::new(RejectLog::new());

        let accept_handle = tokio::spawn(async move {
            Self::accept_loop(
                listener,
                handler,
                authenticator,
                pending,
                reject_log,
                task_cancel,
            )
            .await;
            // Clean up socket file on shutdown
            remove_socket_file(&path);
            log::info!("IPC server stopped");
        });

        Ok(Self {
            server_token,
            accept_handle: Some(accept_handle),
        })
    }

    /// Stop the server: cancel the accept loop and await its exit, which
    /// guarantees the socket file has been removed before this returns.
    ///
    /// In-flight connection tasks are signalled to stop via the shared
    /// cancellation token but are not awaited — `shutdown()` may return
    /// while a connection handler is still finishing.
    pub async fn shutdown(mut self) {
        self.server_token.cancel();
        if let Some(handle) = self.accept_handle.take()
            && let Err(e) = handle.await
        {
            log::warn!("IPC accept-loop task did not exit cleanly: {e}");
        }
    }

    async fn accept_loop(
        listener: UnixListener,
        handler: Arc<dyn RequestHandler>,
        authenticator: Arc<dyn PeerAuthenticator>,
        pending: Arc<tokio::sync::Semaphore>,
        reject_log: Arc<RejectLog>,
        cancel: CancellationToken,
    ) {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                result = listener.accept() => {
                    match result {
                        Ok((stream, _addr)) => {
                            let conn_handler = Arc::clone(&handler);
                            let conn_auth = Arc::clone(&authenticator);
                            let conn_pending = Arc::clone(&pending);
                            let conn_reject = Arc::clone(&reject_log);
                            let conn_cancel = cancel.clone();
                            tokio::spawn(async move {
                                Self::handle_connection(
                                    stream,
                                    conn_handler,
                                    conn_auth,
                                    conn_pending,
                                    conn_reject,
                                    conn_cancel,
                                )
                                .await;
                            });
                        }
                        Err(e) => {
                            log::error!("IPC accept error: {e}");
                        }
                    }
                }
            }
        }
    }

    async fn handle_connection(
        stream: tokio::net::UnixStream,
        handler: Arc<dyn RequestHandler>,
        authenticator: Arc<dyn PeerAuthenticator>,
        pending: Arc<tokio::sync::Semaphore>,
        reject_log: Arc<RejectLog>,
        cancel: CancellationToken,
    ) {
        // Hold a pre-hello slot; over the cap, close at once (design §3).
        let permit = match pending.try_acquire() {
            Ok(p) => p,
            Err(_) => {
                reject_log.maybe_log("too many connections awaiting a hello");
                return;
            }
        };

        let (reader, mut writer) = tokio::io::split(stream);
        // Limit reader to MAX_REQUEST_LINE to prevent unbounded allocation
        let mut buf_reader = BufReader::new(reader.take(MAX_REQUEST_LINE));

        // Require a valid hello before anything else (design §3). Watch the
        // cancel token so a shutdown mid-hello returns at once.
        let outcome = tokio::select! {
            _ = cancel.cancelled() => return,
            outcome = perform_handshake(
                &mut buf_reader,
                &mut writer,
                authenticator.as_ref(),
                HELLO_DEADLINE,
                MAX_HELLO_LINE,
            ) => outcome,
        };
        match outcome {
            HandshakeOutcome::Authenticated => {}
            HandshakeOutcome::Rejected | HandshakeOutcome::TimedOut => {
                reject_log.maybe_log("handshake failed");
                return;
            }
        }
        drop(permit);
        handler.on_connect();

        let mut buf = Vec::new();

        loop {
            buf.clear();
            // read_until is cancellation-safe (unlike read_line): partial
            // reads are appended to `buf` and resumed correctly.
            tokio::select! {
                _ = cancel.cancelled() => break,
                result = buf_reader.read_until(b'\n', &mut buf) => {
                    match result {
                        Ok(0) => break, // EOF — client disconnected
                        Ok(_) => {
                            // Detect oversized request (hit the Take limit
                            // without finding a newline delimiter)
                            // Count retained bytes too: the hello read can
                            // leave buffered request bytes that the Take limit
                            // never counted, so a pipelined line can land over
                            // MAX_REQUEST_LINE. Reject at or over the limit.
                            let len = buf.len() as u64;
                            let hit_limit = len > MAX_REQUEST_LINE
                                || (len == MAX_REQUEST_LINE && !buf.ends_with(b"\n"));
                            if hit_limit {
                                log::warn!("IPC request exceeded max line length");
                                let resp = Response::Error {
                                    ok: false,
                                    code: ErrorCode::RequestTooLarge,
                                    message: "request too large".to_string(),
                                };
                                if let Ok(mut json) = serde_json::to_string(&resp) {
                                    json.push('\n');
                                    let _ = writer.write_all(json.as_bytes()).await;
                                }
                                break; // close connection — framing is desynced
                            }

                            let line = match std::str::from_utf8(&buf) {
                                Ok(s) => s.trim(),
                                Err(_) => {
                                    let resp = Response::Error {
                                        ok: false,
                                        code: ErrorCode::InvalidUtf8,
                                        message: "invalid UTF-8".to_string(),
                                    };
                                    let mut json = serde_json::to_string(&resp).unwrap();
                                    json.push('\n');
                                    let _ = writer.write_all(json.as_bytes()).await;
                                    // Reset the take limit before continuing
                                    buf_reader.get_mut().set_limit(MAX_REQUEST_LINE);
                                    continue;
                                }
                            };

                            let response = match serde_json::from_str::<Request>(line) {
                                Ok(req) => handler.handle(req),
                                Err(e) => {
                                    log::warn!("Invalid IPC request: {e}");
                                    Response::Error {
                                        ok: false,
                                        code: ErrorCode::InvalidRequest,
                                        message: "invalid request".to_string(),
                                    }
                                }
                            };

                            let mut resp_json = match serde_json::to_string(&response) {
                                Ok(json) => json,
                                Err(e) => {
                                    log::error!("Failed to serialize response: {e}");
                                    break;
                                }
                            };
                            resp_json.push('\n');

                            if writer.write_all(resp_json.as_bytes()).await.is_err() {
                                break; // Write failed — client disconnected
                            }

                            // Reset the take limit for the next request
                            buf_reader.get_mut().set_limit(MAX_REQUEST_LINE);
                        }
                        Err(e) => {
                            log::error!("IPC read error: {e}");
                            break;
                        }
                    }
                }
            }
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        // Best-effort: cancel the accept loop. Cannot await here, so socket
        // cleanup happens asynchronously; shutdown() is the deterministic path.
        if self.accept_handle.is_some() {
            self.server_token.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AudioStats, CaptureStats, MicState, OcrStats, Request, RequestHandler, Response,
        StatusData, StorageStats, TranscriptionStats,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    /// A fixed-secret authenticator: install succeeds, verify matches one secret.
    struct FixedSecret(String);
    impl PeerAuthenticator for FixedSecret {
        fn install(&self) -> std::io::Result<()> {
            Ok(())
        }
        fn verify(&self, presented: &[u8]) -> bool {
            presented == self.0.as_bytes()
        }
    }

    /// Connect helper: send a hello and return the ack line.
    async fn hello(stream: &mut UnixStream, secret: &str) -> String {
        let line = format!("{{\"type\":\"hello\",\"secret\":\"{secret}\"}}\n");
        stream.write_all(line.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut ack = String::new();
        reader.read_line(&mut ack).await.unwrap();
        ack
    }

    /// An authenticator whose install always errors.
    struct FailingInstall;
    impl PeerAuthenticator for FailingInstall {
        fn install(&self) -> std::io::Result<()> {
            Err(std::io::Error::other("install failed"))
        }
        fn verify(&self, _presented: &[u8]) -> bool {
            false
        }
    }

    /// Mock handler that always returns a fixed status response.
    struct MockHandler;

    impl RequestHandler for MockHandler {
        fn handle(&self, req: Request) -> Response {
            match req {
                Request::Status => Response::Status {
                    ok: true,
                    data: StatusData {
                        uptime_secs: 42,
                        version: "0.1.0-test".to_string(),
                        capture: CaptureStats::default(),
                        ocr: OcrStats::default(),
                        audio: AudioStats::default(),
                        storage: StorageStats::default(),
                        transcription: TranscriptionStats::default(),
                        permissions: crate::PermissionsStats::default(),
                    },
                },
                Request::SetMicEnabled { .. } => Response::SetMicEnabled {
                    ok: true,
                    state: MicState::On,
                    pending: false,
                },
                Request::Search { .. } => Response::Search {
                    ok: true,
                    hits: vec![],
                },
                Request::GetScreenshot { .. } => Response::GetScreenshot {
                    ok: true,
                    hit: None,
                },
                Request::GetAudioSegment { .. } => Response::GetAudioSegment {
                    ok: true,
                    segment: None,
                },
                Request::PreparePlayback { .. } => Response::PreparePlayback {
                    ok: true,
                    playback: None,
                },
                Request::PreparePlaybackRange { .. } => Response::PreparePlaybackRange {
                    ok: true,
                    range: None,
                    run: None,
                    stop: None,
                },
                Request::GetScreenTimeline { to_ms, .. } => Response::GetScreenTimeline {
                    ok: true,
                    timeline: crate::ScreenTimeline {
                        complete_to_ms: to_ms,
                        more: false,
                        displays: vec![],
                        runs: vec![],
                        previous_run_end_ms: None,
                        next_run_start_ms: None,
                        oldest_ms: None,
                        newest_ms: None,
                    },
                },
                Request::GetFrames { to_ms, .. } => Response::GetFrames {
                    ok: true,
                    frames: vec![],
                    complete_to_ms: to_ms,
                    more: false,
                },
                Request::PauseCapture => Response::PauseCapture {
                    ok: true,
                    paused: false,
                    pending: false,
                },
                Request::ResumeCapture => Response::ResumeCapture {
                    ok: true,
                    paused: false,
                    pending: false,
                },
                Request::SetWhisperModel { .. } => Response::SetWhisperModel {
                    ok: true,
                    status: TranscriptionStats::default(),
                },
                Request::SetRetention { .. } => Response::SetRetention {
                    ok: true,
                    retention: Some(crate::Retention::Days { value: 90 }),
                    needs_confirmation: None,
                },
            }
        }
    }

    /// Counts `on_connect` calls and answers every request like `MockHandler`.
    struct CountingHandler(Arc<std::sync::atomic::AtomicUsize>);

    impl RequestHandler for CountingHandler {
        fn handle(&self, req: Request) -> Response {
            MockHandler.handle(req)
        }

        fn on_connect(&self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn on_connect_runs_once_per_accepted_connection() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _server = IpcServer::start(
            &sock,
            CountingHandler(Arc::clone(&count)),
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();

        for _ in 0..2 {
            let mut stream = UnixStream::connect(&sock).await.unwrap();
            assert!(hello(&mut stream, "s").await.contains("\"ok\":true"));
            let (reader, mut writer) = tokio::io::split(stream);
            let mut buf_reader = BufReader::new(reader);
            writer.write_all(b"{\"type\":\"status\"}\n").await.unwrap();
            let mut line = String::new();
            buf_reader.read_line(&mut line).await.unwrap();
            assert!(line.contains("\"status\""));
        }
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
        cancel.cancel();
    }

    #[tokio::test]
    async fn server_responds_to_status_request() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();

        let _server = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();

        let mut stream = UnixStream::connect(&sock).await.unwrap();
        assert!(hello(&mut stream, "s").await.contains("\"ok\":true"));
        let (reader, mut writer) = tokio::io::split(stream);
        let mut buf_reader = BufReader::new(reader);

        writer.write_all(b"{\"type\":\"status\"}\n").await.unwrap();

        let mut line = String::new();
        buf_reader.read_line(&mut line).await.unwrap();

        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["type"], "status");
        assert_eq!(value["ok"], true);
        assert_eq!(value["data"]["uptime_secs"], 42);

        cancel.cancel();
    }

    #[tokio::test]
    async fn server_responds_to_set_mic_enabled_request() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();

        let _server = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();

        let mut stream = UnixStream::connect(&sock).await.unwrap();
        assert!(hello(&mut stream, "s").await.contains("\"ok\":true"));
        let (reader, mut writer) = tokio::io::split(stream);
        let mut buf_reader = BufReader::new(reader);

        writer
            .write_all(b"{\"type\":\"set_mic_enabled\",\"enabled\":true}\n")
            .await
            .unwrap();

        let mut line = String::new();
        buf_reader.read_line(&mut line).await.unwrap();

        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["type"], "set_mic_enabled");
        assert_eq!(value["ok"], true);
        assert!(value["state"].is_string(), "state should be present");

        cancel.cancel();
    }

    #[tokio::test]
    async fn server_responds_to_set_whisper_model_request() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();

        let _server = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();

        let mut stream = UnixStream::connect(&sock).await.unwrap();
        assert!(hello(&mut stream, "s").await.contains("\"ok\":true"));
        let (reader, mut writer) = tokio::io::split(stream);
        let mut buf_reader = BufReader::new(reader);

        writer
            .write_all(b"{\"type\":\"set_whisper_model\",\"variant\":\"small\"}\n")
            .await
            .unwrap();

        let mut line = String::new();
        buf_reader.read_line(&mut line).await.unwrap();

        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["type"], "set_whisper_model");
        assert_eq!(value["ok"], true);
        assert!(
            value["status"].is_object(),
            "the reply carries the transcription block, not just a flag"
        );

        cancel.cancel();
    }

    #[tokio::test]
    async fn server_responds_to_set_retention_request() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();

        let _server = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();

        let mut stream = UnixStream::connect(&sock).await.unwrap();
        assert!(hello(&mut stream, "s").await.contains("\"ok\":true"));
        let (reader, mut writer) = tokio::io::split(stream);
        let mut buf_reader = BufReader::new(reader);

        writer
            .write_all(b"{\"type\":\"set_retention\",\"days\":90,\"confirmed\":false}\n")
            .await
            .unwrap();

        let mut line = String::new();
        buf_reader.read_line(&mut line).await.unwrap();

        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["type"], "set_retention");
        assert_eq!(value["ok"], true);
        assert_eq!(value["retention"]["value"], 90);

        cancel.cancel();
    }

    /// What a daemon does with a request it has never heard of. This is how a
    /// client can tell that the daemon is too old for a request.
    #[tokio::test]
    async fn server_answers_an_unknown_request_and_keeps_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();

        let _server = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();

        let mut stream = UnixStream::connect(&sock).await.unwrap();
        assert!(hello(&mut stream, "s").await.contains("\"ok\":true"));
        let (reader, mut writer) = tokio::io::split(stream);
        let mut buf_reader = BufReader::new(reader);

        for (request, reply) in [
            ("{\"type\":\"from_the_future\",\"days\":7}\n", "error"),
            ("{\"type\":\"status\"}\n", "status"),
        ] {
            writer.write_all(request.as_bytes()).await.unwrap();
            let mut line = String::new();
            buf_reader.read_line(&mut line).await.unwrap();
            let value: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(value["type"], reply);
            if reply == "error" {
                assert_eq!(value["code"], "invalid_request");
            }
        }

        cancel.cancel();
    }

    #[tokio::test]
    async fn server_returns_error_for_invalid_json() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();

        let _server = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();

        let mut stream = UnixStream::connect(&sock).await.unwrap();
        assert!(hello(&mut stream, "s").await.contains("\"ok\":true"));
        let (reader, mut writer) = tokio::io::split(stream);
        let mut buf_reader = BufReader::new(reader);

        writer.write_all(b"not json\n").await.unwrap();

        let mut line = String::new();
        buf_reader.read_line(&mut line).await.unwrap();

        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["type"], "error");
        assert_eq!(value["ok"], false);
        assert_eq!(value["code"], "invalid_request");

        cancel.cancel();
    }

    #[tokio::test]
    async fn server_error_for_oversized_request_has_code() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();
        let _server = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();

        let mut stream = UnixStream::connect(&sock).await.unwrap();
        assert!(hello(&mut stream, "s").await.contains("\"ok\":true"));
        let (reader, mut writer) = tokio::io::split(stream);
        let mut buf_reader = BufReader::new(reader);

        // More than MAX_REQUEST_LINE (64 KiB), with no newline delimiter.
        // The write may fail with BrokenPipe because the server closes the
        // connection after reading exactly 64 KiB and sending the error.
        let big = vec![b'x'; 64 * 1024 + 1];
        let _ = writer.write_all(&big).await;

        let mut line = String::new();
        buf_reader.read_line(&mut line).await.unwrap();
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["type"], "error");
        assert_eq!(value["code"], "request_too_large");

        cancel.cancel();
    }

    #[tokio::test]
    async fn server_error_for_invalid_utf8_has_code() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();
        let _server = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();

        let mut stream = UnixStream::connect(&sock).await.unwrap();
        assert!(hello(&mut stream, "s").await.contains("\"ok\":true"));
        let (reader, mut writer) = tokio::io::split(stream);
        let mut buf_reader = BufReader::new(reader);

        // Invalid UTF-8 byte, then a newline delimiter.
        writer.write_all(&[0xff, b'\n']).await.unwrap();

        let mut line = String::new();
        buf_reader.read_line(&mut line).await.unwrap();
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["type"], "error");
        assert_eq!(value["code"], "invalid_utf8");

        cancel.cancel();
    }

    #[tokio::test]
    async fn server_removes_stale_socket_on_start() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");

        // Create a stale socket file (just a regular file, not a real socket)
        std::fs::write(&sock, b"stale").unwrap();
        assert!(sock.exists());

        let cancel = CancellationToken::new();
        let _server = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();

        // Should be able to connect — stale file was replaced
        let _stream = UnixStream::connect(&sock).await.unwrap();

        cancel.cancel();
    }

    #[tokio::test]
    async fn server_socket_has_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();

        let _server = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();

        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "socket should be owner-only, got {:#o}", mode);

        cancel.cancel();
    }

    #[test]
    fn harden_socket_permissions_errors_on_missing_path() {
        // Covers the error-return path: set_permissions fails (ENOENT) and the
        // helper returns ServerError::Permissions. The unlink-on-failure branch
        // is not directly observable here — a missing path has no file to
        // unlink; remove_socket_file's removal is covered separately by
        // remove_socket_file_deletes_existing_and_ignores_missing.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.sock");

        let result = harden_socket_permissions(&missing);

        assert!(
            matches!(result, Err(ServerError::Permissions { .. })),
            "expected ServerError::Permissions, got {result:?}"
        );
    }

    #[tokio::test]
    async fn start_fails_and_removes_the_socket_when_install_fails() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();
        let result = IpcServer::start(&sock, MockHandler, Arc::new(FailingInstall), cancel).await;
        assert!(matches!(result, Err(ServerError::SecretInstall { .. })));
        assert!(
            !sock.exists(),
            "a failed install must remove the socket file"
        );
    }

    #[tokio::test]
    async fn perform_handshake_accepts_a_matching_secret() {
        let (client, server) = tokio::io::duplex(1024);
        let auth = FixedSecret("sekret".into());
        let task = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(server);
            let mut br = BufReader::new(r.take(MAX_REQUEST_LINE));
            perform_handshake(&mut br, &mut w, &auth, Duration::from_secs(5), 256).await
        });
        let (r, mut w) = tokio::io::split(client);
        w.write_all(b"{\"type\":\"hello\",\"secret\":\"sekret\"}\n")
            .await
            .unwrap();
        let mut br = BufReader::new(r);
        let mut ack = String::new();
        br.read_line(&mut ack).await.unwrap();
        assert!(ack.contains("\"type\":\"hello\"") && ack.contains("\"ok\":true"));
        assert_eq!(task.await.unwrap(), HandshakeOutcome::Authenticated);
    }

    #[tokio::test]
    async fn perform_handshake_rejects_a_wrong_secret() {
        let (client, server) = tokio::io::duplex(1024);
        let auth = FixedSecret("right".into());
        let task = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(server);
            let mut br = BufReader::new(r.take(MAX_REQUEST_LINE));
            perform_handshake(&mut br, &mut w, &auth, Duration::from_secs(5), 256).await
        });
        let (_r, mut w) = tokio::io::split(client);
        w.write_all(b"{\"type\":\"hello\",\"secret\":\"wrong\"}\n")
            .await
            .unwrap();
        assert_eq!(task.await.unwrap(), HandshakeOutcome::Rejected);
    }

    #[tokio::test]
    async fn perform_handshake_rejects_a_non_hello_first_line() {
        let (client, server) = tokio::io::duplex(1024);
        let auth = FixedSecret("s".into());
        let task = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(server);
            let mut br = BufReader::new(r.take(MAX_REQUEST_LINE));
            perform_handshake(&mut br, &mut w, &auth, Duration::from_secs(5), 256).await
        });
        let (_r, mut w) = tokio::io::split(client);
        w.write_all(b"{\"type\":\"status\"}\n").await.unwrap();
        assert_eq!(task.await.unwrap(), HandshakeOutcome::Rejected);
    }

    #[tokio::test]
    async fn perform_handshake_rejects_an_oversize_hello() {
        let (client, server) = tokio::io::duplex(8192);
        let auth = FixedSecret("s".into());
        let task = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(server);
            let mut br = BufReader::new(r.take(MAX_REQUEST_LINE));
            perform_handshake(&mut br, &mut w, &auth, Duration::from_secs(5), 256).await
        });
        let (_r, mut w) = tokio::io::split(client);
        w.write_all(&vec![b'x'; 300]).await.unwrap();
        assert_eq!(task.await.unwrap(), HandshakeOutcome::Rejected);
    }

    #[tokio::test]
    async fn perform_handshake_times_out_with_no_hello() {
        let (_client, server) = tokio::io::duplex(1024);
        let auth = FixedSecret("s".into());
        let (r, mut w) = tokio::io::split(server);
        let mut br = BufReader::new(r.take(MAX_REQUEST_LINE));
        let outcome =
            perform_handshake(&mut br, &mut w, &auth, Duration::from_millis(100), 256).await;
        assert_eq!(outcome, HandshakeOutcome::TimedOut);
    }

    #[tokio::test]
    async fn server_serves_status_after_a_valid_hello() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();
        let _s = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();
        let mut stream = UnixStream::connect(&sock).await.unwrap();
        let ack = hello(&mut stream, "s").await;
        assert!(ack.contains("\"ok\":true"));
        stream.write_all(b"{\"type\":\"status\"}\n").await.unwrap();
        let mut br = BufReader::new(&mut stream);
        let mut line = String::new();
        br.read_line(&mut line).await.unwrap();
        assert!(line.contains("\"type\":\"status\""));
        cancel.cancel();
    }

    #[tokio::test]
    async fn server_closes_a_connection_with_a_wrong_secret() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();
        let _s = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("right".into())),
            cancel.clone(),
        )
        .await
        .unwrap();
        let mut stream = UnixStream::connect(&sock).await.unwrap();
        stream
            .write_all(b"{\"type\":\"hello\",\"secret\":\"wrong\"}\n")
            .await
            .unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        assert!(buf.is_empty(), "no reply on a wrong secret");
        cancel.cancel();
    }

    #[tokio::test]
    async fn server_refuses_a_request_sent_before_hello() {
        // Events come only from on_connect, so a count of 0 proves no event was
        // sent and no request was served.
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _s = IpcServer::start(
            &sock,
            CountingHandler(Arc::clone(&count)),
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();
        let mut stream = UnixStream::connect(&sock).await.unwrap();
        stream.write_all(b"{\"type\":\"status\"}\n").await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        assert!(buf.is_empty(), "a request before hello is not served");
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "on_connect must not run"
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn server_handles_hello_and_status_in_one_write() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();
        let _s = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();
        let mut stream = UnixStream::connect(&sock).await.unwrap();
        stream
            .write_all(b"{\"type\":\"hello\",\"secret\":\"s\"}\n{\"type\":\"status\"}\n")
            .await
            .unwrap();
        let mut br = BufReader::new(&mut stream);
        let mut ack = String::new();
        br.read_line(&mut ack).await.unwrap();
        assert!(ack.contains("\"ok\":true"));
        let mut status = String::new();
        br.read_line(&mut status).await.unwrap();
        assert!(
            status.contains("\"type\":\"status\""),
            "the request after the hello is served"
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn server_serves_a_request_larger_than_the_hello_cap() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();
        let _s = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();
        let mut stream = UnixStream::connect(&sock).await.unwrap();
        assert!(hello(&mut stream, "s").await.contains("\"ok\":true"));
        // A valid request whose line is well over MAX_HELLO_LINE. It is
        // truncated unless the handshake restored the full request limit.
        let query = "x".repeat(300);
        let req =
            format!("{{\"type\":\"search\",\"query\":\"{query}\",\"limit\":1,\"offset\":0}}\n");
        assert!(req.len() > MAX_HELLO_LINE as usize);
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut resp = String::new();
        reader.read_line(&mut resp).await.unwrap();
        assert!(
            resp.contains("\"type\":\"search\"") && resp.contains("\"ok\":true"),
            "the over-256-byte request gets the normal reply, not a truncated parse error: {resp}"
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn server_rejects_a_pipelined_request_over_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();
        let _s = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();
        let mut stream = UnixStream::connect(&sock).await.unwrap();
        // One write: a valid hello, then a request line past MAX_REQUEST_LINE.
        // The hello read buffers some request bytes that the Take limit never
        // counts, so the line reaches the loop over the limit.
        let big = "x".repeat(MAX_REQUEST_LINE as usize + 1024);
        let payload = format!(
            "{{\"type\":\"hello\",\"secret\":\"s\"}}\n{{\"type\":\"search\",\"query\":\"{big}\",\"limit\":1,\"offset\":0}}\n"
        );
        // The server can reject and close before the whole payload is written,
        // so a write error here is not a test failure; the reply is what matters.
        let _ = stream.write_all(payload.as_bytes()).await;
        let mut reader = BufReader::new(&mut stream);
        let mut ack = String::new();
        reader.read_line(&mut ack).await.unwrap();
        assert!(ack.contains("\"ok\":true"));
        let mut resp = String::new();
        reader.read_line(&mut resp).await.unwrap();
        assert!(
            resp.contains("request_too_large"),
            "an over-limit pipelined request is rejected as too large, not parsed: {resp}"
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn server_serves_a_pipelined_request_under_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();
        let _s = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();
        let mut stream = UnixStream::connect(&sock).await.unwrap();
        // A hello and a request well under the limit, in one write. The query
        // is over the 256-byte hello cap, so it exercises the retained-byte
        // path without hitting MAX_REQUEST_LINE.
        let query = "y".repeat(1000);
        let payload = format!(
            "{{\"type\":\"hello\",\"secret\":\"s\"}}\n{{\"type\":\"search\",\"query\":\"{query}\",\"limit\":1,\"offset\":0}}\n"
        );
        stream.write_all(payload.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut ack = String::new();
        reader.read_line(&mut ack).await.unwrap();
        assert!(ack.contains("\"ok\":true"));
        let mut resp = String::new();
        reader.read_line(&mut resp).await.unwrap();
        assert!(
            resp.contains("\"type\":\"search\"") && resp.contains("\"ok\":true"),
            "a pipelined under-limit request is served: {resp}"
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn server_rotates_the_secret_on_restart() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel_a = CancellationToken::new();
        let server_a = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("A".into())),
            cancel_a.clone(),
        )
        .await
        .unwrap();
        let mut a = UnixStream::connect(&sock).await.unwrap();
        assert!(hello(&mut a, "A").await.contains("\"ok\":true"));
        server_a.shutdown().await;

        let cancel_b = CancellationToken::new();
        let _server_b = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("B".into())),
            cancel_b.clone(),
        )
        .await
        .unwrap();
        let mut old = UnixStream::connect(&sock).await.unwrap();
        old.write_all(b"{\"type\":\"hello\",\"secret\":\"A\"}\n")
            .await
            .unwrap();
        let mut buf = Vec::new();
        old.read_to_end(&mut buf).await.unwrap();
        assert!(buf.is_empty(), "the old secret is refused");
        let mut fresh = UnixStream::connect(&sock).await.unwrap();
        assert!(hello(&mut fresh, "B").await.contains("\"ok\":true"));
        cancel_b.cancel();
    }

    #[tokio::test]
    async fn server_caps_unauthenticated_connections() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();
        let _s = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();
        // Hold MAX_PENDING_HELLO connections open without a hello.
        let mut held = Vec::new();
        for _ in 0..8 {
            held.push(UnixStream::connect(&sock).await.unwrap());
        }
        // Give the accept loop time to spawn a task and take a permit for each.
        tokio::time::sleep(Duration::from_millis(200)).await;
        // The next connection is closed at once, before its deadline.
        let mut over = UnixStream::connect(&sock).await.unwrap();
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), over.read_to_end(&mut buf))
            .await
            .expect("the capped connection closes well before the hello deadline")
            .unwrap();
        assert!(buf.is_empty());
        cancel.cancel();
    }

    #[test]
    fn reject_log_allows_at_most_once_per_second() {
        let log = RejectLog::new();
        assert!(log.allow(Duration::from_millis(0)));
        assert!(!log.allow(Duration::from_millis(500)));
        assert!(log.allow(Duration::from_millis(1000)));
    }

    #[test]
    fn remove_socket_file_deletes_existing_and_ignores_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        std::fs::write(&path, b"x").unwrap();

        remove_socket_file(&path);
        assert!(!path.exists(), "file should be removed");

        // Second call on a now-missing path must not panic.
        remove_socket_file(&path);
    }

    #[tokio::test]
    async fn server_handles_multiple_requests_per_connection() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();

        let _server = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();

        let mut stream = UnixStream::connect(&sock).await.unwrap();
        assert!(hello(&mut stream, "s").await.contains("\"ok\":true"));
        let (reader, mut writer) = tokio::io::split(stream);
        let mut buf_reader = BufReader::new(reader);

        // Send two requests on the same connection
        for _ in 0..2 {
            writer.write_all(b"{\"type\":\"status\"}\n").await.unwrap();
            let mut line = String::new();
            buf_reader.read_line(&mut line).await.unwrap();
            let value: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(value["type"], "status");
            line.clear();
        }

        cancel.cancel();
    }

    #[tokio::test]
    async fn shutdown_stops_server_and_removes_socket() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();

        let server = IpcServer::start(
            &sock,
            MockHandler,
            Arc::new(FixedSecret("s".into())),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(sock.exists());

        server.shutdown().await;

        assert!(
            !sock.exists(),
            "socket file should be removed after shutdown() returns"
        );
    }

    #[tokio::test]
    async fn drop_without_shutdown_eventually_stops_server() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();

        {
            let _server = IpcServer::start(
                &sock,
                MockHandler,
                Arc::new(FixedSecret("s".into())),
                cancel.clone(),
            )
            .await
            .unwrap();
            assert!(sock.exists());
        } // handle dropped here — Drop cancels, cleanup is asynchronous

        // Drop only cancels; the accept task removes the socket asynchronously.
        // Poll for eventual cleanup rather than asserting immediately.
        let mut removed = false;
        for _ in 0..50 {
            if !sock.exists() {
                removed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            removed,
            "socket file should be removed after the handle is dropped"
        );
    }
}
