//! The `--ocr-worker` contract, checked against the built binary (ADR-023).

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

/// Kills the worker when a test ends, so a failed test leaves none behind.
struct Worker {
    child: Child,
    stdin: Option<ChildStdin>,
    replies: Receiver<String>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[allow(clippy::disallowed_methods, reason = "launches from a test process")]
fn worker(home: &Path) -> Worker {
    let mut child = Command::new(env!("CARGO_BIN_EXE_chronicle-daemon"))
        .arg("--ocr-worker")
        .current_dir(home)
        .env("HOME", home)
        // Stops the binary at once if it ever starts as the daemon.
        .env("CHRONICLE_DATA_DIR", "not-absolute")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (tx, replies) = channel();
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    Worker {
        child,
        stdin,
        replies,
    }
}

impl Worker {
    fn send(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", bytes.len()).unwrap();
        stdin.write_all(bytes).unwrap();
        stdin.flush().unwrap();
    }

    /// Sends raw bytes, for a frame the daemon would never send.
    fn send_raw(&mut self, raw: &[u8]) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(raw).unwrap();
        stdin.flush().unwrap();
    }

    /// Waits up to 2 minutes, because a new build's first Vision call is slow.
    fn reply(&mut self) -> String {
        self.replies
            .recv_timeout(Duration::from_secs(120))
            .expect("the worker sent no reply")
    }
}

/// Polls `done` for up to 30 s.
#[cfg(debug_assertions)]
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(30), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Vision's model cache folder is named after this identifier. A dev build that
/// shares the installed app's can break the app's OCR (CHR-238).
#[test]
#[allow(clippy::disallowed_methods, reason = "launches from a test process")]
fn a_plain_build_has_its_own_bundle_identifier() {
    let out = Command::new("/bin/launchctl")
        .args(["plist", "__TEXT,__info_plist"])
        .arg(env!("CARGO_BIN_EXE_chronicle-daemon"))
        .output()
        .unwrap();
    let plist = String::from_utf8_lossy(&out.stdout);
    assert!(
        plist.contains(r#""CFBundleIdentifier" = "dev.heuss.chronicle.daemon.dev";"#),
        "{out:?}"
    );
}

#[test]
fn a_path_string_gets_no_reply() {
    let home = tempfile::tempdir().unwrap();
    let mut worker = worker(home.path());
    worker.send_raw(b"/no/such/image.heif\n");
    assert!(
        worker.child.wait().unwrap().success(),
        "the worker must exit 0"
    );
    assert!(
        worker.replies.recv().is_err(),
        "the reply channel must disconnect with no reply"
    );
}

/// Starts a worker and hangs it on its first image.
#[cfg(debug_assertions)]
fn hung_worker(home: &Path) -> Worker {
    let triggers = home.join("Library/Caches/dev.heuss.chronicle");
    std::fs::create_dir_all(&triggers).unwrap();
    let trigger = triggers.join("hang-ocr");
    std::fs::write(&trigger, b"").unwrap();

    let mut worker = worker(home);
    worker.send(b"image");
    wait_for("the worker never took the trigger", || !trigger.exists());
    worker
}

#[cfg(debug_assertions)]
#[test]
fn a_worker_ignores_ctrl_c_and_still_exits_when_its_stdin_closes() {
    let home = tempfile::tempdir().unwrap();
    let mut worker = hung_worker(home.path());
    let pid = i32::try_from(worker.child.id()).unwrap();
    // SAFETY: `pid` is this test's own child, which has not been reaped.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        worker.child.try_wait().unwrap().is_none(),
        "SIGINT ended the worker"
    );

    drop(worker.stdin.take());
    wait_for("the worker outlived its stdin", || {
        worker.child.try_wait().unwrap().is_some()
    });
    assert!(worker.child.wait().unwrap().success());
}

#[cfg(debug_assertions)]
#[test]
fn a_hung_worker_exits_when_its_stdin_closes() {
    let home = tempfile::tempdir().unwrap();
    let mut worker = hung_worker(home.path());
    assert!(
        worker.child.try_wait().unwrap().is_none(),
        "the worker must still be running"
    );

    drop(worker.stdin.take());
    wait_for("the hung worker outlived its stdin", || {
        worker.child.try_wait().unwrap().is_some()
    });
    assert!(worker.child.wait().unwrap().success());
    let reply = worker.replies.recv_timeout(Duration::from_secs(30));
    assert!(reply.is_err(), "the worker never hung: {reply:?}");
}

#[test]
#[ignore = "needs Vision text recognition, which fails on hosted runners and in the test VM; run manually"]
fn an_image_gets_its_text() {
    let home = tempfile::tempdir().unwrap();
    let image =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/ocr/tests/fixtures/sample-text.png");
    let mut worker = worker(home.path());
    worker.send(&std::fs::read(&image).unwrap());
    let reply = worker.reply();
    assert!(reply.contains("Chronicle"), "{reply}");
}
