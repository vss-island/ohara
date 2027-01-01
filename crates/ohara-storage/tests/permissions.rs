//! Indexed history includes private code, so everything ohara creates must be
//! owner-only, and existing installs must be tightened when next opened.
//!
//! One test per process-wide `OHARA_HOME`, hence its own test binary.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use ohara_storage::{SqliteStorage, SqliteTaskStore};
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

fn assert_database_private(db: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let mut file = db.as_os_str().to_owned();
        file.push(suffix);
        assert_eq!(mode(Path::new(&file)), 0o600, "{file:?}");
    }
}

#[tokio::test]
async fn ohara_state_is_owner_only_when_created_and_when_reopened() {
    let shared = tempfile::tempdir().unwrap();
    set_mode(shared.path(), 0o755);
    let home = shared.path().join("home");
    std::env::set_var("OHARA_HOME", &home);
    let repo = home.join("repo-id");
    let index = repo.join("index.sqlite");
    let harness = home.join("harness.sqlite");
    let tasks = home.join("tasks");

    // Fresh install.
    let storage = SqliteStorage::open(&index).await.unwrap();
    let task_store = SqliteTaskStore::open_default().await.unwrap();
    for dir in [&home, &repo, &tasks] {
        assert_eq!(mode(dir), 0o700, "{}", dir.display());
    }
    assert_database_private(&index);
    assert_database_private(&harness);
    assert_eq!(mode(shared.path()), 0o755, "parents are not ohara's");

    // Install written by an earlier version. The stores stay open so the
    // -wal and -shm files are still there.
    for dir in [&home, &repo, &tasks] {
        set_mode(dir, 0o755);
    }
    for db in [&index, &harness] {
        for suffix in ["", "-wal", "-shm"] {
            let mut file = db.as_os_str().to_owned();
            file.push(suffix);
            set_mode(Path::new(&file), 0o644);
        }
    }
    let reopened = SqliteStorage::open(&index).await.unwrap();
    let reopened_tasks = SqliteTaskStore::open_default().await.unwrap();
    assert_eq!(mode(&repo), 0o700);
    assert_eq!(mode(&tasks), 0o700);
    assert_database_private(&index);
    assert_database_private(&harness);
    // An existing OHARA_HOME the user chose may hold other things.
    assert_eq!(mode(&home), 0o755);
    drop((storage, task_store, reopened, reopened_tasks));

    // The default ~/.ohara is ohara's own, so it is tightened too.
    let user = tempfile::tempdir().unwrap();
    set_mode(user.path(), 0o755);
    let default_home = user.path().join(".ohara");
    fs::create_dir(&default_home).unwrap();
    set_mode(&default_home, 0o755);
    std::env::remove_var("OHARA_HOME");
    std::env::set_var("HOME", user.path());
    SqliteTaskStore::open_default().await.unwrap();
    assert_eq!(mode(&default_home), 0o700);
    assert_eq!(mode(user.path()), 0o755);

    // So is a daemon's, which is told the same directory with symlinks in
    // its path resolved.
    let linked_user = shared.path().join("linked-user");
    std::os::unix::fs::symlink(user.path(), &linked_user).unwrap();
    set_mode(&default_home, 0o755);
    std::env::set_var("HOME", &linked_user);
    std::env::set_var("OHARA_HOME", default_home.canonicalize().unwrap());
    SqliteTaskStore::open_default().await.unwrap();
    assert_eq!(mode(&default_home), 0o700);
}
