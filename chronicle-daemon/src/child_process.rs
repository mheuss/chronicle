//! The only place the daemon launches a process (ADR-023).
//!
//! On macOS, std makes a pipe and marks it close-on-exec in two steps. A
//! process launched between them inherits the pipe. One lock around every
//! launch closes that gap.

use std::sync::{Mutex, PoisonError};

static LAUNCH: Mutex<()> = Mutex::new(());

pub(crate) fn spawn(command: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    let _launch = LAUNCH.lock().unwrap_or_else(PoisonError::into_inner);
    #[expect(clippy::disallowed_methods, reason = "holds the launch lock")]
    command.spawn()
}

pub(crate) fn spawn_tokio(
    command: &mut tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    let _launch = LAUNCH.lock().unwrap_or_else(PoisonError::into_inner);
    #[expect(clippy::disallowed_methods, reason = "holds the launch lock")]
    command.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    #[tokio::test]
    async fn spawn_tokio_waits_for_the_launch_lock() {
        let runtime = tokio::runtime::Handle::current();
        let held = LAUNCH.lock().unwrap_or_else(PoisonError::into_inner);
        let (tx, rx) = mpsc::channel();
        let launch = std::thread::spawn(move || {
            let _runtime = runtime.enter();
            tx.send(()).unwrap();
            let child = spawn_tokio(&mut tokio::process::Command::new("/usr/bin/true"));
            tx.send(()).unwrap();
            child.unwrap();
        });
        rx.recv().unwrap(); // about to launch
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "launched while another launch held the lock"
        );
        drop(held);
        rx.recv_timeout(Duration::from_secs(30))
            .expect("the launch never ran after the lock was free");
        launch.join().unwrap();
    }

    #[test]
    fn spawn_waits_for_the_launch_lock() {
        let held = LAUNCH.lock().unwrap_or_else(PoisonError::into_inner);
        let (tx, rx) = mpsc::channel();
        let launch = std::thread::spawn(move || {
            tx.send(()).unwrap();
            let child = spawn(&mut Command::new("/usr/bin/true"));
            tx.send(()).unwrap();
            child.unwrap().wait().unwrap();
        });
        rx.recv().unwrap(); // about to launch
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "launched while another launch held the lock"
        );
        drop(held);
        rx.recv_timeout(Duration::from_secs(30))
            .expect("the launch never ran after the lock was free");
        launch.join().unwrap();
    }
}
