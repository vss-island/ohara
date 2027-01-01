//! Filesystem path helpers shared by the CLI and MCP server.
//!
//! The single source of truth for `OHARA_HOME` resolution, per-repo
//! index database paths and who may read them. CLI and MCP both call these
//! so the layout stays consistent.
//!
//! The index holds private code, so on unix what ohara stores is readable
//! by its owner only.

use crate::types::RepoId;
use crate::{OhraError, Result};
use std::io;
use std::path::{Path, PathBuf};

/// Resolve the on-disk root for ohara state.
///
/// Honors `$OHARA_HOME` if set (made absolute against the current
/// directory when relative); otherwise falls back to `$HOME/.ohara`
/// (or `$USERPROFILE/.ohara` on Windows). Returns `OhraError::Config`
/// if no suitable home directory is set.
pub fn ohara_home() -> Result<PathBuf> {
    home_from(std::env::var("OHARA_HOME").ok(), user_home())
}

fn user_home() -> Option<String> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
}

/// [`ohara_home`] from explicit values (no environment access): `ohara_home`
/// (`$OHARA_HOME`) wins, else `<user_home>/.ohara`.
fn home_from(ohara_home: Option<String>, user_home: Option<String>) -> Result<PathBuf> {
    if let Some(s) = ohara_home {
        // Absolute once, here: git runs from the repo or a task worktree
        // while files resolve against the process cwd, so a relative home
        // would point the two at different places.
        return std::path::absolute(&s)
            .map_err(|e| OhraError::Config(format!("resolving OHARA_HOME {s:?}: {e}")));
    }
    let home = user_home.ok_or_else(|| OhraError::Config("HOME or USERPROFILE not set".into()))?;
    Ok(PathBuf::from(home).join(".ohara"))
}

/// Per-repo SQLite index database path: `<ohara_home>/<repo_id>/index.sqlite`.
pub fn index_db_path(id: &RepoId) -> Result<PathBuf> {
    Ok(ohara_home()?.join(id.as_str()).join("index.sqlite"))
}

/// Create `dir` and any missing parents as owner-only (0700 on unix).
///
/// Directories that already exist are tightened only where they are ohara's
/// own: everything below [`ohara_home`], and `~/.ohara` itself. An existing
/// `OHARA_HOME` chosen by the user may hold other things, so it and its
/// parents keep their mode.
///
/// # Errors
/// Fails only if `dir` cannot be created. A directory that cannot be
/// tightened is logged and left as it is.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;

    let Ok(home) = ohara_home() else {
        return Ok(());
    };
    let default_home = home_from(None, user_home()).ok();
    dir.ancestors()
        .filter(|d| is_oharas(d, &home, default_home.as_deref()))
        .for_each(restrict_to_owner);
    Ok(())
}

/// Create `path` as an empty owner-only (0600 on unix) file, so it is never
/// readable by others, or tighten it if it already exists.
///
/// # Errors
/// Fails only if `path` does not exist and cannot be created.
pub fn create_private_file(path: &Path) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    match options.open(path) {
        Ok(_) => Ok(()),
        Err(_) if path.symlink_metadata().is_ok() => {
            restrict_to_owner(path);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Remove group and other permissions from `path`, if it exists.
///
/// Symlinks are not followed. Failure (another user's file, a read-only
/// filesystem) is logged and otherwise ignored. A no-op outside unix.
pub fn restrict_to_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let open_to_others = |m: &std::fs::Metadata| m.permissions().mode() & 0o077 != 0;
        let Ok(metadata) = path.symlink_metadata() else {
            return;
        };
        if metadata.is_symlink() {
            if std::fs::metadata(path).is_ok_and(|target| open_to_others(&target)) {
                tracing::warn!(path = %path.display(), "symlink target is readable by other users; not changing it");
            }
            return;
        }
        if !open_to_others(&metadata) {
            return;
        }
        let owner_only = std::fs::Permissions::from_mode(metadata.permissions().mode() & 0o7700);
        match std::fs::set_permissions(path, owner_only) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                tracing::warn!(path = %path.display(), error = %e, "cannot make path private; other users may be able to read it");
            }
            _ => {}
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Whether ohara may change the mode of the existing directory `dir`.
fn is_oharas(dir: &Path, home: &Path, default_home: Option<&Path>) -> bool {
    if dir == home {
        // A daemon is given its home with symlinks resolved.
        let same_directory = |default: &Path| matches!((default.canonicalize(), home.canonicalize()), (Ok(a), Ok(b)) if a == b);
        return default_home.is_some_and(|default| default == home || same_directory(default));
    }
    dir.starts_with(home)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests in this module mutate process-global env vars; serialize them
    /// behind a Mutex so they don't race when run concurrently.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        use std::sync::{Mutex, OnceLock};
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn relative_ohara_home_is_made_absolute() {
        let p = home_from(Some("rel/ohara".into()), None).unwrap();
        assert!(p.is_absolute(), "{}", p.display());
        assert!(p.ends_with("rel/ohara"));
        let p = home_from(None, Some("/h".into())).unwrap();
        assert_eq!(p, PathBuf::from("/h/.ohara"));
        assert!(home_from(None, None).is_err());
    }

    #[test]
    fn only_oharas_own_directories_are_tightened() {
        let default = Path::new("/h/.ohara");
        let custom = Path::new("/srv/shared");
        assert!(is_oharas(default, default, Some(default)));
        assert!(is_oharas(&custom.join("repo"), custom, Some(default)));
        assert!(!is_oharas(custom, custom, Some(default)));
        assert!(!is_oharas(Path::new("/srv"), custom, Some(default)));
        assert!(!is_oharas(Path::new("/srv/shared2"), custom, Some(default)));
    }

    #[cfg(unix)]
    #[test]
    fn restrict_to_owner_does_not_follow_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, "x").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        restrict_to_owner(&link);
        create_private_file(&link).unwrap();

        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    #[test]
    fn create_private_file_fails_without_a_parent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(create_private_file(&dir.path().join("missing/file")).is_err());
    }

    #[test]
    fn ohara_home_uses_env_when_set() {
        let _g = env_lock();
        std::env::set_var("OHARA_HOME", "/tmp/ohara-test-home");
        let p = ohara_home().expect("ohara_home should succeed when OHARA_HOME set");
        assert_eq!(p, PathBuf::from("/tmp/ohara-test-home"));
        std::env::remove_var("OHARA_HOME");
    }

    #[test]
    fn ohara_home_falls_back_to_home() {
        let _g = env_lock();
        std::env::remove_var("OHARA_HOME");
        std::env::set_var("HOME", "/tmp/fake-home");
        let p = ohara_home().expect("ohara_home should fall back to HOME");
        assert_eq!(p, PathBuf::from("/tmp/fake-home/.ohara"));
    }

    #[test]
    fn index_db_path_joins_repo_id_and_filename() {
        let _g = env_lock();
        std::env::set_var("OHARA_HOME", "/tmp/ohara-idx-test");
        let id = RepoId::from_parts("deadbeef", "/Users/x/foo");
        let p = index_db_path(&id).expect("index_db_path should succeed");
        assert_eq!(
            p,
            PathBuf::from(format!("/tmp/ohara-idx-test/{}/index.sqlite", id.as_str()))
        );
        std::env::remove_var("OHARA_HOME");
    }
}
