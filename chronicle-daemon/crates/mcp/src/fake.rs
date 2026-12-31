//! A stand-in for the daemon's `assist.sock`, built only into tests. It takes
//! one token and answers each request line with the line a test gives.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinHandle;

type Answer = dyn Fn(&Value) -> String + Send + Sync;
type Delay = dyn Fn(&Value) -> Duration + Send + Sync;

pub struct FakeDaemon {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    requests: Arc<Mutex<Vec<Value>>>,
    open_most: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl FakeDaemon {
    /// Serves `token`. Each request gets `answer`'s line after `delay`. An
    /// empty answer closes the connection with no reply.
    pub fn start(
        token: &str,
        delay: Duration,
        answer: impl Fn(&Value) -> String + Send + Sync + 'static,
    ) -> Self {
        Self::start_with_delays(token, move |_| delay, answer)
    }

    /// As [`FakeDaemon::start`], but each request waits as long as `delay`
    /// gives for it.
    pub fn start_with_delays(
        token: &str,
        delay: impl Fn(&Value) -> Duration + Send + Sync + 'static,
        answer: impl Fn(&Value) -> String + Send + Sync + 'static,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("assist.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let open_most = Arc::new(AtomicUsize::new(0));
        let answer: Arc<Answer> = Arc::new(answer);
        let delay: Arc<Delay> = Arc::new(delay);
        let token = token.to_owned();
        let task = {
            let requests = Arc::clone(&requests);
            let open_most = Arc::clone(&open_most);
            let open_now = Arc::new(AtomicUsize::new(0));
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let now = open_now.fetch_add(1, Ordering::SeqCst) + 1;
                    open_most.fetch_max(now, Ordering::SeqCst);
                    let token = token.clone();
                    let requests = Arc::clone(&requests);
                    let answer = Arc::clone(&answer);
                    let delay = Arc::clone(&delay);
                    let open_now = Arc::clone(&open_now);
                    tokio::spawn(async move {
                        serve(stream, &token, delay.as_ref(), &requests, answer.as_ref()).await;
                        open_now.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            })
        };
        Self {
            _dir: dir,
            socket,
            requests,
            open_most,
            task,
        }
    }

    pub fn socket(&self) -> PathBuf {
        self.socket.clone()
    }

    /// The request lines received, in order.
    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    /// The most connections that were open at once.
    pub fn open_most(&self) -> usize {
        self.open_most.load(Ordering::SeqCst)
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    stream: UnixStream,
    token: &str,
    delay: &Delay,
    requests: &Mutex<Vec<Value>>,
    answer: &Answer,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();
    let Ok(Some(hello)) = lines.next_line().await else {
        return;
    };
    let hello: Value = serde_json::from_str(&hello).unwrap_or_default();
    if hello["type"] != "hello" || hello["token"] != token {
        let line = error_reply("unauthorized") + "\n";
        let _ = write_half.write_all(line.as_bytes()).await;
        return;
    }
    let _ = write_half
        .write_all(b"{\"type\":\"hello\",\"ok\":true}\n")
        .await;
    let Ok(Some(line)) = lines.next_line().await else {
        return;
    };
    let request: Value = serde_json::from_str(&line).unwrap_or_default();
    requests.lock().unwrap().push(request.clone());
    tokio::time::sleep(delay(&request)).await;
    let reply = answer(&request);
    if reply.is_empty() {
        return;
    }
    let _ = write_half.write_all((reply + "\n").as_bytes()).await;
}

/// A read reply line, as the daemon writes it, without its newline.
pub fn read_reply(items: Value, covered: (i64, i64), rest: Value) -> String {
    json!({"type": "read", "ok": true, "data": {
        "items": items,
        "covered": {"from_ms": covered.0, "to_ms": covered.1},
        "rest": rest,
        "not_ready": {"pictures": 0, "sound": 0},
        "sources": "all"}})
    .to_string()
}

/// An error reply line for `code`, as the daemon writes it, without its newline.
pub fn error_reply(code: &str) -> String {
    json!({"type": "error", "ok": false, "code": code, "message": "stub"}).to_string()
}
