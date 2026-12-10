//! OCR in a child process the daemon can kill (ADR-023). `run_worker` is the
//! child's side, and `OcrClient` is the daemon's.

use std::fs::File;
use std::io::{BufRead, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::Instant;

use crate::child_process;

/// Starts the daemon binary as the OCR worker.
pub(crate) const WORKER_FLAG: &str = "--ocr-worker";

/// The worker. Each line on stdin is an image path, and each gets one line of
/// JSON back. Exits 0 when stdin closes, even while `extract` is stuck.
/// Returns an exit code only when it can't start or can't reply.
pub(crate) fn run_worker(mut extract: impl FnMut(&Path) -> Result<String, String>) -> u8 {
    let Ok(mut replies) = claim_stdout() else {
        return 1;
    };
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for path in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(path).is_err() {
                break;
            }
        }
        // SAFETY: `_exit` has no preconditions. It skips exit handlers, so a
        // stuck Vision call can't block it.
        unsafe { libc::_exit(0) }
    });
    for path in rx {
        let reply = match extract(Path::new(&path)) {
            Ok(text) => serde_json::json!({ "text": text }),
            Err(error) => serde_json::json!({ "error": error }),
        };
        if replies.write_all(format!("{reply}\n").as_bytes()).is_err() {
            return 1;
        }
    }
    1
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
pub(crate) fn recognize(image: &Path) -> Result<String, String> {
    #[cfg(debug_assertions)]
    if crate::fault_hook::take(crate::fault_hook::HANG_OCR) {
        loop {
            std::thread::park();
        }
    }
    chronicle_ocr::extract_text(image).map_err(|e| e.to_string())
}

/// The limit for each job until a worker's first text reply. The first Vision
/// call after an install took about 27 s (ADR-023).
const FIRST_LIMIT: Duration = Duration::from_secs(300);
/// The limit for each job after that.
const LATER_LIMIT: Duration = Duration::from_secs(60);
const BACKOFF_START: Duration = Duration::from_secs(30);
const BACKOFF_MAX: Duration = Duration::from_secs(600);
const REAP_LIMIT: Duration = Duration::from_secs(5);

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

/// Why a screenshot got no reply. All but `BadPath` and `Launch` end a worker.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OcrFailure {
    #[error("its path can't be sent to the OCR worker")]
    BadPath,
    #[error("the OCR worker didn't launch: {0}")]
    Launch(std::io::Error),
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
        })
    }

    async fn ask(&mut self, path: &str, limit: Duration) -> Result<Reply, OcrFailure> {
        let exchange = async {
            self.stdin.write_all(format!("{path}\n").as_bytes()).await?;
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

    async fn end(mut self) {
        if let Err(e) = self.child.start_kill() {
            log::error!("the OCR worker could not be killed: {e}");
        }
        match tokio::time::timeout(REAP_LIMIT, self.child.wait()).await {
            Ok(Ok(status)) => log::warn!("the OCR worker ended: {status}"),
            Ok(Err(e)) => log::error!("the OCR worker could not be reaped: {e}"),
            Err(_) => {
                log::error!("the OCR worker was still running {REAP_LIMIT:?} after it was killed");
            }
        }
    }
}

/// Makes the worker's command. True asks for one held to utility QoS.
type Program = Box<dyn Fn(bool) -> std::io::Result<Command> + Send>;

/// Owns the OCR worker. Launches one for the first job, and another for the
/// next job after one ends.
pub(crate) struct OcrClient {
    program: Program,
    /// False once holding a worker to utility QoS has failed without ever working.
    hold_down: bool,
    /// True once a worker held to utility QoS has sent any reply.
    hold_down_works: bool,
    first_limit: Duration,
    later_limit: Duration,
    worker: Option<Worker>,
    /// Workers in a row that ended without a text reply.
    barren: u32,
    next_launch: Option<Instant>,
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

    fn with_program(program: Program) -> Self {
        Self {
            program,
            hold_down: true,
            hold_down_works: false,
            first_limit: FIRST_LIMIT,
            later_limit: LATER_LIMIT,
            worker: None,
            barren: 0,
            next_launch: None,
        }
    }

    /// Waits out the back-off. Call before taking each job.
    pub(crate) async fn ready(&mut self) {
        if let Some(at) = self.next_launch {
            tokio::time::sleep_until(at).await;
            self.next_launch = None;
        }
    }

    pub(crate) async fn extract(&mut self, image: &Path) -> Result<Reply, OcrFailure> {
        let path = image
            .to_str()
            .filter(|path| !path.contains('\n'))
            .ok_or(OcrFailure::BadPath)?;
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
        match worker.ask(path, limit).await {
            Ok(reply) => {
                self.hold_down_works |= self.hold_down;
                if matches!(reply, Reply::Text(_)) {
                    worker.has_succeeded = true;
                    self.barren = 0;
                }
                self.worker = Some(worker);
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
                worker.end().await;
                Err(e)
            }
        }
    }

    fn launch(&mut self) -> std::io::Result<Worker> {
        if self.hold_down {
            match (self.program)(true).and_then(Worker::launch) {
                Ok(worker) => return Ok(worker),
                Err(e) if self.hold_down_works => return Err(e),
                Err(e) => {
                    let worker = (self.program)(false).and_then(Worker::launch)?;
                    self.doubt_hold_down(&e);
                    return Ok(worker);
                }
            }
        }
        (self.program)(false).and_then(Worker::launch)
    }

    /// Stops holding workers down, unless that has worked before.
    fn doubt_hold_down(&mut self, why: &dyn std::error::Error) {
        if self.hold_down && !self.hold_down_works {
            log::warn!("OCR workers run at normal priority from now on: {why}");
            self.hold_down = false;
        }
    }

    fn note_barren(&mut self) {
        self.barren = self.barren.saturating_add(1);
        let wait = backoff(self.barren);
        log::warn!("OCR is paused for {wait:?} before the next worker launches");
        self.next_launch = Some(Instant::now() + wait);
    }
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

/// A worker script that answers each path with `saw <path>`, and hangs on any
/// path that contains `hang`.
#[cfg(test)]
pub(crate) const HANGS_ON_HANG: &str = r#"
while read -r path; do
    case "$path" in *hang*) exec sleep 600 ;; esac
    printf '{"text":"saw %s"}\n' "$path"
done"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{RecvTimeoutError, channel};

    const STRAY_CHILD: &str = "CHRONICLE_TEST_STRAY_OUTPUT_CHILD";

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
        writeln!(stdin, "/image").unwrap();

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
        let script = r#"while read -r path; do printf '{"text":"%s"}\n' "$$"; done"#;
        let mut client = scripted(script, LONG, LONG);
        let first = text(client.extract(Path::new("/a")).await);
        let second = text(client.extract(Path::new("/b")).await);
        let third = text(client.extract(Path::new("/c")).await);
        assert_eq!(first, second);
        assert_eq!(first, third);
    }

    #[tokio::test]
    async fn a_hung_worker_is_replaced_at_its_limit() {
        let mut client = scripted(HANGS_ON_HANG, LONG, SHORT);
        assert_eq!(text(client.extract(Path::new("/a")).await), "saw /a");

        let hung = client.extract(Path::new("/hang")).await.unwrap_err();
        assert!(matches!(hung, OcrFailure::Timeout(SHORT)), "{hung:?}");
        assert!(client.worker.is_none());
        assert_eq!(client.barren, 0, "that worker had succeeded");

        client.ready().await;
        assert_eq!(text(client.extract(Path::new("/b")).await), "saw /b");
    }

    #[tokio::test]
    async fn an_error_reply_does_not_shorten_the_next_limit() {
        let script = r#"
read -r path; printf '{"error":"no image"}\n'
read -r path; sleep 1; printf '{"text":"slow"}\n'
read -r path"#;
        let mut client = scripted(script, LONG, Duration::from_millis(100));
        assert_eq!(
            client.extract(Path::new("/a")).await.unwrap(),
            Reply::Error("no image".into())
        );
        assert_eq!(text(client.extract(Path::new("/b")).await), "slow");
    }

    #[tokio::test(start_paused = true)]
    async fn workers_that_never_succeed_back_off_to_10_minutes() {
        let mut client = unlaunchable();
        for want in [30, 60, 120, 240, 480, 600, 600].map(Duration::from_secs) {
            let failure = client.extract(Path::new("/a")).await.unwrap_err();
            assert!(matches!(failure, OcrFailure::Launch(_)), "{failure:?}");
            let start = Instant::now();
            client.ready().await;
            assert_eq!(start.elapsed().as_secs(), want.as_secs());
        }
    }

    #[tokio::test]
    async fn a_worker_that_ends_before_any_text_is_barren() {
        for script in [
            "read -r path",
            r#"read -r path; printf '{"error":"x"}\n'; read -r path"#,
        ] {
            let mut client = scripted(script, LONG, LONG);
            while client.extract(Path::new("/a")).await.is_ok() {}
            assert_eq!(client.barren, 1, "{script}");
            assert!(client.next_launch.is_some(), "{script}");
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
        assert_eq!(text(client.extract(Path::new("/a")).await), "saw /a");
        assert!(!client.hold_down);
        assert_eq!(client.barren, 0);
    }

    #[tokio::test]
    async fn a_held_down_worker_that_ends_at_once_is_replaced_by_a_plain_one() {
        let mut client = held_down_as("/usr/bin/false");
        client.extract(Path::new("/a")).await.unwrap_err();
        assert!(!client.hold_down);
        assert_eq!(text(client.extract(Path::new("/b")).await), "saw /b");
    }

    #[tokio::test]
    async fn a_crash_keeps_workers_held_down_once_one_has_replied() {
        for program in ["/usr/bin/false", "/no/such/taskpolicy"] {
            let mut client = held_down_as(program);
            client.hold_down_works = true;
            client.extract(Path::new("/a")).await.unwrap_err();
            assert!(client.hold_down, "{program}");
            assert_eq!(client.barren, 1, "{program}");
        }
    }

    #[tokio::test]
    async fn any_reply_shows_that_holding_down_works() {
        for reply in [r#"{"text":"x"}"#, r#"{"error":"x"}"#] {
            let script = format!("read -r path; printf '%s\\n' '{reply}'; read -r path");
            let mut client = scripted(&script, LONG, LONG);
            assert!(!client.hold_down_works);
            client.extract(Path::new("/a")).await.unwrap();
            assert!(client.hold_down_works, "{reply}");
        }
    }

    #[tokio::test]
    async fn a_timeout_keeps_workers_held_down() {
        let mut client = scripted(HANGS_ON_HANG, SHORT, LONG);
        let hung = client.extract(Path::new("/hang")).await.unwrap_err();
        assert!(matches!(hung, OcrFailure::Timeout(SHORT)), "{hung:?}");
        assert!(client.hold_down);
    }

    #[tokio::test]
    async fn workers_stay_held_down_when_a_plain_one_cannot_launch_either() {
        let mut client = unlaunchable();
        client.extract(Path::new("/a")).await.unwrap_err();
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
        text(client.extract(Path::new("/a")).await);
        assert_eq!(client.barren, 0);
    }

    #[tokio::test]
    async fn a_worker_that_succeeded_and_exits_is_replaced_with_no_wait() {
        let script = r#"read -r path; printf '{"text":"one"}\n'; read -r path"#;
        let mut client = scripted(script, LONG, LONG);
        text(client.extract(Path::new("/a")).await);
        let failure = client.extract(Path::new("/b")).await.unwrap_err();
        assert!(matches!(failure, OcrFailure::Exited), "{failure:?}");
        assert!(client.next_launch.is_none());
        assert_eq!(text(client.extract(Path::new("/c")).await), "one");
    }

    #[tokio::test]
    async fn a_malformed_reply_is_reported_without_its_contents() {
        let mut client = scripted("read -r path; echo secret; read -r path", LONG, LONG);
        let failure = client.extract(Path::new("/a")).await.unwrap_err();
        assert!(matches!(failure, OcrFailure::Malformed), "{failure:?}");
        assert!(!format!("{failure} {failure:?}").contains("secret"));
        assert!(client.worker.is_none());
    }

    #[tokio::test]
    async fn a_path_that_cannot_be_sent_is_refused_and_keeps_the_worker() {
        use std::os::unix::ffi::OsStrExt;
        let mut client = scripted(HANGS_ON_HANG, LONG, LONG);
        text(client.extract(Path::new("/a")).await);
        for path in [&b"/a\nb"[..], b"/\xff"] {
            let path = Path::new(std::ffi::OsStr::from_bytes(path));
            let failure = client.extract(path).await.unwrap_err();
            assert!(matches!(failure, OcrFailure::BadPath), "{failure:?}");
            assert!(client.worker.is_some(), "{path:?}");
        }
        assert_eq!(client.barren, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_wait_keeps_the_back_off() {
        let mut client = unlaunchable();
        client.extract(Path::new("/a")).await.unwrap_err();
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
}
