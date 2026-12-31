use std::collections::HashMap;
use std::hash::Hash;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::UnixListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::{ErrorCode, Hello, HelloAck, HelloTag, Request, RequestHandler, Response};

/// Maximum request line length in `ServerLimits::APP` (64 KB).
const MAX_REQUEST_LINE: u64 = 64 * 1024;

/// A connection has this long to present its hello (design §3).
const HELLO_DEADLINE: Duration = Duration::from_secs(5);
/// The hello line may be at most this many bytes.
const MAX_HELLO_LINE: u64 = 256;
/// At most this many connections may be awaiting a hello at once.
const MAX_PENDING_HELLO: usize = 8;

/// Lets at most one log line through per second. The clock is a monotonic
/// `Instant`, so a wall-clock change cannot silence it.
pub struct LogLimiter {
    start: std::time::Instant,
    /// `u64::MAX` until the first line is logged.
    last_ms: std::sync::atomic::AtomicU64,
}

impl Default for LogLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl LogLimiter {
    pub fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
            last_ms: std::sync::atomic::AtomicU64::new(u64::MAX),
        }
    }

    /// The time since `new`, which [`LogLimiter::allow_now`] passes to
    /// [`LogLimiter::allow`].
    pub fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    /// Whether a line may be logged now.
    pub fn allow_now(&self) -> bool {
        self.allow(self.elapsed())
    }

    /// The rate-limit decision, with elapsed time passed in so a test drives it.
    pub fn allow(&self, elapsed: Duration) -> bool {
        use std::sync::atomic::Ordering;
        let now = elapsed.as_millis() as u64;
        let last = self.last_ms.load(Ordering::Relaxed);
        (last == u64::MAX || now.saturating_sub(last) >= 1000)
            && self
                .last_ms
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
    }
}

/// A server's log of rejected connections, at most one line per second
/// (NFR-4, design §3).
type RejectLog = LogLimiter;

/// The limits a server applies to its connections.
/// `None` turns a limit off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerLimits {
    /// Connections that may wait for their hello at once.
    pub pending: usize,
    /// How long a connection has to send its hello.
    pub hello_deadline: Duration,
    /// The longest request line, in bytes.
    pub max_line: u64,
    /// Connections that may be open at once after their hello.
    pub open_total: Option<usize>,
    /// Connections one peer may have open at once.
    pub open_per_peer: Option<usize>,
    /// How long a connection may wait without a complete request line.
    pub idle: Option<Duration>,
    /// How long one reply may take to send.
    pub send_timeout: Option<Duration>,
}

impl ServerLimits {
    /// `ipc.sock`, the app's socket.
    pub const APP: Self = Self {
        pending: MAX_PENDING_HELLO,
        hello_deadline: HELLO_DEADLINE,
        max_line: MAX_REQUEST_LINE,
        open_total: None,
        open_per_peer: None,
        idle: None,
        send_timeout: None,
    };

    /// `assist.sock`, the assistants' socket.
    pub const ASSIST: Self = Self {
        pending: 8,
        hello_deadline: Duration::from_secs(5),
        max_line: 8 * 1024,
        open_total: Some(8),
        open_per_peer: Some(4),
        idle: Some(Duration::from_secs(10 * 60)),
        send_timeout: Some(Duration::from_secs(10)),
    };
}

/// What a protocol makes of a connection's first line.
pub enum HelloVerdict<P> {
    /// Serve the connection as `peer`, after sending `ack`, unless an
    /// open-connection cap is full.
    Accept { peer: P, ack: Vec<u8> },
    /// Send `reply` if there is one, then close. `reason` goes to the
    /// rate-limited log.
    Reject {
        reply: Option<Vec<u8>>,
        reason: &'static str,
    },
}

/// One socket's hello and requests. The server reads and frames the lines and
/// applies its [`ServerLimits`]. Each line a method returns is without its
/// newline. An empty line closes the connection without a write.
pub trait LineProtocol: Send + Sync + 'static {
    /// Who a connection is, for the per-peer cap and for each request.
    type Peer: Clone + Eq + std::hash::Hash + Send + Sync + 'static;

    /// The socket's file name, which the rejected-connection log line names.
    const SOCKET: &'static str;

    /// Judge a connection's first line.
    fn hello(&self, line: &[u8]) -> HelloVerdict<Self::Peer>;

    /// Runs once for each accepted connection, before its first request.
    fn on_connect(&self, _peer: &Self::Peer) {}

    /// A token that closes this peer's connections when it is cancelled. The
    /// server asks once a connection has its slot, before the ack. With
    /// `None`, nothing closes the connection early for its peer. The other
    /// limits still apply.
    fn peer_closer(&self, _peer: &Self::Peer) -> Option<CancellationToken> {
        None
    }

    /// Answer one complete request line.
    fn handle_line(&self, peer: &Self::Peer, line: &[u8]) -> impl Future<Output = Vec<u8>> + Send;

    /// The reply when an open-connection cap is full.
    fn too_many(&self) -> Vec<u8>;

    /// The reply to a line over [`ServerLimits::max_line`].
    fn too_large(&self) -> Vec<u8>;
}

/// Read the first line, at most `max_hello_len` bytes within `deadline`, and
/// return it without its newline. It returns `None` when the read times out,
/// fails, gets no bytes, or is cut at the limit. It reads from the buffered
/// reader the request loop reuses, and it sets the `Take` limit to `max_line`
/// before it returns, so a byte after the hello is not lost.
async fn read_hello<R: AsyncRead + Unpin>(
    reader: &mut BufReader<tokio::io::Take<R>>,
    deadline: Duration,
    max_hello_len: u64,
    max_line: u64,
) -> Option<Vec<u8>> {
    reader.get_mut().set_limit(max_hello_len);
    let mut buf = Vec::new();
    let read = tokio::time::timeout(deadline, reader.read_until(b'\n', &mut buf)).await;
    reader.get_mut().set_limit(max_line);

    if !matches!(read, Ok(Ok(n)) if n > 0) {
        return None;
    }
    if buf.len() as u64 == max_hello_len && !buf.ends_with(b"\n") {
        return None;
    }
    if buf.ends_with(b"\n") {
        buf.pop();
    }
    Some(buf)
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
/// Returns whether a file was removed.
fn remove_socket_file(path: &Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            log::warn!("failed to remove socket file {name}: {e}");
            false
        }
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

/// The app's socket: the secret hello, then `Request` lines answered by a
/// [`RequestHandler`].
struct AppProtocol<H> {
    handler: H,
    authenticator: Arc<dyn PeerAuthenticator>,
    bad_request_log: LogLimiter,
}

const APP_SOCKET: &str = "ipc.sock";

/// The log line for a request that didn't parse. It holds only the kind of
/// error, since serde's message can quote part of the request.
fn bad_request_line(e: &serde_json::Error) -> String {
    format!("{APP_SOCKET} request not understood: {:?}", e.classify())
}

impl<H: RequestHandler> AppProtocol<H> {
    fn reply(&self, line: &[u8]) -> Vec<u8> {
        let response = match std::str::from_utf8(line) {
            Err(_) => Response::Error {
                ok: false,
                code: ErrorCode::InvalidUtf8,
                message: "invalid UTF-8".to_string(),
            },
            Ok(text) => match serde_json::from_str::<Request>(text.trim()) {
                Ok(req) => self.handler.handle(req),
                Err(e) => {
                    if self.bad_request_log.allow_now() {
                        log::warn!("{}", bad_request_line(&e));
                    }
                    Response::Error {
                        ok: false,
                        code: ErrorCode::InvalidRequest,
                        message: "invalid request".to_string(),
                    }
                }
            },
        };
        response_line(&response)
    }
}

impl<H: RequestHandler> LineProtocol for AppProtocol<H> {
    type Peer = ();

    const SOCKET: &'static str = APP_SOCKET;

    fn hello(&self, line: &[u8]) -> HelloVerdict<()> {
        app_hello(self.authenticator.as_ref(), line)
    }

    fn on_connect(&self, _peer: &()) {
        self.handler.on_connect();
    }

    fn handle_line(&self, _peer: &(), line: &[u8]) -> impl Future<Output = Vec<u8>> + Send {
        std::future::ready(self.reply(line))
    }

    /// Empty. This protocol's server never sends it.
    fn too_many(&self) -> Vec<u8> {
        Vec::new()
    }

    fn too_large(&self) -> Vec<u8> {
        response_line(&Response::Error {
            ok: false,
            code: ErrorCode::RequestTooLarge,
            message: "request too large".to_string(),
        })
    }
}

/// The app's hello: a `Hello` whose secret the authenticator accepts.
fn app_hello(authenticator: &dyn PeerAuthenticator, line: &[u8]) -> HelloVerdict<()> {
    let refused = || HelloVerdict::Reject {
        reply: None,
        reason: "handshake failed",
    };
    let Some(hello) = std::str::from_utf8(line)
        .ok()
        .and_then(|s| serde_json::from_str::<Hello>(s.trim()).ok())
    else {
        return refused();
    };
    if !authenticator.verify(hello.secret.as_bytes()) {
        return refused();
    }
    match serde_json::to_vec(&HelloAck {
        kind: HelloTag::Hello,
        ok: true,
    }) {
        Ok(ack) => HelloVerdict::Accept { peer: (), ack },
        Err(_) => refused(),
    }
}

/// A response as one JSON line. A serializing failure gives an empty line,
/// which closes the connection.
fn response_line(response: &Response) -> Vec<u8> {
    serde_json::to_vec(response).unwrap_or_else(|e| {
        log::error!("Failed to serialize response: {e}");
        Vec::new()
    })
}

/// How sending one line ended.
#[derive(Debug)]
enum Sent {
    Done,
    /// The line was empty, or the write failed.
    Failed,
    /// The peer didn't take the line within the timeout.
    TimedOut,
}

/// Write `line` and its newline, within `timeout` when one is set. An empty
/// line writes nothing.
async fn send<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut line: Vec<u8>,
    timeout: Option<Duration>,
) -> Sent {
    if line.is_empty() {
        return Sent::Failed;
    }
    line.push(b'\n');
    let written = match timeout {
        None => writer.write_all(&line).await,
        Some(limit) => match tokio::time::timeout(limit, writer.write_all(&line)).await {
            Ok(result) => result,
            Err(_) => return Sent::TimedOut,
        },
    };
    match written {
        Ok(()) => Sent::Done,
        Err(_) => Sent::Failed,
    }
}

/// Counts the open connections, in total and per peer, against their caps.
struct OpenConns<K> {
    total_cap: Option<usize>,
    per_peer_cap: Option<usize>,
    counts: std::sync::Mutex<OpenCounts<K>>,
}

struct OpenCounts<K> {
    total: usize,
    by_peer: HashMap<K, usize>,
}

/// One open connection's place in the counts, given back on drop.
struct OpenSlot<'a, K: Eq + Hash> {
    conns: &'a OpenConns<K>,
    peer: K,
}

impl<K: Clone + Eq + Hash> OpenConns<K> {
    fn new(total_cap: Option<usize>, per_peer_cap: Option<usize>) -> Self {
        Self {
            total_cap,
            per_peer_cap,
            counts: std::sync::Mutex::new(OpenCounts {
                total: 0,
                by_peer: HashMap::new(),
            }),
        }
    }

    /// A slot for `peer`, or `None` when either cap is full.
    fn try_open(&self, peer: &K) -> Option<OpenSlot<'_, K>> {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        let mine = counts.by_peer.get(peer).copied().unwrap_or(0);
        if self.total_cap.is_some_and(|cap| counts.total >= cap)
            || self.per_peer_cap.is_some_and(|cap| mine >= cap)
        {
            return None;
        }
        counts.total += 1;
        *counts.by_peer.entry(peer.clone()).or_insert(0) += 1;
        Some(OpenSlot {
            conns: self,
            peer: peer.clone(),
        })
    }

    #[cfg(test)]
    fn total(&self) -> usize {
        self.counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .total
    }
}

impl<K: Eq + Hash> Drop for OpenSlot<'_, K> {
    fn drop(&mut self) {
        let mut counts = self
            .conns
            .counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        counts.total = counts.total.saturating_sub(1);
        if let Some(n) = counts.by_peer.get_mut(&self.peer) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                counts.by_peer.remove(&self.peer);
            }
        }
    }
}

/// How waiting for the next request line ended.
enum LineRead {
    Line,
    Eof,
    Idle,
    Failed(std::io::Error),
}

/// Read the next line into `buf`. With `idle` set, give up when no complete
/// line arrives in that time, counted from the start of the wait.
async fn next_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    idle: Option<Duration>,
) -> LineRead {
    let read = reader.read_until(b'\n', buf);
    let result = match idle {
        None => read.await,
        Some(limit) => match tokio::time::timeout(limit, read).await {
            Ok(result) => result,
            Err(_) => return LineRead::Idle,
        },
    };
    match result {
        Ok(0) => LineRead::Eof,
        Ok(_) => LineRead::Line,
        Err(e) => LineRead::Failed(e),
    }
}

/// What every connection of one server shares.
struct Shared<P: LineProtocol> {
    protocol: Arc<P>,
    limits: ServerLimits,
    pending: tokio::sync::Semaphore,
    open: OpenConns<P::Peer>,
    reject_log: RejectLog,
    /// Kept apart from `reject_log`, so a peer that keeps timing out can't
    /// hide the reject lines.
    closed_log: LogLimiter,
    accept_log: LogLimiter,
}

impl<P: LineProtocol> Shared<P> {
    fn new(protocol: Arc<P>, limits: ServerLimits) -> Self {
        Self {
            protocol,
            limits,
            pending: tokio::sync::Semaphore::new(limits.pending),
            open: OpenConns::new(limits.open_total, limits.open_per_peer),
            reject_log: RejectLog::new(),
            closed_log: LogLimiter::new(),
            accept_log: LogLimiter::new(),
        }
    }

    /// Log a rejected connection, at most once per second, with the socket's
    /// name.
    fn log_reject(&self, reason: &str) {
        if self.reject_log.allow_now() {
            log::warn!("{} connection rejected: {reason}", P::SOCKET);
        }
    }

    /// Log a connection the server closed, for a limit or a failed read, at
    /// most once per second, with the socket's name.
    fn log_closed(&self, level: log::Level, reason: &str) {
        if self.closed_log.allow_now() {
            log::log!(level, "{} connection closed: {reason}", P::SOCKET);
        }
    }

    /// Send `line` within the send timeout, and say whether it went out.
    async fn send<W: AsyncWrite + Unpin>(&self, writer: &mut W, line: Vec<u8>) -> bool {
        match send(writer, line, self.limits.send_timeout).await {
            Sent::Done => true,
            Sent::Failed => false,
            Sent::TimedOut => {
                self.log_closed(log::Level::Warn, "reply not taken in time");
                false
            }
        }
    }
}

/// Serve one connection: hold a pending-hello slot, judge the hello, take an
/// open slot, then answer each request line until the peer leaves, the idle
/// timer runs out, the peer's closer is cancelled or the server stops.
async fn serve_connection<P, S>(stream: S, shared: Arc<Shared<P>>, cancel: CancellationToken)
where
    P: LineProtocol,
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let limits = shared.limits;
    let Ok(permit) = shared.pending.try_acquire() else {
        shared.log_reject("too many connections awaiting a hello");
        return;
    };

    let (reader, mut writer) = tokio::io::split(stream);
    // Limit reader to the line limit to prevent unbounded allocation
    let mut buf_reader = BufReader::new(reader.take(limits.max_line));

    // Watch the cancel token so a shutdown mid-hello returns at once.
    let hello = tokio::select! {
        _ = cancel.cancelled() => return,
        hello = read_hello(&mut buf_reader, limits.hello_deadline, MAX_HELLO_LINE, limits.max_line) => hello,
    };
    let Some(line) = hello else {
        shared.log_reject("handshake failed");
        return;
    };
    // Until the ack is out, a shutdown ends a send that waits on the peer.
    let (peer, ack) = match shared.protocol.hello(&line) {
        HelloVerdict::Accept { peer, ack } => (peer, ack),
        HelloVerdict::Reject { reply, reason } => {
            if let Some(reply) = reply {
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = shared.send(&mut writer, reply) => {}
                }
            }
            shared.log_reject(reason);
            return;
        }
    };
    let Some(_slot) = shared.open.try_open(&peer) else {
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = shared.send(&mut writer, shared.protocol.too_many()) => {}
        }
        shared.log_reject("too many open connections");
        return;
    };
    let closer = shared.protocol.peer_closer(&peer).unwrap_or_default();
    let acked = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        _ = closer.cancelled() => {
            shared.log_closed(log::Level::Info, "its peer was closed");
            return;
        }
        acked = shared.send(&mut writer, ack) => acked,
    };
    if !acked {
        shared.log_reject("handshake failed");
        return;
    }
    drop(permit);
    shared.protocol.on_connect(&peer);

    let mut buf = Vec::new();
    loop {
        buf.clear();
        // A cancel or an idle cut ends the read and closes the connection,
        // so a partial line in `buf` is dropped, never resumed.
        // A closed peer wins over a line that is waiting to be read.
        let read = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = closer.cancelled() => {
                shared.log_closed(log::Level::Info, "its peer was closed");
                break;
            }
            read = next_line(&mut buf_reader, &mut buf, limits.idle) => read,
        };
        match read {
            LineRead::Line => {}
            LineRead::Eof => break, // client disconnected
            LineRead::Idle => {
                shared.log_closed(log::Level::Info, "idle");
                break;
            }
            LineRead::Failed(e) => {
                shared.log_closed(log::Level::Error, &format!("read failed: {:?}", e.kind()));
                break;
            }
        }
        // Count retained bytes too: the hello read can leave buffered request
        // bytes that the Take limit never counted, so a pipelined line can land
        // over the limit. Reject at or over the limit.
        let len = buf.len() as u64;
        if len > limits.max_line || (len == limits.max_line && !buf.ends_with(b"\n")) {
            shared.log_closed(log::Level::Warn, "request over the line limit");
            shared.send(&mut writer, shared.protocol.too_large()).await;
            break; // close connection — framing is desynced
        }
        if buf.ends_with(b"\n") {
            buf.pop();
        }
        let reply = shared.protocol.handle_line(&peer, &buf).await;
        if !shared.send(&mut writer, reply).await {
            break;
        }
        buf_reader.get_mut().set_limit(limits.max_line);
    }
}

/// Serves connections that come as streams instead of from a socket, with the
/// handling and limits a socket connection gets. Tests serve in-memory pipes
/// through it, so they control how much a pipe holds.
pub struct StreamServer<P: LineProtocol> {
    shared: Arc<Shared<P>>,
    cancel: CancellationToken,
}

impl<P: LineProtocol> StreamServer<P> {
    pub fn new(protocol: Arc<P>, limits: ServerLimits, cancel: CancellationToken) -> Self {
        Self {
            shared: Arc::new(Shared::new(protocol, limits)),
            cancel,
        }
    }

    /// Serve `stream` on a task of its own, as the accept loop serves a
    /// connection.
    pub fn serve<S>(&self, stream: S)
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        tokio::spawn(serve_connection(
            stream,
            Arc::clone(&self.shared),
            self.cancel.clone(),
        ));
    }
}

/// A Unix socket server that frames newline-delimited lines for one
/// [`LineProtocol`] under one [`ServerLimits`].
pub struct IpcServer {
    /// Child of the caller's token; cancelling it stops only this server.
    server_token: CancellationToken,
    /// Accept-loop task handle. `shutdown()` takes it, so a later `Drop`
    /// finds `None` and skips its cancellation.
    accept_handle: Option<JoinHandle<()>>,
}

impl IpcServer {
    /// Start the app's server: [`ServerLimits::APP`], the secret hello, and
    /// `handler` for each request.
    pub async fn start(
        socket_path: &Path,
        handler: impl RequestHandler,
        authenticator: Arc<dyn PeerAuthenticator>,
        cancel: CancellationToken,
    ) -> Result<Self, ServerError> {
        let installer = Arc::clone(&authenticator);
        let protocol = Arc::new(AppProtocol {
            handler,
            authenticator,
            bad_request_log: LogLimiter::new(),
        });
        Self::start_with(
            socket_path,
            ServerLimits::APP,
            protocol,
            move || installer.install(),
            cancel,
        )
        .await
    }

    /// Start a server for `protocol` on `socket_path`.
    ///
    /// Binds to `socket_path` and spawns an accept loop as a tokio task. If a
    /// stale socket file exists, it is removed before binding. `install` runs
    /// once, after the bind and before the first accept, and its error fails
    /// the start. The server stops when `cancel` is triggered, and the socket
    /// file is removed.
    pub async fn start_with<P: LineProtocol>(
        socket_path: &Path,
        limits: ServerLimits,
        protocol: Arc<P>,
        install: impl FnOnce() -> std::io::Result<()>,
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
                    if remove_socket_file(socket_path) {
                        log::info!("removed a stale {}", P::SOCKET);
                    }
                }
            }
        }

        let listener = UnixListener::bind(socket_path).map_err(|e| ServerError::Bind {
            path: socket_path.to_path_buf(),
            source: e,
        })?;

        harden_socket_permissions(socket_path)?;

        if let Err(source) = install() {
            remove_socket_file(socket_path);
            return Err(ServerError::SecretInstall { source });
        }

        log::info!("{} listening", P::SOCKET);

        let shared = Arc::new(Shared::new(protocol, limits));
        let path = socket_path.to_path_buf();
        let server_token = cancel.child_token();
        let task_cancel = server_token.clone();

        let accept_handle = tokio::spawn(async move {
            Self::accept_loop(listener, shared, task_cancel).await;
            // Clean up socket file on shutdown
            remove_socket_file(&path);
            log::info!("{} stopped", P::SOCKET);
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

    async fn accept_loop<P: LineProtocol, A: Acceptor>(
        mut listener: A,
        shared: Arc<Shared<P>>,
        cancel: CancellationToken,
    ) {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                result = listener.next_conn() => {
                    match result {
                        Ok(stream) => {
                            tokio::spawn(serve_connection(stream, Arc::clone(&shared), cancel.clone()));
                        }
                        Err(e) => {
                            if shared.accept_log.allow_now() {
                                log::error!("{} accept error: {e}", P::SOCKET);
                            }
                            // An error that lasts, such as running out of file
                            // descriptors, would otherwise spin the loop.
                            tokio::select! {
                                _ = cancel.cancelled() => break,
                                _ = tokio::time::sleep(ACCEPT_RETRY) => {}
                            }
                        }
                    }
                }
            }
        }
    }
}

/// How long the accept loop waits after an accept error.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// Where a server's connections come from.
trait Acceptor: Send + 'static {
    type Stream: AsyncRead + AsyncWrite + Send + 'static;

    fn next_conn(&mut self) -> impl Future<Output = std::io::Result<Self::Stream>> + Send;
}

impl Acceptor for UnixListener {
    type Stream = tokio::net::UnixStream;

    async fn next_conn(&mut self) -> std::io::Result<Self::Stream> {
        self.accept().await.map(|(stream, _addr)| stream)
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
                        assistant_reading: None,
                        exclusion_hold: None,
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
                Request::GetExcludedApps => Response::GetExcludedApps {
                    ok: true,
                    bundle_ids: vec![],
                },
                Request::SetExcludedApps { bundle_ids } => Response::SetExcludedApps {
                    ok: true,
                    bundle_ids,
                },
                Request::SetRetention { .. } => Response::SetRetention {
                    ok: true,
                    retention: Some(crate::Retention::Days { value: 90 }),
                    needs_confirmation: None,
                },
                Request::AssistantAdd { .. }
                | Request::AssistantList
                | Request::AssistantChange { .. }
                | Request::AssistantRenew { .. }
                | Request::AssistantRemove { .. }
                | Request::AssistantReads { .. } => Response::AssistantRemoved { ok: true },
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

        assert!(remove_socket_file(&path), "a removed file reports true");
        assert!(!path.exists(), "file should be removed");

        // Second call on a now-missing path must not panic.
        assert!(!remove_socket_file(&path), "a missing file reports false");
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

    /// The reply to `big`, longer than any in-memory test pipe holds.
    const BIG_REPLY: usize = 64 * 1024;

    /// `ServerLimits::ASSIST` with the open caps, idle time and send timeout off.
    const TEST_LIMITS: ServerLimits = ServerLimits {
        open_total: None,
        open_per_peer: None,
        idle: None,
        send_timeout: None,
        ..ServerLimits::ASSIST
    };

    /// A line protocol for the core's tests. `hello <name>` makes the connection
    /// `name`, `hold` waits for `release`, `big` gets `BIG_REPLY` bytes, and any
    /// other line is echoed. The hello `refuse big` is refused with
    /// `BIG_REPLY` bytes, and any other hello with `no`.
    #[derive(Default)]
    struct TestProtocol {
        release: tokio::sync::Notify,
        /// Every peer's closer is cancelled before its ack.
        closed_peers: bool,
    }

    impl LineProtocol for TestProtocol {
        type Peer = String;

        const SOCKET: &'static str = "test.sock";

        fn hello(&self, line: &[u8]) -> HelloVerdict<Self::Peer> {
            match line.strip_prefix(b"hello ") {
                Some(name) => HelloVerdict::Accept {
                    peer: String::from_utf8_lossy(name).into_owned(),
                    ack: b"ack".to_vec(),
                },
                None if line == b"refuse big" => HelloVerdict::Reject {
                    reply: Some(vec![b'n'; BIG_REPLY]),
                    reason: "test refusal",
                },
                None => HelloVerdict::Reject {
                    reply: Some(b"no".to_vec()),
                    reason: "test refusal",
                },
            }
        }

        fn handle_line(
            &self,
            _peer: &Self::Peer,
            line: &[u8],
        ) -> impl Future<Output = Vec<u8>> + Send {
            let line = line.to_vec();
            async move {
                if line == b"hold" {
                    self.release.notified().await;
                    return b"held".to_vec();
                }
                if line == b"big" {
                    return vec![b'x'; BIG_REPLY];
                }
                line
            }
        }

        fn peer_closer(&self, _peer: &Self::Peer) -> Option<CancellationToken> {
            self.closed_peers.then(|| {
                let closer = CancellationToken::new();
                closer.cancel();
                closer
            })
        }

        fn too_many(&self) -> Vec<u8> {
            b"too many".to_vec()
        }

        fn too_large(&self) -> Vec<u8> {
            b"too large".to_vec()
        }
    }

    type Client = (
        BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    );

    /// Serve one in-memory connection. Each direction holds 256 bytes before a
    /// write waits.
    fn serve_duplex(shared: &Arc<Shared<TestProtocol>>, cancel: &CancellationToken) -> Client {
        let (client, server) = tokio::io::duplex(256);
        tokio::spawn(serve_connection(server, Arc::clone(shared), cancel.clone()));
        let (reader, writer) = tokio::io::split(client);
        (BufReader::new(reader), writer)
    }

    /// `serve_duplex`, then the hello for `name` and its ack.
    async fn hello_duplex(
        shared: &Arc<Shared<TestProtocol>>,
        cancel: &CancellationToken,
        name: &str,
    ) -> Client {
        let (mut reader, mut writer) = serve_duplex(shared, cancel);
        writer
            .write_all(format!("hello {name}\n").as_bytes())
            .await
            .unwrap();
        assert_eq!(line_of(&mut reader).await, "ack\n");
        (reader, writer)
    }

    async fn line_of(
        reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    ) -> String {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        line
    }

    #[test]
    fn server_limits_match_the_design_table() {
        assert_eq!(
            ServerLimits::APP,
            ServerLimits {
                pending: 8,
                hello_deadline: Duration::from_secs(5),
                max_line: 64 * 1024,
                open_total: None,
                open_per_peer: None,
                idle: None,
                send_timeout: None,
            }
        );
        assert_eq!(
            ServerLimits::ASSIST,
            ServerLimits {
                pending: 8,
                hello_deadline: Duration::from_secs(5),
                max_line: 8 * 1024,
                open_total: Some(8),
                open_per_peer: Some(4),
                idle: Some(Duration::from_secs(10 * 60)),
                send_timeout: Some(Duration::from_secs(10)),
            }
        );
    }

    #[tokio::test]
    async fn start_with_serves_a_line_protocol_on_its_own_socket() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("line.sock");
        let cancel = CancellationToken::new();
        let installed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&installed);
        let _server = IpcServer::start_with(
            &sock,
            TEST_LIMITS,
            Arc::new(TestProtocol::default()),
            move || {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(installed.load(std::sync::atomic::Ordering::SeqCst));
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut stream = UnixStream::connect(&sock).await.unwrap();
        stream.write_all(b"hello a\nping\n").await.unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut ack = String::new();
        reader.read_line(&mut ack).await.unwrap();
        assert_eq!(ack, "ack\n");
        let mut echo = String::new();
        reader.read_line(&mut echo).await.unwrap();
        assert_eq!(echo, "ping\n");

        let mut refused = UnixStream::connect(&sock).await.unwrap();
        refused.write_all(b"nope\n").await.unwrap();
        let mut rest = Vec::new();
        refused.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, b"no\n", "a refusal sends its reply, then closes");
        cancel.cancel();
    }

    #[tokio::test]
    async fn a_peer_closed_before_its_ack_gets_no_ack_and_logs_the_close() {
        let records = captured_log();
        let protocol = TestProtocol {
            closed_peers: true,
            ..TestProtocol::default()
        };
        let shared = Arc::new(Shared::new(Arc::new(protocol), TEST_LIMITS));
        let cancel = CancellationToken::new();
        let (mut reader, mut writer) = serve_duplex(&shared, &cancel);
        writer.write_all(b"hello a\n").await.unwrap();
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty(), "no ack: {rest:?}");

        let here = std::thread::current().id();
        let records = records.lock().unwrap_or_else(|e| e.into_inner());
        let closed = records
            .iter()
            .filter(|(thread, line)| {
                *thread == here && line == "test.sock connection closed: its peer was closed"
            })
            .count();
        assert_eq!(closed, 1);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_holds_its_lines_to_its_own_limit() {
        let shared = Arc::new(Shared::new(Arc::new(TestProtocol::default()), TEST_LIMITS));
        let cancel = CancellationToken::new();
        let (mut reader, mut writer) = hello_duplex(&shared, &cancel, "a").await;
        let max = TEST_LIMITS.max_line as usize;

        let mut fits = vec![b'y'; max - 1];
        fits.push(b'\n');
        writer.write_all(&fits).await.unwrap();
        assert_eq!(
            line_of(&mut reader).await.len(),
            max,
            "a line of exactly the limit is served"
        );

        writer.write_all(&vec![b'x'; max]).await.unwrap();
        assert_eq!(line_of(&mut reader).await, "too large\n");
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await.unwrap();
        assert!(
            rest.is_empty(),
            "the connection closes after a line over the limit"
        );
    }

    /// Send the hello for `name`, then read until the server closes.
    async fn refused_with(
        shared: &Arc<Shared<TestProtocol>>,
        cancel: &CancellationToken,
        name: &str,
    ) -> String {
        let (mut reader, mut writer) = serve_duplex(shared, cancel);
        writer
            .write_all(format!("hello {name}\n").as_bytes())
            .await
            .unwrap();
        let mut all = String::new();
        tokio::time::timeout(Duration::from_secs(1), reader.read_to_string(&mut all))
            .await
            .expect("the server closes the connection")
            .unwrap();
        all
    }

    #[test]
    fn open_slots_count_per_peer_and_in_total() {
        let conns = OpenConns::new(Some(3), Some(2));
        let a1 = conns.try_open(&"a").expect("first of a");
        let a2 = conns.try_open(&"a").expect("second of a");
        assert!(
            conns.try_open(&"a").is_none(),
            "a third of a is over the per-peer cap"
        );
        let b1 = conns.try_open(&"b").expect("first of b");
        assert!(
            conns.try_open(&"c").is_none(),
            "a fourth in all is over the total cap"
        );
        drop(a1);
        assert!(
            conns.try_open(&"c").is_some(),
            "a dropped slot is given back"
        );
        drop((a2, b1));
        assert_eq!(conns.total(), 0);

        let unlimited = OpenConns::new(None, None);
        let many: Vec<_> = (0..100)
            .map(|_| unlimited.try_open(&"a").unwrap())
            .collect();
        assert_eq!(many.len(), 100);
    }

    #[tokio::test(start_paused = true)]
    async fn the_fifth_connection_of_a_peer_and_the_ninth_in_all_get_too_many() {
        let limits = ServerLimits {
            open_total: ServerLimits::ASSIST.open_total,
            open_per_peer: ServerLimits::ASSIST.open_per_peer,
            ..TEST_LIMITS
        };
        let shared = Arc::new(Shared::new(Arc::new(TestProtocol::default()), limits));
        let cancel = CancellationToken::new();
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(hello_duplex(&shared, &cancel, "a").await);
        }
        assert_eq!(refused_with(&shared, &cancel, "a").await, "too many\n");
        for name in ["b", "c", "d", "e"] {
            held.push(hello_duplex(&shared, &cancel, name).await);
        }
        assert_eq!(held.len(), 8);
        assert_eq!(refused_with(&shared, &cancel, "f").await, "too many\n");
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_connection_gives_back_its_open_slot() {
        let limits = ServerLimits {
            open_total: Some(1),
            open_per_peer: Some(1),
            ..TEST_LIMITS
        };
        let shared = Arc::new(Shared::new(Arc::new(TestProtocol::default()), limits));
        let cancel = CancellationToken::new();
        let first = hello_duplex(&shared, &cancel, "a").await;
        assert_eq!(refused_with(&shared, &cancel, "a").await, "too many\n");
        drop(first);
        for _ in 0..100 {
            if shared.open.total() == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            shared.open.total(),
            0,
            "the closed connection gave its slot back"
        );
        let _again = hello_duplex(&shared, &cancel, "a").await;
    }

    #[tokio::test]
    async fn a_hello_over_the_hello_limit_closes_the_connection() {
        let shared = Arc::new(Shared::new(Arc::new(TestProtocol::default()), TEST_LIMITS));
        let cancel = CancellationToken::new();
        let (mut reader, mut writer) = serve_duplex(&shared, &cancel);
        // A hello the test protocol would accept, cut at the limit, must still
        // be refused.
        let mut line = b"hello ".to_vec();
        line.extend(std::iter::repeat_n(b'a', MAX_HELLO_LINE as usize + 44));
        line.push(b'\n');
        tokio::spawn(async move {
            let _ = writer.write_all(&line).await;
            writer
        });
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_to_end(&mut rest))
            .await
            .expect("an oversize hello closes the connection")
            .unwrap();
        assert!(rest.is_empty(), "an oversize hello gets no ack");
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_with_no_hello_closes_at_the_hello_deadline() {
        let shared = Arc::new(Shared::new(Arc::new(TestProtocol::default()), TEST_LIMITS));
        let cancel = CancellationToken::new();
        let (mut reader, _writer) = serve_duplex(&shared, &cancel);
        let deadline = TEST_LIMITS.hello_deadline;
        let mut rest = Vec::new();
        assert!(
            tokio::time::timeout(
                deadline - Duration::from_secs(1),
                reader.read_to_end(&mut rest)
            )
            .await
            .is_err(),
            "still open a second before the deadline"
        );
        tokio::time::timeout(Duration::from_secs(2), reader.read_to_end(&mut rest))
            .await
            .expect("closed once the deadline passed")
            .unwrap();
        assert!(rest.is_empty(), "no ack");
    }

    #[tokio::test(start_paused = true)]
    async fn the_idle_timer_cuts_a_half_line_after_the_idle_time() {
        let limits = ServerLimits {
            idle: ServerLimits::ASSIST.idle,
            ..TEST_LIMITS
        };
        let idle = limits.idle.unwrap();
        let shared = Arc::new(Shared::new(Arc::new(TestProtocol::default()), limits));
        let cancel = CancellationToken::new();
        let (mut reader, mut writer) = hello_duplex(&shared, &cancel, "a").await;

        writer.write_all(b"half a li").await.unwrap();
        tokio::time::sleep(idle - Duration::from_secs(1)).await;
        writer
            .write_all(b"ne")
            .await
            .expect("still open a second before the idle time");
        tokio::time::sleep(Duration::from_secs(2)).await;

        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), reader.read_to_end(&mut rest))
            .await
            .expect("cut once the idle time passed, counted from the start of the wait")
            .unwrap();
        assert!(rest.is_empty(), "a cut line gets no reply");
    }

    #[tokio::test(start_paused = true)]
    async fn the_idle_timer_never_cuts_a_connection_while_it_serves_a_request() {
        let limits = ServerLimits {
            idle: ServerLimits::ASSIST.idle,
            ..TEST_LIMITS
        };
        let idle = limits.idle.unwrap();
        let protocol = Arc::new(TestProtocol::default());
        let shared = Arc::new(Shared::new(Arc::clone(&protocol), limits));
        let cancel = CancellationToken::new();
        let (mut reader, mut writer) = hello_duplex(&shared, &cancel, "a").await;

        writer.write_all(b"hold\n").await.unwrap();
        tokio::time::sleep(idle * 3).await;
        protocol.release.notify_one();
        assert_eq!(line_of(&mut reader).await, "held\n");
        writer.write_all(b"ping\n").await.unwrap();
        assert_eq!(
            line_of(&mut reader).await,
            "ping\n",
            "still served after the long request"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_send_timeout_closes_a_client_that_never_reads() {
        let limits = ServerLimits {
            send_timeout: ServerLimits::ASSIST.send_timeout,
            ..TEST_LIMITS
        };
        let wait = limits.send_timeout.unwrap();
        let shared = Arc::new(Shared::new(Arc::new(TestProtocol::default()), limits));
        let cancel = CancellationToken::new();
        let (mut reader, mut writer) = hello_duplex(&shared, &cancel, "a").await;

        writer.write_all(b"big\n").await.unwrap();
        tokio::time::sleep(wait - Duration::from_secs(1)).await;
        writer
            .write_all(b"x")
            .await
            .expect("still open while the send waits");
        tokio::time::sleep(Duration::from_secs(2)).await;

        let mut got = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), reader.read_to_end(&mut got))
            .await
            .expect("closed once the send timed out")
            .unwrap();
        assert!(
            got.len() < BIG_REPLY,
            "only part of the reply went out, got {} bytes",
            got.len()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_with_no_idle_time_keeps_an_idle_connection() {
        let shared = Arc::new(Shared::new(
            Arc::new(TestProtocol::default()),
            ServerLimits::APP,
        ));
        let cancel = CancellationToken::new();
        let (mut reader, mut writer) = hello_duplex(&shared, &cancel, "a").await;
        tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
        writer.write_all(b"ping\n").await.unwrap();
        assert_eq!(line_of(&mut reader).await, "ping\n");
    }

    /// Serve one in-memory connection whose client sends `hello` and then
    /// never reads. Returns the server's task and the client, kept open.
    async fn serve_unread(
        shared: &Arc<Shared<TestProtocol>>,
        cancel: &CancellationToken,
        hello: &[u8],
    ) -> (JoinHandle<()>, tokio::io::DuplexStream) {
        let (mut client, server) = tokio::io::duplex(256);
        client.write_all(hello).await.unwrap();
        let task = tokio::spawn(serve_connection(server, Arc::clone(shared), cancel.clone()));
        (task, client)
    }

    #[tokio::test(start_paused = true)]
    async fn the_send_timeout_ends_a_refusal_the_client_never_reads() {
        let limits = ServerLimits {
            send_timeout: ServerLimits::ASSIST.send_timeout,
            ..TEST_LIMITS
        };
        let wait = limits.send_timeout.unwrap();
        let shared = Arc::new(Shared::new(Arc::new(TestProtocol::default()), limits));
        let cancel = CancellationToken::new();
        let (task, _client) = serve_unread(&shared, &cancel, b"refuse big\n").await;

        tokio::time::sleep(wait - Duration::from_secs(1)).await;
        assert!(
            !task.is_finished(),
            "still sending a second before the timeout"
        );
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("the refusal's send timed out and the connection closed")
            .unwrap();
        assert_eq!(shared.pending.available_permits(), limits.pending);
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_ends_a_refusal_the_client_never_reads() {
        let shared = Arc::new(Shared::new(Arc::new(TestProtocol::default()), TEST_LIMITS));
        let cancel = CancellationToken::new();
        let (task, _client) = serve_unread(&shared, &cancel, b"refuse big\n").await;

        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(
            !task.is_finished(),
            "with no send timeout, the refusal waits"
        );
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("the shutdown ended the waiting send")
            .unwrap();
        assert_eq!(shared.pending.available_permits(), TEST_LIMITS.pending);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_ack_gives_back_its_open_slot() {
        let limits = ServerLimits {
            open_total: Some(1),
            open_per_peer: Some(1),
            ..TEST_LIMITS
        };
        let shared = Arc::new(Shared::new(Arc::new(TestProtocol::default()), limits));
        let cancel = CancellationToken::new();
        let (mut client, server) = tokio::io::duplex(256);
        client.write_all(b"hello a\n").await.unwrap();
        drop(client);
        tokio::spawn(serve_connection(
            server,
            Arc::clone(&shared),
            cancel.clone(),
        ))
        .await
        .unwrap();

        assert_eq!(shared.open.total(), 0, "the failed ack gave its slot back");
        assert_eq!(shared.pending.available_permits(), limits.pending);
        let _again = hello_duplex(&shared, &cancel, "a").await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_ends_an_ack_the_client_never_reads() {
        let shared = Arc::new(Shared::new(Arc::new(TestProtocol::default()), TEST_LIMITS));
        let cancel = CancellationToken::new();
        // A one-byte pipe holds the first byte of `ack\n`, so the rest waits.
        let (mut client, server) = tokio::io::duplex(1);
        let task = tokio::spawn(serve_connection(
            server,
            Arc::clone(&shared),
            cancel.clone(),
        ));
        client.write_all(b"hello a\n").await.unwrap();

        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!task.is_finished(), "with no send timeout, the ack waits");
        assert_eq!(shared.open.total(), 1, "the ack holds an open slot");
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("the shutdown ended the waiting ack")
            .unwrap();
        assert_eq!(shared.open.total(), 0);
        assert_eq!(shared.pending.available_permits(), TEST_LIMITS.pending);
    }

    /// Fails its first `errors` calls, then waits for good. Records when each
    /// call came.
    struct FailingAcceptor {
        calls: Arc<std::sync::Mutex<Vec<tokio::time::Instant>>>,
        errors: usize,
    }

    impl Acceptor for FailingAcceptor {
        type Stream = tokio::io::DuplexStream;

        async fn next_conn(&mut self) -> std::io::Result<Self::Stream> {
            let calls = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(tokio::time::Instant::now());
                calls.len()
            };
            if calls > self.errors {
                std::future::pending::<()>().await;
            }
            tokio::task::yield_now().await;
            Err(std::io::Error::other("out of file descriptors"))
        }
    }

    fn failing_accept_loop(
        errors: usize,
        cancel: &CancellationToken,
    ) -> (
        JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<tokio::time::Instant>>>,
    ) {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let acceptor = FailingAcceptor {
            calls: Arc::clone(&calls),
            errors,
        };
        let shared = Arc::new(Shared::new(Arc::new(TestProtocol::default()), TEST_LIMITS));
        let task = tokio::spawn(IpcServer::accept_loop(acceptor, shared, cancel.clone()));
        (task, calls)
    }

    #[tokio::test(start_paused = true)]
    async fn an_accept_error_waits_before_the_next_accept() {
        let cancel = CancellationToken::new();
        let (task, calls) = failing_accept_loop(1_000, &cancel);

        tokio::time::sleep(Duration::from_secs(1)).await;
        let calls = calls.lock().unwrap().clone();
        assert!(
            (10..=12).contains(&calls.len()),
            "about ten accepts in a second, got {}",
            calls.len()
        );
        assert!(
            calls
                .windows(2)
                .all(|pair| pair[1] - pair[0] >= ACCEPT_RETRY)
        );
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_ends_the_wait_after_an_accept_error() {
        let cancel = CancellationToken::new();
        let (task, calls) = failing_accept_loop(1_000, &cancel);

        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "waiting after the first error"
        );
        cancel.cancel();
        tokio::time::timeout(Duration::from_millis(1), task)
            .await
            .expect("the shutdown ended the wait")
            .unwrap();
    }

    #[test]
    fn the_app_protocol_has_no_peer_closer() {
        let protocol = AppProtocol {
            handler: MockHandler,
            authenticator: Arc::new(FixedSecret("s".into())),
            bad_request_log: LogLimiter::new(),
        };
        assert!(protocol.peer_closer(&()).is_none());
    }

    #[test]
    fn a_bad_request_line_holds_no_request_text() {
        let err =
            serde_json::from_str::<Request>(r#"{"type":"words_from_the_request"}"#).unwrap_err();
        assert!(
            err.to_string().contains("words_from_the_request"),
            "serde's own message quotes the request: {err}"
        );
        let line = bad_request_line(&err);
        assert!(!line.contains("words_from_the_request"), "{line}");
        assert_eq!(line, "ipc.sock request not understood: Data");
    }

    #[test]
    fn a_bad_assistant_request_line_holds_no_value() {
        let name_as_id = r#"{"type":"assistant_renew","id":"Secret Helper"}"#;
        let number_as_name = r#"{"type":"assistant_add","name":123456,"limits":{"max_age_days":null,"screen":true,"audio":true,"allow_locked":false}}"#;
        for (text, quoted) in [(name_as_id, "Secret Helper"), (number_as_name, "123456")] {
            let err = serde_json::from_str::<Request>(text).unwrap_err();
            assert!(
                err.to_string().contains(quoted),
                "serde quotes the value: {err}"
            );
            assert_eq!(
                bad_request_line(&err),
                "ipc.sock request not understood: Data",
                "{text}"
            );
        }
        let cut_off = r#"{"type":"assistant_add","name":"#;
        let err = serde_json::from_str::<Request>(cut_off).unwrap_err();
        assert_eq!(
            bad_request_line(&err),
            "ipc.sock request not understood: Eof"
        );
    }

    /// Every record logged in this test binary after the logger is installed,
    /// with the thread that logged it. Other tests log here too.
    struct CapturedLog(std::sync::Mutex<Vec<(std::thread::ThreadId, String)>>);

    impl log::Log for CapturedLog {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }

        fn log(&self, record: &log::Record) {
            let entry = (std::thread::current().id(), record.args().to_string());
            self.0.lock().unwrap_or_else(|e| e.into_inner()).push(entry);
        }

        fn flush(&self) {}
    }

    static CAPTURED: CapturedLog = CapturedLog(std::sync::Mutex::new(Vec::new()));

    /// Installs `CAPTURED` as the logger, once per test binary.
    fn captured_log() -> &'static std::sync::Mutex<Vec<(std::thread::ThreadId, String)>> {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            log::set_logger(&CAPTURED).expect("no other logger in this test binary");
            log::set_max_level(log::LevelFilter::Trace);
        });
        &CAPTURED.0
    }

    #[test]
    fn a_wrongly_typed_name_is_logged_without_its_value() {
        let records = captured_log();
        let protocol = AppProtocol {
            handler: MockHandler,
            authenticator: Arc::new(FixedSecret("s".into())),
            bad_request_log: LogLimiter::new(),
        };
        let marker = "Marker-7f3a Helper";
        let line = format!(r#"{{"type":"assistant_renew","id":"{marker}"}}"#);

        let reply: serde_json::Value =
            serde_json::from_slice(&protocol.reply(line.as_bytes())).unwrap();

        assert_eq!(reply["code"], "invalid_request");
        let records = records.lock().unwrap_or_else(|e| e.into_inner());
        let holding: Vec<&String> = records
            .iter()
            .map(|(_, line)| line)
            .filter(|line| line.contains("7f3a"))
            .collect();
        assert!(
            holding.is_empty(),
            "a log line holds the value: {holding:?}"
        );
        let here = std::thread::current().id();
        let ours: Vec<&String> = records
            .iter()
            .filter(|(thread, _)| *thread == here)
            .map(|(_, line)| line)
            .collect();
        assert_eq!(ours, ["ipc.sock request not understood: Data"]);
    }
}
