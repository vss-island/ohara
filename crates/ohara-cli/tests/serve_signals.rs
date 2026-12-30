//! `ohara serve` must stop cleanly on SIGTERM: exit 0 and leave no socket,
//! pid or readiness file behind. Loads no models.

#![cfg(unix)]

use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_exit(child: &mut Child) -> ExitStatus {
    let mut status = None;
    wait_until("the daemon to exit", || {
        status = child.try_wait().unwrap();
        status.is_some()
    });
    status.unwrap()
}

fn spawn_serve(dir: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_ohara"))
        .arg("serve")
        .arg("--socket")
        .arg(dir.join("d.sock"))
        .arg("--pid-file")
        .arg(dir.join("d.pid"))
        .arg("--readiness-file")
        .arg(dir.join("d.ready"))
        .env("OHARA_HOME", dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn sigterm_stops_the_daemon_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = spawn_serve(dir.path());
    let ready = dir.path().join("d.ready");
    wait_until("the daemon to be ready", || ready.exists());

    let sent = Command::new("kill")
        .arg("-TERM")
        .arg(child.id().to_string())
        .status()
        .unwrap();
    assert!(sent.success());

    let status = wait_for_exit(&mut child);
    assert!(status.success(), "expected exit 0, got {status:?}");
    for name in ["d.sock", "d.pid", "d.ready"] {
        assert!(!dir.path().join(name).exists(), "{name} left behind");
    }
}
