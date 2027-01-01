//! A client must only ever use a daemon serving its own `OHARA_HOME`.
//!
//! Drives `find_or_spawn_daemon` with a stand-in `serve` script that
//! announces readiness, records the `OHARA_HOME` it was given and sleeps.
//! One test only: it mutates process-global environment variables.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use ohara_engine::client::{find_or_spawn_daemon, DaemonHandle};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

const FAKE_SERVE: &str = r#"#!/bin/sh
shift
while [ "$#" -gt 0 ]; do
  case "$1" in
    --socket) socket="$2";;
    --pid-file) pid_file="$2";;
    --readiness-file) ready_file="$2";;
  esac
  shift 2
done
printf %s "$OHARA_HOME" > "$socket"
echo $$ > "$pid_file"
printf ready > "$ready_file"
exec sleep 30
"#;

/// Kills the stand-in daemons this test started, also when it fails.
#[derive(Default)]
struct Spawned(Vec<u32>);

impl Drop for Spawned {
    fn drop(&mut self) {
        for pid in &self.0 {
            let _ = std::process::Command::new("kill")
                .arg(pid.to_string())
                .status();
        }
    }
}

fn acquire(
    binary: &Path,
    registry: &Path,
    home: impl AsRef<Path>,
    spawned: &mut Spawned,
) -> DaemonHandle {
    std::env::set_var("OHARA_HOME", home.as_ref());
    let handle = find_or_spawn_daemon(binary, "9.9.9", "sha", registry, false)
        .expect("acquire")
        .expect("daemon enabled");
    if handle.spawned {
        spawned.0.push(handle.pid);
    }
    handle
}

#[test]
fn daemons_are_selected_by_the_home_they_serve() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let binary = root.join("fake-ohara");
    std::fs::write(&binary, FAKE_SERVE).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let registry = root.join("registry.json");
    std::env::set_var("OHARA_FORCE_DAEMON", "1");
    std::env::set_var("XDG_RUNTIME_DIR", root.join("run"));
    std::env::set_current_dir(&root).unwrap();
    let mut spawned = Spawned::default();

    // A record from a release that did not note the home: never usable.
    let legacy_pid = std::process::id();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(
        &registry,
        format!(
            r#"{{"daemons":[{{"pid":{legacy_pid},"socket_path":"/nonexistent.sock","ohara_version":"9.9.9","ohara_git_sha":null,"started_at_unix":{now},"last_health_unix":{now}}}]}}"#
        ),
    )
    .unwrap();

    let first = acquire(&binary, &registry, root.join("a"), &mut spawned);
    assert!(first.spawned, "a record without a home must not be reused");

    // The directory does not exist yet; other spellings of it still match.
    for spelling in ["a", "a/", "./a", "missing/../a"] {
        let again = acquire(&binary, &registry, spelling, &mut spawned);
        assert_eq!(again.pid, first.pid, "OHARA_HOME={spelling}");
    }
    std::fs::create_dir(root.join("a")).unwrap();
    symlink(root.join("a"), root.join("link")).unwrap();
    let linked = acquire(&binary, &registry, root.join("link"), &mut spawned);
    assert_eq!(linked.pid, first.pid, "symlink to the same home");

    let other = acquire(&binary, &registry, "b", &mut spawned);
    assert!(other.spawned, "another home needs its own daemon");
    assert_ne!(other.pid, first.pid);
    let served = std::fs::read_to_string(&other.socket_path).unwrap();
    assert_eq!(
        Path::new(&served),
        root.join("b"),
        "absolute, client's home"
    );

    // Both stay usable.
    let first_again = acquire(&binary, &registry, root.join("a"), &mut spawned);
    assert_eq!(first_again.pid, first.pid);

    let records = std::fs::read_to_string(&registry).unwrap();
    assert!(records.contains("/nonexistent.sock"), "live record kept");
}
