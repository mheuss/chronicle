//! The OCR worker, a process that reads image paths and replies with their text
//! (ADR-023).

use std::fs::File;
use std::io::{BufRead, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::path::Path;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::child_process;
    use std::process::Stdio;
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::Duration;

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
}
