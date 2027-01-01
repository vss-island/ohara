//! Long-lived daemon runner shared by `ohara serve` and `ohara-mcp serve`.
//!
//! Owns the socket listener plus the watchdogs (readiness, registry
//! heartbeat, whole-process idle exit, reranker idle unload). Binaries
//! construct the engine (or call [`run_daemon`] for the default CPU
//! providers) — keeping provider choice in one place per binary.

use crate::client::discover::{LEGACY_REGISTRY_FILE, REGISTRY_FILE};
use crate::engine::RetrievalEngine;
use crate::error::EngineError;
use crate::server::serve_unix;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::info;

pub struct DaemonOptions {
    pub socket: PathBuf,
    pub pid_file: PathBuf,
    pub readiness_file: PathBuf,
    /// Exit after this many seconds with no requests. 0 disables.
    pub idle_timeout_secs: u64,
    pub registry_path: Option<PathBuf>,
    /// Unload the lazily-loaded reranker session after this many seconds
    /// without a rerank. 0 disables (plan-29 tiered unload).
    pub reranker_idle_secs: u64,
}

/// Construct the default engine (lazy CPU embedder + lazy reranker) and run.
///
/// Both providers are lazy so the daemon binds its socket and announces
/// readiness *before* any ONNX model load. On a cold model cache the old
/// eager embedder load (~80 MB download) could overrun the spawner's
/// readiness window, leaving an unregistered orphan daemon holding an
/// undiscoverable socket (issue #79). The first `find_pattern` triggers the
/// embedder load inside the daemon; `explain_change` and clients that never
/// query never pay for a model they don't use.
pub async fn run_daemon(opts: DaemonOptions) -> crate::Result<()> {
    let embedder: Arc<dyn ohara_core::EmbeddingProvider> =
        Arc::new(ohara_embed::LazyFastEmbedProvider::new());
    let reranker: Arc<dyn ohara_core::embed::RerankProvider> =
        Arc::new(ohara_embed::LazyFastEmbedReranker::new());
    let engine = Arc::new(RetrievalEngine::new(embedder, reranker));
    run_until_signalled(engine, opts).await
}

/// [`run_daemon_with_engine`], also stopping on SIGTERM / SIGINT.
async fn run_until_signalled(
    engine: Arc<RetrievalEngine>,
    opts: DaemonOptions,
) -> crate::Result<()> {
    let stop = CancellationToken::new();
    stop_on_signal(stop.clone())?;
    let result = run_until_stopped(engine, opts, stop, HEARTBEAT_PERIOD).await;
    restore_default_signals();
    result
}

/// Let a signal kill the process again. The caller's runtime still waits for
/// blocking work such as a model load, and by then the task that
/// [`stop_on_signal`] spawned is gone while Tokio's handler stays installed
/// and would swallow the signal.
fn restore_default_signals() {
    for signal_number in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: SIG_DFL installs no handler code, and both numbers are
        // valid catchable signals.
        unsafe { libc::signal(signal_number, libc::SIG_DFL) };
    }
}

/// Turn SIGTERM / SIGINT into a clean stop: in-flight requests get a few
/// seconds, a running index job finishes, then the socket, pid and readiness files are removed.
/// Waiting for an index job can take minutes, so a second signal exits at
/// once, as the first did before this handler existed.
fn stop_on_signal(stop: CancellationToken) -> crate::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let listen = |kind| {
        signal(kind).map_err(|e| EngineError::Internal(format!("install signal handler: {e}")))
    };
    let mut terminate = listen(SignalKind::terminate())?;
    let mut interrupt = listen(SignalKind::interrupt())?;
    // Lives as long as the runtime: it only ever waits for signals.
    tokio::spawn(async move {
        loop {
            let signal_number = tokio::select! {
                _ = terminate.recv() => libc::SIGTERM,
                _ = interrupt.recv() => libc::SIGINT,
            };
            if stop.is_cancelled() {
                std::process::exit(128 + signal_number);
            }
            info!(signal_number, "signal received, shutting down");
            stop.cancel();
        }
    });
    Ok(())
}

/// Bind, write pid/readiness files, run watchdogs, serve until Shutdown
/// or idle exit. Testable with any engine.
pub async fn run_daemon_with_engine(
    engine: Arc<RetrievalEngine>,
    opts: DaemonOptions,
) -> crate::Result<()> {
    run_until_stopped(engine, opts, CancellationToken::new(), HEARTBEAT_PERIOD).await
}

/// How often the daemon refreshes its registry record.
const HEARTBEAT_PERIOD: Duration = Duration::from_secs(30);

/// [`run_daemon_with_engine`], also stopping when the caller cancels `stop`.
pub(crate) async fn run_until_stopped(
    engine: Arc<RetrievalEngine>,
    opts: DaemonOptions,
    stop: CancellationToken,
    heartbeat_period: Duration,
) -> crate::Result<()> {
    let listener_engine = engine.clone();
    let listener_stop = stop.clone();
    let socket = opts.socket.clone();
    let mut listener =
        tokio::spawn(async move { serve_unix(listener_engine, &socket, listener_stop).await });

    // Surface a bind/startup error immediately rather than timing out.
    let ready = wait_for_socket(&opts.socket, Duration::from_secs(10));
    tokio::select! {
        biased;
        res = &mut listener => {
            return match res {
                Ok(Ok(())) => Err(EngineError::Internal("listener exited before socket was ready".into())),
                Ok(Err(e)) => Err(EngineError::Internal(format!("serve_unix failed at startup: {e}"))),
                Err(e) => Err(EngineError::Internal(format!("listener task join: {e}"))),
            }
        }
        res = ready => res?,
    }

    std::fs::write(&opts.pid_file, std::process::id().to_string())
        .map_err(|e| EngineError::Internal(format!("write pid file: {e}")))?;
    std::fs::write(&opts.readiness_file, "ready")
        .map_err(|e| EngineError::Internal(format!("write readiness file: {e}")))?;
    info!(socket = ?opts.socket, pid_file = ?opts.pid_file, "ohara daemon ready");

    // Background index worker (plan-33). Stops with the listener; a job in
    // progress finishes before it exits.
    let index_worker = tokio::spawn(engine.clone().run_index_queue(stop.clone()));

    if let Some(reg_path) = &opts.registry_path {
        if let Some(daemon_root) = reg_path.parent().and_then(|p| p.parent()) {
            let root = daemon_root.to_path_buf();
            tokio::spawn(async move {
                sweep_stale_versions(&root, env!("CARGO_PKG_VERSION")).await;
            });
        }
    }

    // Beats until the last job has finished, not just until `stop`: a record
    // that expires during a long job hides the daemon from `ohara index`.
    let heartbeat = opts.registry_path.clone().map(|reg_path| {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(heartbeat_period).await;
                crate::lifecycle::heartbeat(&reg_path, std::process::id());
            }
        })
    });

    if opts.idle_timeout_secs > 0 {
        let idle = Duration::from_secs(opts.idle_timeout_secs);
        let watchdog_engine = engine.clone();
        let watchdog_stop = stop.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(idle / 2).await;
                if watchdog_stop.is_cancelled() {
                    break;
                }
                if watchdog_engine.begin_idle_shutdown(idle) {
                    info!(?idle, "idle timeout reached, shutting down");
                    watchdog_stop.cancel();
                    break;
                }
            }
        });
    }

    if opts.reranker_idle_secs > 0 {
        let idle = Duration::from_secs(opts.reranker_idle_secs);
        let watchdog_engine = engine.clone();
        let watchdog_stop = stop.clone();
        // Check at most once a minute; for small thresholds, at the
        // threshold itself (keeps behavior predictable).
        let period = Duration::from_secs(opts.reranker_idle_secs.clamp(1, 60));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(period).await;
                if watchdog_stop.is_cancelled() {
                    break;
                }
                if watchdog_engine.unload_idle_reranker(idle).await {
                    info!(
                        idle_secs = idle.as_secs(),
                        "reranker session unloaded after idle"
                    );
                }
            }
        });
    }

    let listener_result = listener
        .await
        .map_err(|e| EngineError::Internal(format!("listener join: {e}")));
    // The listener also exits on error without cancelling; stop the worker.
    stop.cancel();
    if let Err(e) = index_worker.await {
        tracing::warn!(error = %e, "index worker join");
    }
    if let Some(heartbeat) = heartbeat {
        heartbeat.abort();
    }
    if let Some(reg_path) = &opts.registry_path {
        crate::lifecycle::unregister(reg_path, std::process::id());
    }
    let listener_result = listener_result?;
    let _ = std::fs::remove_file(&opts.pid_file);
    let _ = std::fs::remove_file(&opts.readiness_file);
    listener_result
}

async fn wait_for_socket(p: &std::path::Path, total: Duration) -> crate::Result<()> {
    let started = std::time::Instant::now();
    while started.elapsed() < total {
        if p.exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err(EngineError::Internal(format!(
        "socket {p:?} did not appear within {total:?}"
    )))
}

/// Best-effort cleanup of daemons left behind by other ohara versions.
///
/// `daemon_root` is the parent of the per-version registry dirs
/// (`<cache>/ohara/daemon`). For every sibling version dir: shut down
/// its live daemons over their sockets, then remove the dir once empty.
/// Failures are logged and skipped — the old daemons' own idle timeout
/// remains the backstop. A concurrently-booting daemon of a different
/// version may be swept once; its clients respawn it — acceptable for
/// the rare mid-upgrade race.
pub(crate) async fn sweep_stale_versions(daemon_root: &std::path::Path, current_version: &str) {
    let entries = match std::fs::read_dir(daemon_root) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy() == current_version {
            continue;
        }
        if !entry.path().is_dir() {
            continue;
        }
        // Never adopt-and-delete a dir the registry didn't create
        // (Registry::open would seed an empty registry file).
        let registries: Vec<PathBuf> = [REGISTRY_FILE, LEGACY_REGISTRY_FILE]
            .into_iter()
            .map(|name| entry.path().join(name))
            .filter(|path| path.exists())
            .collect();
        if registries.is_empty() {
            continue;
        }
        let mut all_stopped = true;
        for path in &registries {
            all_stopped &= shut_down_registered(path).await;
        }
        if all_stopped {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Ask every live daemon in the registry at `path` to shut down. True when
/// none is left running.
async fn shut_down_registered(path: &std::path::Path) -> bool {
    let reg = match crate::registry::Registry::open(path) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(?path, error = %e, "sweep: registry open failed");
            return false;
        }
    };
    let Ok(alive) = reg.list_alive() else {
        return false;
    };
    let mut all_stopped = true;
    for d in alive {
        let req = crate::ipc::Request {
            id: 1,
            repo_path: None,
            method: crate::ipc::RequestMethod::Shutdown,
        };
        match crate::client::Client::connect(&d.socket_path)
            .call(req)
            .await
        {
            Ok(_) => {
                let _ = reg.unregister(d.pid);
                tracing::info!(pid = d.pid, "sweep: shut down stale-version daemon");
            }
            Err(e) => {
                all_stopped = false;
                tracing::warn!(pid = d.pid, error = %e, "sweep: shutdown failed");
            }
        }
    }
    all_stopped
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::ipc::{Request, RequestMethod};
    use std::sync::Arc;

    use crate::engine::tests::make_test_engine;

    #[tokio::test]
    async fn sweep_removes_stale_version_dirs_with_dead_daemons() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path(); // plays the role of `<cache>/ohara/daemon`
        let stale = root.join("0.0.1");
        let current = root.join(env!("CARGO_PKG_VERSION"));
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::create_dir_all(&current).unwrap();

        // Dead-pid record in the stale-version registry.
        let reg = crate::registry::Registry::open(stale.join("registry.json")).unwrap();
        reg.register(crate::registry::DaemonRecord {
            pid: u32::MAX - 1, // not a live pid
            socket_path: stale.join("dead.sock"),
            ohara_version: "0.0.1".into(),
            ohara_git_sha: None,
            started_at_unix: 1,
            last_health_unix: 1,
            ohara_home: None,
        })
        .unwrap();

        // A version dir holding only the current registry file name.
        let later = root.join("0.0.2");
        std::fs::create_dir_all(&later).unwrap();
        crate::registry::Registry::open(later.join(REGISTRY_FILE)).unwrap();

        sweep_stale_versions(root, env!("CARGO_PKG_VERSION")).await;

        assert!(!stale.exists(), "stale version dir must be removed");
        assert!(!later.exists(), "both registry file names are swept");
        assert!(current.exists(), "current version dir must be untouched");
    }

    /// Dirs without a `registry.json` (e.g. user-created dirs co-located in
    /// the daemon_root) must never be swept, regardless of their name.
    /// Pins the `Registry::open`-side-effect guard added in commit 00bed39.
    #[tokio::test]
    async fn sweep_skips_dirs_without_registry_json() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // A directory that looks version-like but has no registry.json.
        let user_dir = root.join("random-user-dir");
        std::fs::create_dir_all(&user_dir).unwrap();
        // Put a file inside to make the directory non-empty.
        std::fs::write(user_dir.join("my-file.txt"), b"precious data").unwrap();

        sweep_stale_versions(root, env!("CARGO_PKG_VERSION")).await;

        assert!(
            root.join("random-user-dir").exists(),
            "dirs without a registry must never be swept"
        );
        assert!(
            root.join("random-user-dir").join("my-file.txt").exists(),
            "files inside a no-registry dir must survive"
        );
    }

    #[tokio::test]
    async fn sweep_shuts_down_live_stale_version_daemon_over_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path(); // plays the role of `<cache>/ohara/daemon`
        let stale = root.join("0.0.1");
        let current = root.join(env!("CARGO_PKG_VERSION"));
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::create_dir_all(&current).unwrap();

        // Real daemon listening on a socket inside the stale-version dir.
        let socket = stale.join("live.sock");
        let engine = Arc::new(make_test_engine());
        let stop = CancellationToken::new();
        let task = {
            let s = socket.clone();
            let stop = stop.clone();
            tokio::spawn(async move { serve_unix(engine, &s, stop).await })
        };
        for _ in 0..100 {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(socket.exists(), "test daemon socket did not appear");

        // Live record: the pid is this (running) test process and the health
        // stamp is fresh, so list_alive keeps it and the sweep must deliver
        // Shutdown over the socket rather than just pruning the record.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let reg = crate::registry::Registry::open(stale.join("registry.json")).unwrap();
        reg.register(crate::registry::DaemonRecord {
            pid: std::process::id(),
            socket_path: socket.clone(),
            ohara_version: "0.0.1".into(),
            ohara_git_sha: None,
            started_at_unix: now,
            last_health_unix: now,
            ohara_home: None,
        })
        .unwrap();

        sweep_stale_versions(root, env!("CARGO_PKG_VERSION")).await;

        // (a) Shutdown was delivered: the listener task completes cleanly.
        let joined = tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("daemon must exit after sweep's Shutdown")
            .expect("join");
        assert!(joined.is_ok(), "daemon exited with error: {joined:?}");
        // (b) The emptied stale-version dir is removed.
        assert!(!stale.exists(), "stale version dir must be removed");
        assert!(current.exists(), "current version dir must be untouched");
    }

    const STUCK_CHILD_DIR: &str = "OHARA_TEST_STUCK_CHILD_DIR";

    /// Not a test by itself: the process that
    /// `a_second_signal_ends_a_daemon_stuck_in_blocking_work` signals.
    #[test]
    fn stuck_daemon_child() {
        let Ok(dir) = std::env::var(STUCK_CHILD_DIR) else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            // Stands in for a model load that outlives the shutdown.
            tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_secs(60)));
            let opts = DaemonOptions {
                socket: dir.join("d.sock"),
                pid_file: dir.join("d.pid"),
                readiness_file: dir.join("d.ready"),
                idle_timeout_secs: 0,
                registry_path: None,
                reranker_idle_secs: 0,
            };
            run_until_signalled(Arc::new(make_test_engine()), opts)
                .await
                .unwrap();
        });
        std::fs::write(dir.join("stopped"), "").unwrap();
        drop(rt); // waits for the blocking task
    }

    #[test]
    fn a_second_signal_ends_a_daemon_stuck_in_blocking_work() {
        fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
            let started = std::time::Instant::now();
            while !done() {
                assert!(started.elapsed() < Duration::from_secs(20), "{what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "daemon::tests::stuck_daemon_child"])
            .env(STUCK_CHILD_DIR, tmp.path())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        // SAFETY: signals the child spawned above, which is not reaped yet.
        let terminate = || assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);

        wait_until("child ready", || tmp.path().join("d.ready").exists());
        terminate();
        wait_until("child stopped", || tmp.path().join("stopped").exists());
        assert!(child.try_wait().unwrap().is_none(), "child must be stuck");
        terminate();
        let started = std::time::Instant::now();
        while child.try_wait().unwrap().is_none() {
            if started.elapsed() > Duration::from_secs(10) {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("the second signal was ignored");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[tokio::test]
    async fn run_daemon_with_engine_serves_ping_until_shutdown() {
        let tmp = tempfile::tempdir().unwrap();
        let opts = DaemonOptions {
            socket: tmp.path().join("d.sock"),
            pid_file: tmp.path().join("d.pid"),
            readiness_file: tmp.path().join("d.ready"),
            idle_timeout_secs: 0, // watchdog off for the test
            registry_path: None,
            reranker_idle_secs: 0,
        };
        let engine = Arc::new(make_test_engine());
        let socket = opts.socket.clone();
        let ready = opts.readiness_file.clone();
        let task = tokio::spawn(async move { run_daemon_with_engine(engine, opts).await });

        for _ in 0..100 {
            if ready.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(ready.exists(), "daemon did not become ready");

        let ping = crate::client::Client::connect(&socket)
            .call(Request {
                id: 1,
                repo_path: None,
                method: RequestMethod::Ping,
            })
            .await
            .expect("ping");
        assert!(ping.error.is_none());

        let _ = crate::client::Client::connect(&socket)
            .call(Request {
                id: 2,
                repo_path: None,
                method: RequestMethod::Shutdown,
            })
            .await
            .expect("shutdown");
        let joined = tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("daemon must exit after Shutdown")
            .expect("join");
        assert!(joined.is_ok(), "daemon exited with error: {joined:?}");
    }
}
