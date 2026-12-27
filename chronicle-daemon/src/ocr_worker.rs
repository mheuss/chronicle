//! OCR in a child process the daemon can kill (ADR-023). `run_worker` is the
//! child's side, and `OcrClient` is the daemon's.

use crate::limited_log::LimitedLog;
use std::fs::File;
use std::io::{BufRead, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::Instant;

use crate::child_process;

/// Starts the daemon binary as the OCR worker.
pub(crate) const WORKER_FLAG: &str = "--ocr-worker";

/// The worker. Each stdin frame is a decimal byte count on its own line, then
/// that many image bytes; each frame gets one line of JSON back. Exits 0 when
/// stdin closes, even while `extract` is stuck. Returns an exit code only when
/// it can't start or can't reply.
pub(crate) fn run_worker(mut extract: impl FnMut(&[u8]) -> Result<String, String>) -> u8 {
    // Ctrl-C reaches the whole foreground process group. The daemon ends its
    // workers itself, and a worker that died first would cost its image an
    // attempt.
    // SAFETY: ignoring a signal installs no handler.
    unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
    let Ok(mut replies) = claim_stdout() else {
        return 1;
    };
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        while let Ok(Some(bytes)) = read_frame(&mut stdin) {
            if tx.send(bytes).is_err() {
                break;
            }
        }
        // SAFETY: `_exit` has no preconditions. It skips exit handlers, so a
        // stuck Vision call can't block it.
        unsafe { libc::_exit(0) }
    });
    for bytes in rx {
        let reply = match extract(&bytes) {
            Ok(text) => serde_json::json!({ "text": text }),
            Err(error) => serde_json::json!({ "error": error }),
        };
        if replies.write_all(format!("{reply}\n").as_bytes()).is_err() {
            return 1;
        }
    }
    1
}

/// Reads one frame: a decimal byte count on its own line, then that many bytes.
/// Returns `None` at end of input, on a count that does not parse or exceeds
/// the cap, or on a frame shorter than its count.
fn read_frame(stdin: &mut impl BufRead) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    (&mut *stdin)
        .take(MAX_COUNT_LINE)
        .read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Ok(None);
    }
    let count = match std::str::from_utf8(&line[..line.len() - 1])
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
    {
        Some(n) if n <= MAX_IMAGE_BYTES => n,
        _ => return Ok(None),
    };
    let mut bytes = vec![0u8; count];
    match stdin.read_exact(&mut bytes) {
        Ok(()) => Ok(Some(bytes)),
        Err(_) => Ok(None),
    }
}

/// Moves stdout to a private descriptor and points fd 1 at `/dev/null`, so
/// nothing a framework prints can reach a reply.
fn claim_stdout() -> std::io::Result<File> {
    let replies = std::io::stdout().as_fd().try_clone_to_owned()?;
    let null = File::options().write(true).open("/dev/null")?;
    // SAFETY: both descriptors are open.
    if unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(File::from(replies))
}

/// Reads one image's text, in the worker.
pub(crate) fn recognize(image: &[u8]) -> Result<String, String> {
    #[cfg(debug_assertions)]
    if crate::fault_hook::take(crate::fault_hook::HANG_OCR) {
        loop {
            std::thread::park();
        }
    }
    chronicle_ocr::extract_text_from_bytes(image).map_err(|e| e.to_string())
}

/// The limit for each job until a worker's first text reply. The first Vision
/// call after an install took about 27 s (ADR-023).
const FIRST_LIMIT: Duration = Duration::from_secs(300);
/// The limit for each job after that.
const LATER_LIMIT: Duration = Duration::from_secs(60);
const BACKOFF_START: Duration = Duration::from_secs(30);
const BACKOFF_MAX: Duration = Duration::from_secs(600);
const REAP_LIMIT: Duration = Duration::from_secs(5);
/// The error replies in a row that end a worker (ADR-023).
const MAX_ERRORS: u32 = 3;

/// The largest image the daemon will send, and the worker will read.
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// The largest count line the worker will read before it gives up.
const MAX_COUNT_LINE: u64 = 32;
/// The default limit on reading one screenshot from disk.
const READ_LIMIT: Duration = Duration::from_secs(10);

/// The wait before the next launch, after `barren` workers in a row ended
/// without a text reply.
fn backoff(barren: u32) -> Duration {
    BACKOFF_START
        .saturating_mul(2u32.saturating_pow(barren.saturating_sub(1)))
        .min(BACKOFF_MAX)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reply {
    Text(String),
    Error(String),
}

/// Why a screenshot got no reply. All but `ReadImage` and `Launch` end a worker.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OcrFailure {
    #[error("the OCR worker didn't launch: {0}")]
    Launch(std::io::Error),
    #[error("the screenshot could not be read: {0}")]
    ReadImage(std::io::Error),
    #[error("the OCR worker gave no reply in {0:?}, so it was killed")]
    Timeout(Duration),
    #[error("the OCR worker's pipe failed, so it was killed: {0}")]
    Pipe(std::io::Error),
    #[error("the OCR worker exited")]
    Exited,
    #[error("the OCR worker sent a malformed reply, so it was killed")]
    Malformed,
}

fn parse_reply(line: &str) -> Option<Reply> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    match (value.get("text"), value.get("error")) {
        (Some(text), None) => Some(Reply::Text(text.as_str()?.to_owned())),
        (None, Some(error)) => Some(Reply::Error(error.as_str()?.to_owned())),
        _ => None,
    }
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    replies: BufReader<ChildStdout>,
    /// True once it has sent a text reply.
    has_succeeded: bool,
    /// Error replies since its last text reply.
    errors: u32,
}

impl Worker {
    fn launch(mut command: Command) -> std::io::Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = child_process::spawn_tokio(&mut command)?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        Ok(Self {
            child,
            stdin,
            replies: BufReader::new(stdout),
            has_succeeded: false,
            errors: 0,
        })
    }

    async fn ask(&mut self, bytes: &[u8], limit: Duration) -> Result<Reply, OcrFailure> {
        let exchange = async {
            self.stdin
                .write_all(format!("{}\n", bytes.len()).as_bytes())
                .await?;
            self.stdin.write_all(bytes).await?;
            self.stdin.flush().await?;
            let mut line = String::new();
            self.replies.read_line(&mut line).await?;
            Ok(line)
        };
        let line = tokio::time::timeout(limit, exchange)
            .await
            .map_err(|_| OcrFailure::Timeout(limit))?
            .map_err(OcrFailure::Pipe)?;
        if !line.ends_with('\n') {
            return Err(OcrFailure::Exited);
        }
        parse_reply(&line).ok_or(OcrFailure::Malformed)
    }

    async fn kill(self) -> (log::Level, String) {
        kill(self.child).await
    }

    /// Closes the worker's stdin, which makes it exit. Kills it if it is still
    /// running after `REAP_LIMIT`.
    #[expect(
        clippy::disallowed_macros,
        reason = "once per planned worker end: a backfill pass, a power pause or a test"
    )]
    async fn close(self) {
        let Self {
            mut child, stdin, ..
        } = self;
        drop(stdin);
        match tokio::time::timeout(REAP_LIMIT, child.wait()).await {
            Ok(Ok(status)) if status.success() => log::debug!("the OCR worker exited"),
            Ok(Ok(status)) => log::warn!("the OCR worker ended: {status}"),
            Ok(Err(e)) => log::error!("the OCR worker could not be reaped: {e}"),
            Err(_) => {
                let (level, how) = kill(child).await;
                log::log!(
                    level,
                    "the OCR worker was still running {REAP_LIMIT:?} after end of file, \
                     so it was killed; it {how}"
                );
            }
        }
    }
}

/// Kills the worker and waits for it. Returns how it ended, for the caller to
/// log, and the level that fits: error when the kill or the reap failed.
async fn kill(mut child: Child) -> (log::Level, String) {
    let not_killed = child.start_kill().err();
    let (level, end) = match tokio::time::timeout(REAP_LIMIT, child.wait()).await {
        Ok(Ok(status)) => (log::Level::Warn, format!("ended: {status}")),
        Ok(Err(e)) => (log::Level::Error, format!("could not be reaped: {e}")),
        Err(_) => (
            log::Level::Error,
            format!("was still running {REAP_LIMIT:?} after it was killed"),
        ),
    };
    match not_killed {
        Some(e) => (
            log::Level::Error,
            format!("could not be killed ({e}), and {end}"),
        ),
        None => (level, end),
    }
}

/// Makes the worker's command. True asks for one held to utility QoS.
type Program = Box<dyn Fn(bool) -> std::io::Result<Command> + Send>;

/// Owns the OCR worker. Launches one for the first job, and another for the
/// next job after one ends.
pub(crate) struct OcrClient {
    program: Program,
    /// False once the daemon has given up on holding workers to utility QoS.
    hold_down: bool,
    /// Rules out workers at normal priority. True once a worker held to utility
    /// QoS has sent any reply, and always for the backfill.
    never_plain: bool,
    first_limit: Duration,
    later_limit: Duration,
    worker: Option<Worker>,
    /// Workers in a row that ended without a text reply.
    barren: u32,
    next_launch: Option<Instant>,
    /// True in production: the file read runs on a plain thread under a limit.
    read_on_thread: bool,
    read_limit: Duration,
    /// Held by the one in-flight read thread; a stuck read keeps it, so a
    /// persistent stall leaks one thread, not one per screenshot.
    read_slot: Arc<AtomicBool>,
    /// Limits the line for a worker that ended badly (ADR-029). A worker that
    /// once answered is relaunched with no back-off, so its ends can repeat
    /// at the job rate.
    ended_log: LimitedLog,
}

impl OcrClient {
    pub(crate) fn new() -> Self {
        Self::with_program(Box::new(|hold_down| {
            let exe = std::env::current_exe()?;
            let mut command = if hold_down {
                // taskpolicy becomes the worker, so it keeps the pid and pipes.
                let mut command = Command::new("/usr/sbin/taskpolicy");
                command.args(["-c", "utility"]).arg(exe);
                command
            } else {
                Command::new(exe)
            };
            command.arg(WORKER_FLAG);
            Ok(command)
        }))
    }

    /// A client that would rather fail than run a worker at normal priority.
    pub(crate) fn always_held_down() -> Self {
        Self {
            never_plain: true,
            ..Self::new()
        }
    }

    #[cfg(test)]
    pub(crate) fn is_never_plain(&self) -> bool {
        self.never_plain
    }

    fn with_program(program: Program) -> Self {
        Self {
            program,
            hold_down: true,
            never_plain: false,
            first_limit: FIRST_LIMIT,
            later_limit: LATER_LIMIT,
            worker: None,
            barren: 0,
            next_launch: None,
            read_on_thread: true,
            read_limit: READ_LIMIT,
            read_slot: Arc::new(AtomicBool::new(false)),
            ended_log: LimitedLog::new(module_path!()),
        }
    }

    /// Waits out the back-off. Call before taking each job.
    pub(crate) async fn ready(&mut self) {
        if let Some(at) = self.next_launch {
            tokio::time::sleep_until(at).await;
            self.next_launch = None;
        }
    }

    /// Ends the worker, if there is one. The next job launches another.
    pub(crate) async fn end(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.close().await;
        }
    }

    pub(crate) async fn extract(&mut self, image: &Path) -> Result<Reply, OcrFailure> {
        let bytes = read_image(
            image,
            self.read_on_thread,
            self.read_limit,
            self.read_slot.clone(),
        )
        .await?;
        let mut worker = match self.worker.take() {
            Some(worker) => worker,
            None => match self.launch() {
                Ok(worker) => worker,
                Err(e) => {
                    self.note_barren();
                    return Err(OcrFailure::Launch(e));
                }
            },
        };
        let limit = if worker.has_succeeded {
            self.later_limit
        } else {
            self.first_limit
        };
        match worker.ask(&bytes, limit).await {
            Ok(reply) => {
                self.never_plain |= self.hold_down;
                match reply {
                    Reply::Text(_) => {
                        worker.has_succeeded = true;
                        worker.errors = 0;
                        self.barren = 0;
                        self.ended_log
                            .recovered(format_args!("OCR workers answer again"));
                    }
                    Reply::Error(_) => worker.errors += 1,
                }
                if worker.errors < MAX_ERRORS {
                    self.worker = Some(worker);
                    return Ok(reply);
                }
                if !worker.has_succeeded {
                    self.note_barren();
                }
                let (level, how) = worker.kill().await;
                self.ended_log.failed(
                    level,
                    format_args!(
                        "the OCR worker answered {MAX_ERRORS} images in a row with errors \
                         and was replaced; it {how}"
                    ),
                );
                Ok(reply)
            }
            Err(e) => {
                if !worker.has_succeeded {
                    self.note_barren();
                }
                let ended = matches!(e, OcrFailure::Exited | OcrFailure::Pipe(_));
                if ended {
                    self.doubt_hold_down(&e);
                }
                let (level, how) = worker.kill().await;
                self.ended_log.failed(
                    level,
                    format_args!("the OCR worker was stopped after a failed job; it {how}"),
                );
                Err(e)
            }
        }
    }

    fn launch(&mut self) -> std::io::Result<Worker> {
        if self.hold_down {
            match (self.program)(true).and_then(Worker::launch) {
                Ok(worker) => return Ok(worker),
                Err(e) if self.never_plain => return Err(e),
                Err(e) => {
                    let worker = (self.program)(false).and_then(Worker::launch)?;
                    self.doubt_hold_down(&e);
                    return Ok(worker);
                }
            }
        }
        (self.program)(false).and_then(Worker::launch)
    }

    /// Stops holding workers down, unless `never_plain` rules that out.
    fn doubt_hold_down(&mut self, why: &dyn std::error::Error) {
        if self.hold_down && !self.never_plain {
            #[expect(
                clippy::disallowed_macros,
                reason = "once per client: it turns the hold-down off"
            )]
            {
                log::warn!("live OCR workers run at normal priority from now on: {why}");
            }
            self.hold_down = false;
        }
    }

    fn note_barren(&mut self) {
        self.barren = self.barren.saturating_add(1);
        let wait = backoff(self.barren);
        #[expect(
            clippy::disallowed_macros,
            reason = "one per barren worker end or failed launch, paced by the back-off it sets"
        )]
        {
            log::warn!("OCR is paused for {wait:?} before the next worker launches");
        }
        self.next_launch = Some(Instant::now() + wait);
    }

    /// Reads the file synchronously, so a paused-clock test sees no read timer.
    #[cfg(test)]
    pub(crate) fn read_in_process(mut self) -> Self {
        self.read_on_thread = false;
        self
    }
}

/// Reads the screenshot. The fields come in by value so the future borrows no
/// `&self` across the await, which would make `ocr_loop` not `Send`.
async fn read_image(
    image: &Path,
    read_on_thread: bool,
    read_limit: Duration,
    read_slot: Arc<AtomicBool>,
) -> Result<Vec<u8>, OcrFailure> {
    if !read_on_thread {
        return read_capped(image, MAX_IMAGE_BYTES).map_err(OcrFailure::ReadImage);
    }
    // One read thread at a time. A stuck read holds the slot until the thread
    // ends, so a persistent stall leaks one thread rather than one per
    // screenshot. The timeout below never frees the slot; only the thread does.
    if read_slot
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return Err(OcrFailure::ReadImage(std::io::Error::other(
            "a previous screenshot read is still in progress",
        )));
    }
    let path = image.to_owned();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let thread_slot = Arc::clone(&read_slot);
    // A plain thread, not spawn_blocking: the runtime waits for its blocking
    // pool when it drops, so a stuck read would delay shutdown. Builder::spawn
    // turns a spawn failure into a read failure instead of a panic.
    let spawned = std::thread::Builder::new().spawn(move || {
        // catch_unwind so a panic in the read still reaches the store below and
        // frees the slot, instead of stranding it. read_capped shares no state
        // across the boundary, so AssertUnwindSafe is sound.
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            read_capped(&path, MAX_IMAGE_BYTES)
        })) {
            Ok(result) => result,
            Err(_) => Err(std::io::Error::other("the screenshot read panicked")),
        };
        thread_slot.store(false, Ordering::Release);
        let _ = tx.send(result);
    });
    if let Err(e) = spawned {
        read_slot.store(false, Ordering::Release);
        return Err(OcrFailure::ReadImage(e));
    }
    match tokio::time::timeout(read_limit, rx).await {
        Ok(Ok(Ok(bytes))) => Ok(bytes),
        Ok(Ok(Err(e))) => Err(OcrFailure::ReadImage(e)),
        Ok(Err(_)) => Err(OcrFailure::ReadImage(std::io::Error::other(
            "read thread died",
        ))),
        Err(_) => Err(OcrFailure::ReadImage(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "read timed out",
        ))),
    }
}

/// Reads the file, but no more than `cap` bytes. The cap is on the read, so the
/// file cannot grow between a size check and the read.
fn read_capped(path: &Path, cap: usize) -> std::io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take(cap as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(std::io::Error::other("image over the size cap"));
    }
    Ok(bytes)
}

/// A client whose worker is the shell script `script`.
#[cfg(test)]
pub(crate) fn scripted(script: &str, first_limit: Duration, later_limit: Duration) -> OcrClient {
    let script = script.to_owned();
    OcrClient {
        first_limit,
        later_limit,
        ..OcrClient::with_program(Box::new(move |_| {
            let mut command = Command::new("/bin/sh");
            command.arg("-c").arg(&script);
            Ok(command)
        }))
    }
}

/// A client whose worker never launches.
#[cfg(test)]
pub(crate) fn unlaunchable() -> OcrClient {
    OcrClient::with_program(Box::new(|_| Err(std::io::Error::other("gone"))))
}

/// A worker script that answers each frame with `saw <bytes>`, and hangs on any
/// frame whose bytes contain `hang`.
#[cfg(test)]
pub(crate) const HANGS_ON_HANG: &str = r#"
while read -r len; do
    data=$(dd bs=1 count="$len" 2>/dev/null)
    case "$data" in *hang*) exec sleep 600 ;; esac
    printf '{"text":"saw %s"}\n' "$data"
done"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{RecvTimeoutError, channel};

    const STRAY_CHILD: &str = "CHRONICLE_TEST_STRAY_OUTPUT_CHILD";

    /// Writes `contents` to a temp file and returns the handle and its path.
    /// Keep the handle in scope: dropping it deletes the file.
    fn temp_image(contents: &[u8]) -> (tempfile::NamedTempFile, std::path::PathBuf) {
        use std::io::Write;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(contents).unwrap();
        f.flush().unwrap();
        let path = f.path().to_owned();
        (f, path)
    }

    /// The worker that `stray_output_never_reaches_a_reply` launches. It does
    /// nothing in a normal run.
    #[test]
    fn noisy_worker_child() {
        if std::env::var_os(STRAY_CHILD).is_none() {
            return;
        }
        run_worker(|_| {
            let stray = b"stray\n";
            // SAFETY: `stray` is valid for its length.
            unsafe { libc::write(libc::STDOUT_FILENO, stray.as_ptr().cast(), stray.len()) };
            Ok("text".into())
        });
    }

    #[test]
    fn stray_output_never_reaches_a_reply() {
        let mut child = child_process::spawn(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "ocr_worker::tests::noisy_worker_child"])
                .arg("--nocapture")
                .env(STRAY_CHILD, "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )
        .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "5").unwrap();
        stdin.write_all(b"image").unwrap();

        let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        // The test harness prints its own lines before the worker starts.
        let limit = Duration::from_secs(30);
        let mut output = String::new();
        while !output.ends_with(r#"{"text":"text"}"#) {
            match lines.recv_timeout(limit) {
                Ok(line) => output += &line,
                Err(e) => {
                    let _ = child.kill();
                    panic!("no reply ({e}): {output}");
                }
            }
        }
        drop(stdin);
        let end = lines.recv_timeout(limit);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(end, Err(RecvTimeoutError::Disconnected), "it must exit");
        assert!(!output.contains("stray"), "{output}");
    }

    const LONG: Duration = Duration::from_secs(30);
    const SHORT: Duration = Duration::from_millis(500);

    fn text(reply: Result<Reply, OcrFailure>) -> String {
        match reply {
            Ok(Reply::Text(text)) => text,
            other => panic!("expected a text reply, got {other:?}"),
        }
    }

    #[test]
    fn the_back_off_doubles_from_30s_to_10_minutes() {
        let waits: Vec<u64> = (1..=7).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(waits, [30, 60, 120, 240, 480, 600, 600]);
        assert_eq!(backoff(u32::MAX), BACKOFF_MAX);
    }

    #[test]
    fn parse_reply_accepts_only_a_text_or_an_error() {
        assert_eq!(
            parse_reply(r#"{"text":"a\nb"}"#),
            Some(Reply::Text("a\nb".into()))
        );
        assert_eq!(
            parse_reply(r#"{"error":"no"}"#),
            Some(Reply::Error("no".into()))
        );
        for line in [
            "",
            "plain",
            "[]",
            "{}",
            r#"{"text":1}"#,
            r#"{"error":null}"#,
            r#"{"text":"a","error":"b"}"#,
        ] {
            assert_eq!(parse_reply(line), None, "{line:?}");
        }
    }

    #[tokio::test]
    async fn one_worker_answers_many_images() {
        let script = r#"while read -r len; do dd bs=1 count="$len" >/dev/null 2>&1; printf '{"text":"%s"}\n' "$$"; done"#;
        let mut client = scripted(script, LONG, LONG);
        let (_keep, p) = temp_image(b"x");
        let first = text(client.extract(&p).await);
        let second = text(client.extract(&p).await);
        let third = text(client.extract(&p).await);
        assert_eq!(first, second);
        assert_eq!(first, third);
    }

    #[tokio::test]
    async fn a_hung_worker_is_replaced_at_its_limit() {
        let mut client = scripted(HANGS_ON_HANG, LONG, SHORT);
        let (_a, a) = temp_image(b"a");
        let (_hang, hang) = temp_image(b"hang");
        let (_b, b) = temp_image(b"b");
        assert_eq!(text(client.extract(&a).await), "saw a");

        let started = std::time::Instant::now();
        let hung = client.extract(&hang).await.unwrap_err();
        assert!(started.elapsed() < REAP_LIMIT, "it is killed at once");
        assert!(matches!(hung, OcrFailure::Timeout(SHORT)), "{hung:?}");
        assert!(client.worker.is_none());
        assert_eq!(client.barren, 0, "that worker had succeeded");

        client.ready().await;
        assert_eq!(text(client.extract(&b).await), "saw b");
    }

    #[tokio::test]
    async fn an_error_reply_does_not_shorten_the_next_limit() {
        let script = r#"
read -r len; dd bs=1 count="$len" >/dev/null 2>&1; printf '{"error":"no image"}\n'
read -r len; dd bs=1 count="$len" >/dev/null 2>&1; sleep 1; printf '{"text":"slow"}\n'
read -r len; dd bs=1 count="$len" >/dev/null 2>&1"#;
        let mut client = scripted(script, LONG, Duration::from_millis(100));
        let (_keep, p) = temp_image(b"x");
        assert_eq!(
            client.extract(&p).await.unwrap(),
            Reply::Error("no image".into())
        );
        assert_eq!(text(client.extract(&p).await), "slow");
    }

    #[tokio::test(start_paused = true)]
    async fn workers_that_never_succeed_back_off_to_10_minutes() {
        let mut client = unlaunchable().read_in_process();
        let (_keep, p) = temp_image(b"x");
        for want in [30, 60, 120, 240, 480, 600, 600].map(Duration::from_secs) {
            let failure = client.extract(&p).await.unwrap_err();
            assert!(matches!(failure, OcrFailure::Launch(_)), "{failure:?}");
            let start = Instant::now();
            client.ready().await;
            assert_eq!(start.elapsed().as_secs(), want.as_secs());
        }
    }

    #[tokio::test]
    async fn a_worker_that_ends_before_any_text_is_barren() {
        for script in [
            "read -r len; dd bs=1 count=\"$len\" >/dev/null 2>&1",
            r#"read -r len; dd bs=1 count="$len" >/dev/null 2>&1; printf '{"error":"x"}\n'; read -r len; dd bs=1 count="$len" >/dev/null 2>&1"#,
        ] {
            let mut client = scripted(script, LONG, LONG);
            let (_keep, p) = temp_image(b"x");
            while client.extract(&p).await.is_ok() {}
            assert_eq!(client.barren, 1, "{script}");
            assert!(client.next_launch.is_some(), "{script}");
        }
    }

    /// Answers with the worker's pid, with an error for an image holding `bad`,
    /// or with empty text for an empty image.
    const ERRS_ON_BAD: &str = r#"
while read -r len; do
    data=$(dd bs=1 count="$len" 2>/dev/null)
    case "$data" in
        *bad*) printf '{"error":"x"}\n' ;;
        "") printf '{"text":""}\n' ;;
        *) printf '{"text":"%s"}\n' "$$" ;;
    esac
done"#;

    #[tokio::test]
    async fn a_worker_that_returns_only_errors_is_replaced() {
        let mut client = scripted(ERRS_ON_BAD, LONG, LONG);
        let (_bad, bad) = temp_image(b"bad");
        let (_good, good) = temp_image(b"good");
        let first = text(client.extract(&good).await);
        for left in [true, true, false] {
            let reply = client.extract(&bad).await.unwrap();
            assert_eq!(reply, Reply::Error("x".into()));
            assert_eq!(client.worker.is_some(), left);
        }
        assert!(client.next_launch.is_none(), "that worker had succeeded");
        assert_ne!(text(client.extract(&good).await), first);
    }

    #[tokio::test]
    async fn a_text_reply_resets_the_error_count() {
        let mut client = scripted(ERRS_ON_BAD, LONG, LONG);
        let (_bad, bad) = temp_image(b"bad");
        let (_good, good) = temp_image(b"good");
        let (_blank, blank) = temp_image(b"");
        let first = text(client.extract(&good).await);
        for (errors, image, want) in [
            (1, &good, first.as_str()),
            (2, &good, &first),
            (2, &blank, ""),
            (2, &good, &first),
        ] {
            for _ in 0..errors {
                client.extract(&bad).await.unwrap();
            }
            assert_eq!(text(client.extract(image).await), want);
        }
    }

    #[tokio::test]
    async fn workers_that_return_only_errors_back_off() {
        let mut client = scripted(ERRS_ON_BAD, LONG, LONG);
        let (_bad, bad) = temp_image(b"bad");
        for barren in 1..=3 {
            for _ in 0..3 {
                assert!(client.next_launch.is_none());
                client.extract(&bad).await.unwrap();
            }
            assert_eq!(client.barren, barren);
            let wait = client.next_launch.take().unwrap() - Instant::now();
            assert!(wait > backoff(barren) - LONG / 2, "{wait:?}");
            assert!(wait <= backoff(barren), "{wait:?}");
        }
    }

    fn held_down_as(program: &'static str) -> OcrClient {
        OcrClient::with_program(Box::new(move |hold_down| {
            let mut command = Command::new(if hold_down { program } else { "/bin/sh" });
            command.arg("-c").arg(HANGS_ON_HANG);
            Ok(command)
        }))
    }

    #[tokio::test]
    async fn a_worker_starts_when_it_cannot_be_held_down() {
        let mut client = held_down_as("/no/such/taskpolicy");
        let (_keep, p) = temp_image(b"a");
        assert_eq!(text(client.extract(&p).await), "saw a");
        assert!(!client.hold_down);
        assert_eq!(client.barren, 0);
    }

    #[tokio::test]
    async fn a_held_down_worker_that_ends_at_once_is_replaced_by_a_plain_one() {
        let mut client = held_down_as("/usr/bin/false");
        let (_a, a) = temp_image(b"a");
        let (_b, b) = temp_image(b"b");
        client.extract(&a).await.unwrap_err();
        assert!(!client.hold_down);
        assert_eq!(text(client.extract(&b).await), "saw b");
    }

    #[tokio::test]
    async fn a_crash_keeps_workers_held_down_once_one_has_replied() {
        for program in ["/usr/bin/false", "/no/such/taskpolicy"] {
            let mut client = held_down_as(program);
            client.never_plain = true;
            let (_keep, p) = temp_image(b"a");
            client.extract(&p).await.unwrap_err();
            assert!(client.hold_down, "{program}");
            assert_eq!(client.barren, 1, "{program}");
        }
    }

    #[tokio::test]
    async fn an_always_held_down_client_never_starts_a_plain_worker() {
        for program in ["/usr/bin/false", "/no/such/taskpolicy"] {
            let mut client = OcrClient {
                program: held_down_as(program).program,
                ..OcrClient::always_held_down()
            };
            let (_keep, p) = temp_image(b"a");
            for _ in 0..2 {
                client.extract(&p).await.unwrap_err();
                assert!(client.hold_down, "{program}");
            }
        }
    }

    #[tokio::test]
    async fn any_reply_shows_that_holding_down_works() {
        for reply in [r#"{"text":"x"}"#, r#"{"error":"x"}"#] {
            let script = format!(
                "read -r len; dd bs=1 count=\"$len\" >/dev/null 2>&1; printf '%s\\n' '{reply}'; read -r len; dd bs=1 count=\"$len\" >/dev/null 2>&1"
            );
            let mut client = scripted(&script, LONG, LONG);
            let (_keep, p) = temp_image(b"x");
            assert!(!client.never_plain);
            client.extract(&p).await.unwrap();
            assert!(client.never_plain, "{reply}");
        }
    }

    #[tokio::test]
    async fn a_timeout_keeps_workers_held_down() {
        let mut client = scripted(HANGS_ON_HANG, SHORT, LONG);
        let (_keep, hang) = temp_image(b"hang");
        let hung = client.extract(&hang).await.unwrap_err();
        assert!(matches!(hung, OcrFailure::Timeout(SHORT)), "{hung:?}");
        assert!(client.hold_down);
    }

    #[tokio::test]
    async fn workers_stay_held_down_when_a_plain_one_cannot_launch_either() {
        let mut client = unlaunchable();
        let (_keep, p) = temp_image(b"x");
        client.extract(&p).await.unwrap_err();
        assert!(client.hold_down);
    }

    #[test]
    fn the_worker_launches_through_taskpolicy() {
        let exe = std::env::current_exe().unwrap();
        let client = OcrClient::new();
        let plain = (client.program)(false).unwrap();
        assert_eq!(plain.as_std().get_program(), exe);
        assert!(plain.as_std().get_args().eq([WORKER_FLAG]));

        let command = (client.program)(true).unwrap();
        let command = command.as_std();
        assert_eq!(command.get_program(), "/usr/sbin/taskpolicy");
        let args: Vec<_> = command.get_args().collect();
        let utility = std::ffi::OsStr::new("utility");
        assert_eq!(
            args,
            [
                "-c".as_ref(),
                utility,
                exe.as_os_str(),
                WORKER_FLAG.as_ref()
            ]
        );
    }

    #[tokio::test]
    async fn a_text_reply_resets_the_back_off() {
        let mut client = scripted(HANGS_ON_HANG, LONG, LONG);
        client.barren = 4;
        let (_keep, p) = temp_image(b"a");
        text(client.extract(&p).await);
        assert_eq!(client.barren, 0);
    }

    #[tokio::test]
    async fn a_worker_replaced_for_errors_logs_once_per_period() {
        let mut client = scripted(ERRS_ON_BAD, LONG, LONG);
        let (_bad, bad) = temp_image(b"bad");
        let (_good, good) = temp_image(b"good");
        let log = crate::test_log::start();
        for _ in 0..10 {
            text(client.extract(&good).await);
            for _ in 0..MAX_ERRORS {
                client.extract(&bad).await.unwrap();
            }
        }
        let lines = log.take();
        let replaced = crate::test_log::matching(&lines, log::Level::Warn, "the OCR worker");
        assert_eq!(replaced.len(), 1, "{lines:#?}");
        assert_eq!(
            replaced[0].text,
            "the OCR worker answered 3 images in a row with errors and was replaced; \
             it ended: signal: 9 (SIGKILL)"
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test]
    async fn a_planned_end_is_no_failure_and_an_error_reply_is_no_recovery() {
        let mut client = scripted(ERRS_ON_BAD, LONG, LONG);
        let (_bad, bad) = temp_image(b"bad");
        let (_good, good) = temp_image(b"good");
        let log = crate::test_log::start();
        for _ in 0..3 {
            text(client.extract(&good).await);
            client.end().await;
        }
        let planned = log.take();
        assert!(
            crate::test_log::matching(&planned, log::Level::Warn, "the OCR worker").is_empty(),
            "{planned:#?}"
        );
        text(client.extract(&good).await);
        for _ in 0..MAX_ERRORS {
            client.extract(&bad).await.unwrap();
        }
        client.extract(&bad).await.unwrap();
        let after_error = log.take();
        assert!(
            crate::test_log::matching(&after_error, log::Level::Info, "OCR workers answer")
                .is_empty(),
            "{after_error:#?}"
        );
        text(client.extract(&good).await);
        let lines = log.take();
        let answered = crate::test_log::matching(&lines, log::Level::Info, "OCR workers answer");
        assert_eq!(answered.len(), 1, "{lines:#?}");
        assert_eq!(
            answered[0].text,
            "OCR workers answer again after 1 failures"
        );
    }

    #[tokio::test]
    async fn a_worker_that_keeps_ending_logs_once_per_period() {
        let script = r#"read -r len; dd bs=1 count="$len" >/dev/null 2>&1; printf '{"text":"one"}\n'; read -r len; dd bs=1 count="$len" >/dev/null 2>&1"#;
        let mut client = scripted(script, LONG, LONG);
        let (_keep, p) = temp_image(b"x");
        let log = crate::test_log::start();
        for _ in 0..20 {
            text(client.extract(&p).await);
            assert!(client.extract(&p).await.is_err());
        }
        let lines = log.take();
        let ended = crate::test_log::matching(&lines, log::Level::Warn, "the OCR worker");
        assert_eq!(ended.len(), 1, "{lines:#?}");
        // The worker exits by itself, and the kill can land before or after.
        let prefix = "the OCR worker was stopped after a failed job; it ended: ";
        assert!(
            [
                format!("{prefix}exit status: 0"),
                format!("{prefix}signal: 9 (SIGKILL)")
            ]
            .contains(&ended[0].text),
            "{}",
            ended[0].text
        );
        let answered = crate::test_log::matching(&lines, log::Level::Info, "OCR workers answer");
        assert_eq!(answered.len(), 1, "{lines:#?}");
        assert_eq!(
            answered[0].text,
            "OCR workers answer again after 1 failures"
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test]
    async fn a_worker_that_succeeded_and_exits_is_replaced_with_no_wait() {
        let script = r#"read -r len; dd bs=1 count="$len" >/dev/null 2>&1; printf '{"text":"one"}\n'; read -r len; dd bs=1 count="$len" >/dev/null 2>&1"#;
        let mut client = scripted(script, LONG, LONG);
        let (_keep, p) = temp_image(b"x");
        text(client.extract(&p).await);
        let failure = client.extract(&p).await.unwrap_err();
        assert!(matches!(failure, OcrFailure::Exited), "{failure:?}");
        assert!(client.next_launch.is_none());
        assert_eq!(text(client.extract(&p).await), "one");
    }

    #[tokio::test]
    async fn a_malformed_reply_is_reported_without_its_contents() {
        let mut client = scripted(
            "read -r len; dd bs=1 count=\"$len\" >/dev/null 2>&1; echo secret; read -r len; dd bs=1 count=\"$len\" >/dev/null 2>&1",
            LONG,
            LONG,
        );
        let (_keep, p) = temp_image(b"x");
        let failure = client.extract(&p).await.unwrap_err();
        assert!(matches!(failure, OcrFailure::Malformed), "{failure:?}");
        assert!(!format!("{failure} {failure:?}").contains("secret"));
        assert!(client.worker.is_none());
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_read_is_a_read_failure_and_keeps_the_worker() {
        let (_keep, good) = temp_image(b"image");
        let mut client = scripted(HANGS_ON_HANG, LONG, LONG);
        assert_eq!(text(client.extract(&good).await), "saw image");
        let missing = Path::new("/no/such/file.heif");
        let failure = client.extract(missing).await.unwrap_err();
        // `record_ocr` gives a row up on this kind and no other.
        assert!(
            matches!(&failure, OcrFailure::ReadImage(e) if e.kind() == std::io::ErrorKind::NotFound),
            "{failure:?}"
        );
        assert!(client.worker.is_some(), "the worker is kept");
        assert_eq!(client.barren, 0);
        assert!(!format!("{failure} {failure:?}").contains("/no/such/file"));
    }

    #[tokio::test]
    async fn a_read_failure_spends_no_worker() {
        let mut client = unlaunchable();
        let failure = client
            .extract(Path::new("/no/such/file.heif"))
            .await
            .unwrap_err();
        assert!(matches!(failure, OcrFailure::ReadImage(_)), "{failure:?}");
        assert!(client.worker.is_none());
        assert_eq!(client.barren, 0, "no launch was attempted");
    }

    #[tokio::test]
    async fn an_empty_file_reaches_the_worker() {
        let (_keep, empty) = temp_image(b"");
        let mut client = scripted(HANGS_ON_HANG, LONG, LONG);
        assert_eq!(text(client.extract(&empty).await), "saw ");
    }

    #[test]
    fn read_capped_rejects_a_file_over_the_cap_without_leaking_bytes() {
        let (_keep, f) = temp_image(b"secret");
        let err = read_capped(&f, 2).unwrap_err();
        assert!(
            !err.to_string().contains("secret"),
            "the message holds no bytes"
        );
        assert_eq!(read_capped(&f, 6).unwrap(), b"secret");
    }

    #[test]
    fn read_frame_handles_good_and_bad_frames() {
        fn frame(input: &[u8]) -> Option<Vec<u8>> {
            let mut r = input;
            read_frame(&mut r).unwrap()
        }
        assert_eq!(frame(b"5\nhello"), Some(b"hello".to_vec()));
        assert_eq!(frame(b"0\n"), Some(Vec::new()));
        assert_eq!(frame(b""), None);
        assert_eq!(frame(b"abc\nx"), None);
        assert_eq!(frame(b"10\nshort"), None);
        let over = format!("{}\n", MAX_IMAGE_BYTES + 1);
        assert_eq!(frame(over.as_bytes()), None);
        let no_newline = vec![b'9'; MAX_COUNT_LINE as usize + 4];
        assert_eq!(frame(&no_newline), None);
    }

    #[test]
    fn a_stuck_read_does_not_block_a_runtime_drop() {
        use std::time::Instant;
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c` is a valid C string for its call. A FIFO with no writer
        // makes File::open block, which stands in for a stuck read.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let started = Instant::now();
        {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                let mut client = scripted(HANGS_ON_HANG, LONG, LONG);
                client.read_limit = Duration::from_millis(500);
                let failure = client.extract(&fifo).await.unwrap_err();
                assert!(matches!(failure, OcrFailure::ReadImage(_)), "{failure:?}");
            });
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the drop waited"
        );
    }

    #[tokio::test]
    async fn a_stuck_read_blocks_the_next_then_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c` is a valid C string for its call. A FIFO with no writer
        // makes File::open block, which stands in for a stuck read.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);

        let slot = Arc::new(AtomicBool::new(false));
        let limit = Duration::from_millis(300);

        // The first read blocks on the writerless FIFO and times out, leaving
        // its thread stuck and the slot held.
        let first = read_image(&fifo, true, limit, slot.clone()).await;
        assert!(matches!(first, Err(OcrFailure::ReadImage(_))), "{first:?}");

        // While that thread is stuck, the next read fails at once and starts no
        // thread, so it returns well before the limit.
        let (_keep, good) = temp_image(b"second");
        let before = Instant::now();
        let second = read_image(&good, true, limit, slot.clone()).await;
        assert!(
            matches!(second, Err(OcrFailure::ReadImage(_))),
            "{second:?}"
        );
        assert!(
            before.elapsed() < limit,
            "the second read waited on a thread"
        );

        // A writer lets the stuck read finish and free the slot, so reads work
        // again.
        std::fs::write(&fifo, b"x").unwrap();
        let mut third = read_image(&good, true, limit, slot.clone()).await;
        for _ in 0..50 {
            if third.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            third = read_image(&good, true, limit, slot.clone()).await;
        }
        assert!(third.is_ok(), "reads did not recover: {third:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_wait_keeps_the_back_off() {
        let mut client = unlaunchable().read_in_process();
        let (_keep, p) = temp_image(b"x");
        client.extract(&p).await.unwrap_err();
        let cut_short = tokio::time::timeout(Duration::from_secs(10), client.ready()).await;
        assert!(cut_short.is_err());
        let start = Instant::now();
        client.ready().await;
        assert_eq!(start.elapsed().as_secs(), 20);
    }

    #[test]
    fn each_failure_names_its_cause() {
        let io = || std::io::Error::other("cause");
        for (failure, cause) in [
            (OcrFailure::Launch(io()), "didn't launch: cause"),
            (OcrFailure::ReadImage(io()), "could not be read: cause"),
            (OcrFailure::Timeout(LATER_LIMIT), "no reply in 60s"),
            (
                OcrFailure::Pipe(io()),
                "pipe failed, so it was killed: cause",
            ),
            (OcrFailure::Exited, "exited"),
            (OcrFailure::Malformed, "malformed reply"),
        ] {
            assert!(failure.to_string().contains(cause), "{failure}");
        }
    }

    #[tokio::test]
    async fn end_lets_a_worker_exit_at_end_of_file() {
        let dir = tempfile::tempdir().unwrap();
        let exited = dir.path().join("exited");
        let script = format!("{HANGS_ON_HANG}\ntouch '{}'", exited.display());
        let mut client = scripted(&script, LONG, LONG);
        let (_keep, p) = temp_image(b"a");
        text(client.extract(&p).await);

        client.end().await;

        assert!(exited.exists(), "it was killed before it could exit");
        assert!(client.worker.is_none());
        assert_eq!(client.barren, 0);
        assert!(client.next_launch.is_none());
        assert_eq!(text(client.extract(&p).await), "saw a");
    }

    #[tokio::test]
    async fn end_kills_a_worker_that_ignores_end_of_file() {
        let script = r#"read -r len; dd bs=1 count="$len" >/dev/null 2>&1; printf '{"text":"%s"}\n' "$$"; exec sleep 600"#;
        let mut client = scripted(script, LONG, LONG);
        let (_keep, p) = temp_image(b"a");
        let pid: i32 = text(client.extract(&p).await).parse().unwrap();

        // It waits out `REAP_LIMIT` first.
        tokio::time::timeout(REAP_LIMIT * 2, client.end())
            .await
            .expect("it was not killed");

        // SAFETY: signal 0 sends nothing.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "it is still running");
    }

    #[tokio::test]
    async fn end_leaves_the_back_off_alone() {
        let mut client = scripted(ERRS_ON_BAD, LONG, LONG);
        client.barren = 2;
        let (_keep, bad) = temp_image(b"bad");
        client.extract(&bad).await.unwrap();

        client.end().await;

        assert_eq!(client.barren, 2);
        assert!(client.next_launch.is_none());
    }

    #[tokio::test]
    async fn end_without_a_worker_does_nothing() {
        let mut client = unlaunchable();
        client.end().await;
        assert!(client.worker.is_none());
    }
}
