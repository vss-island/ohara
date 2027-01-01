//! Which data directory a daemon serves.

use crate::error::EngineError;
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

/// An `OHARA_HOME` reduced to one spelling, so that equal directories
/// compare equal: absolute, symlinks resolved, no `.`, `..` or trailing
/// slash. The directory need not exist yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonHome(PathBuf);

impl DaemonHome {
    /// The home of this process, from `OHARA_HOME` or the default.
    pub fn current() -> crate::Result<Self> {
        let home =
            ohara_core::paths::ohara_home().map_err(|e| EngineError::Internal(e.to_string()))?;
        Self::resolve(&home)
    }

    /// Normalise `path`, resolving a relative one against the working
    /// directory. Fails for a non-UTF-8 result, which `OHARA_HOME` cannot
    /// carry to a spawned daemon.
    pub fn resolve(path: &Path) -> crate::Result<Self> {
        let absolute = std::path::absolute(path)
            .map_err(|e| EngineError::Internal(format!("resolving {path:?}: {e}")))?;
        let mut resolved = PathBuf::new();
        for component in absolute.components() {
            if component == Component::ParentDir {
                resolved.pop();
                continue;
            }
            resolved.push(component);
            if let Ok(real) = resolved.canonicalize() {
                resolved = real;
            }
        }
        if resolved.to_str().is_none() {
            return Err(EngineError::Internal(format!(
                "OHARA_HOME {resolved:?} is not UTF-8"
            )));
        }
        Ok(Self(resolved))
    }

    /// The normalised directory.
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}
