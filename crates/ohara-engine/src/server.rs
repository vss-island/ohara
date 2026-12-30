//! Unix-socket listener + per-request dispatch for the `ohara serve` daemon.

use ohara_core::CommitSha;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::engine::RetrievalEngine;
use crate::error::EngineError;
use crate::ipc::{read_frame_or_eof, write_frame};
use crate::ipc::{ErrorCode, ErrorPayload, Request, RequestMethod, Response};

/// Bind a Unix socket at `socket_path`, accept connections until `stop` is
/// cancelled, and dispatch one request per connection.
///
/// Each accepted connection is handled in its own `tokio::spawn` task.
/// After a [`RequestMethod::Shutdown`] is dispatched the stop token is
/// cancelled, which ends the loop. The socket is removed only once no index
/// or prune job is running.
pub async fn serve_unix(
    engine: Arc<RetrievalEngine>,
    socket_path: &Path,
    stop: CancellationToken,
) -> crate::Result<()> {
    serve_unix_with_grace(engine, socket_path, stop, SHUTDOWN_GRACE).await
}

/// How long shutdown waits for in-flight requests before aborting them.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Refusal sent to clients that arrive while the daemon is stopping.
pub(crate) const SHUTTING_DOWN: &str = "daemon is shutting down; retry once it has stopped";

/// Pause after a failed `accept`.
const ACCEPT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);

/// How long a client may take to send its request once connected. Clients
/// write it immediately; one that stalls must not hold a handler (and its
/// file descriptor) until the daemon exits.
const REQUEST_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// [`serve_unix`] with an explicit shutdown grace period (test seam).
pub(crate) async fn serve_unix_with_grace(
    engine: Arc<RetrievalEngine>,
    socket_path: &Path,
    stop: CancellationToken,
    grace: std::time::Duration,
) -> crate::Result<()> {
    if socket_path.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            let meta = std::fs::symlink_metadata(socket_path)
                .map_err(|e| EngineError::Internal(format!("stat {socket_path:?}: {e}")))?;
            if !meta.file_type().is_socket() {
                return Err(EngineError::Internal(format!(
                    "refusing to unlink non-socket path {socket_path:?}"
                )));
            }
        }
        std::fs::remove_file(socket_path)
            .map_err(|e| EngineError::Internal(format!("remove stale socket: {e}")))?;
    }
    let listener = UnixListener::bind(socket_path)
        .map_err(|e| EngineError::Internal(format!("bind {socket_path:?}: {e}")))?;
    set_socket_perms(socket_path)?;
    info!(socket=?socket_path, "ohara serve listening");
    let mut handlers = JoinSet::new();
    while !stop.is_cancelled() {
        tokio::select! {
            _ = stop.cancelled() => break,
            Some(ended) = handlers.join_next(), if !handlers.is_empty() => log_panic(ended),
            res = listener.accept() => on_accept(res, &engine, &stop, &mut handlers).await,
        }
    }
    drain(&listener, &engine, &stop, &mut handlers, grace).await;
    let _ = std::fs::remove_file(socket_path);
    Ok(())
}

/// Handle one `accept` result: serve the connection in its own task.
async fn on_accept(
    accepted: std::io::Result<(UnixStream, tokio::net::unix::SocketAddr)>,
    engine: &Arc<RetrievalEngine>,
    stop: &CancellationToken,
    handlers: &mut JoinSet<()>,
) {
    match accepted {
        Ok((conn, _addr)) => {
            let (engine, stop) = (engine.clone(), stop.clone());
            handlers.spawn(async move {
                if let Err(e) = handle_connection(engine, conn, stop).await {
                    warn!("connection handler: {e}");
                }
            });
        }
        Err(e) => {
            // Out of file descriptors, accept fails again at once: back off
            // instead of spinning on the error.
            error!("accept error: {e}");
            tokio::time::sleep(ACCEPT_BACKOFF).await;
        }
    }
}

/// Finished handlers are reaped as they end; the set would otherwise hold
/// one entry per request for the daemon's whole life.
fn log_panic(ended: Result<(), tokio::task::JoinError>) {
    if let Err(e) = ended {
        error!("connection handler panicked: {e}");
    }
}

/// After the stop: wait for in-flight requests, for at most `grace`, and for
/// every running index or prune job, however long it takes. Aborting a job
/// would drop its lock while its spawned workers keep writing. Handlers left
/// once no job runs are aborted with the set.
///
/// The socket stays open meanwhile and new requests are refused. With the
/// socket gone, `ohara index` would take the daemon for dead and start a
/// second writer next to the running job.
async fn drain(
    listener: &UnixListener,
    engine: &Arc<RetrievalEngine>,
    stop: &CancellationToken,
    handlers: &mut JoinSet<()>,
    grace: std::time::Duration,
) {
    // Zero idle time always qualifies: from here on no job is admitted.
    engine.begin_idle_shutdown(std::time::Duration::ZERO);
    if engine.has_running_job() {
        info!("waiting for a running index or prune job before shutting down");
    }
    let deadline = tokio::time::Instant::now() + grace;
    while engine.has_running_job()
        || (!handlers.is_empty() && tokio::time::Instant::now() < deadline)
    {
        tokio::select! {
            Some(ended) = handlers.join_next(), if !handlers.is_empty() => log_panic(ended),
            res = listener.accept() => on_accept(res, engine, stop, handlers).await,
            // Re-check the job and the deadline.
            _ = tokio::time::sleep(JOB_POLL) => {}
        }
    }
}

/// How often shutdown re-checks whether a job is still running.
const JOB_POLL: std::time::Duration = std::time::Duration::from_millis(100);

#[cfg(unix)]
fn set_socket_perms(path: &Path) -> crate::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| EngineError::Internal(format!("chmod 0600: {e}")))
}

async fn handle_connection(
    engine: Arc<RetrievalEngine>,
    mut conn: UnixStream,
    stop: CancellationToken,
) -> crate::Result<()> {
    // A connect-only probe (`Client::reachable`) closes before any frame.
    let Some(body) = read_request(&mut conn, REQUEST_READ_TIMEOUT).await? else {
        tracing::debug!("connection closed before the first frame");
        return Ok(());
    };
    let req: Request = serde_json::from_slice(&body)
        .map_err(|e| EngineError::Internal(format!("decode request: {e}")))?;
    engine.touch();
    let is_shutdown = matches!(req.method, RequestMethod::Shutdown);
    let resp = if stop.is_cancelled() && !is_shutdown && !matches!(req.method, RequestMethod::Ping)
    {
        // Answer at once, so a query falls back in-process without waiting.
        error_response(req.id, ErrorCode::Internal, SHUTTING_DOWN)
    } else {
        dispatch(&engine, req).await
    };
    let bytes = serde_json::to_vec(&resp)
        .map_err(|e| EngineError::Internal(format!("encode response: {e}")))?;
    write_frame(&mut conn, &bytes).await?;
    if is_shutdown {
        // Reply has been flushed by write_frame; now signal the loop to stop.
        stop.cancel();
    }
    Ok(())
}

/// Read one request frame, giving up after `timeout`.
async fn read_request(
    conn: &mut UnixStream,
    timeout: std::time::Duration,
) -> crate::Result<Option<Vec<u8>>> {
    tokio::time::timeout(timeout, read_frame_or_eof(conn))
        .await
        .map_err(|_| EngineError::Internal(format!("no complete request within {timeout:?}")))?
}

async fn dispatch(engine: &RetrievalEngine, req: Request) -> Response {
    let id = req.id;
    let repo_path = req.repo_path;
    let result: crate::Result<serde_json::Value> = match req.method {
        RequestMethod::Ping => Ok(serde_json::json!({"pong": true})),
        RequestMethod::Shutdown => Ok(serde_json::json!({"shutting_down": true})),
        RequestMethod::FindPattern(q) => {
            let path = match require_repo_path(id, repo_path, "find_pattern") {
                Ok(p) => p,
                Err(resp) => return resp,
            };
            engine.find_pattern(&path, q).await.and_then(to_value)
        }
        RequestMethod::ExplainChange(q) => {
            let path = match require_repo_path(id, repo_path, "explain_change") {
                Ok(p) => p,
                Err(resp) => return resp,
            };
            engine.explain_change(&path, q).await.and_then(to_value)
        }
        RequestMethod::InvalidateRepo => {
            let path = match require_repo_path(id, repo_path, "invalidate_repo") {
                Ok(p) => p,
                Err(resp) => return resp,
            };
            engine
                .invalidate_repo(&path)
                .await
                .map(|()| serde_json::json!({"invalidated": true}))
        }
        RequestMethod::IndexStatus => {
            let path = match require_repo_path(id, repo_path, "index_status") {
                Ok(p) => p,
                Err(resp) => return resp,
            };
            engine.index_status(&path).await.and_then(to_value)
        }
        RequestMethod::Metrics => Err(EngineError::NotImplemented { method: "metrics" }),
        RequestMethod::EnsureIndexed { sha } => {
            let path = match require_repo_path(id, repo_path, "ensure_indexed") {
                Ok(p) => p,
                Err(resp) => return resp,
            };
            let sha = match CommitSha::parse(&sha) {
                Ok(s) => s,
                Err(e) => {
                    let msg = format!("ensure_indexed: invalid sha: {e}");
                    return error_response(id, ErrorCode::InvalidRequest, &msg);
                }
            };
            let out = engine.ensure_indexed(&path, &sha).await;
            // The job may have run for minutes; restart the idle clock.
            engine.touch();
            out.and_then(to_value)
        }
        RequestMethod::IndexTip => {
            let path = match require_repo_path(id, repo_path, "index_tip") {
                Ok(p) => p,
                Err(resp) => return resp,
            };
            engine.enqueue_index_tip(PathBuf::from(path));
            Ok(serde_json::json!({"queued": true}))
        }
        RequestMethod::PruneUnreachable => {
            let path = match require_repo_path(id, repo_path, "prune_unreachable") {
                Ok(p) => p,
                Err(resp) => return resp,
            };
            let out = engine.prune_unreachable(&path).await;
            engine.touch();
            out.and_then(to_value)
        }
    };
    match result {
        Ok(v) => Response {
            id,
            result: Some(v),
            error: None,
        },
        Err(e) => Response {
            id,
            result: None,
            error: Some(engine_error_to_payload(e)),
        },
    }
}

/// The request's `repo_path`, or the error response for a method that
/// needs one.
fn require_repo_path(id: u64, repo_path: Option<String>, method: &str) -> Result<String, Response> {
    match repo_path {
        Some(p) => Ok(p),
        None => Err(error_response(
            id,
            ErrorCode::Internal,
            &format!("{method} requires repo_path"),
        )),
    }
}

fn to_value<T: serde::Serialize>(v: T) -> crate::Result<serde_json::Value> {
    serde_json::to_value(v).map_err(|e| EngineError::Internal(e.to_string()))
}

fn error_response(id: u64, code: ErrorCode, msg: &str) -> Response {
    Response {
        id,
        result: None,
        error: Some(ErrorPayload {
            code,
            message: msg.to_string(),
        }),
    }
}

fn engine_error_to_payload(e: EngineError) -> ErrorPayload {
    let (code, message) = match &e {
        EngineError::NoIndex { .. } => (ErrorCode::NotIndexed, e.to_string()),
        EngineError::NeedsRebuild { .. } => (ErrorCode::NeedsRebuild, e.to_string()),
        EngineError::NotImplemented { .. } => (ErrorCode::NotImplemented, e.to_string()),
        _ => (ErrorCode::Internal, e.to_string()),
    };
    ErrorPayload { code, message }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::engine::tests::make_test_engine;
    use crate::ipc::{Request, RequestMethod, Response};

    #[tokio::test]
    async fn a_client_that_never_finishes_its_request_is_dropped() {
        use tokio::io::AsyncWriteExt;
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.write_all(&[0, 0]).await.unwrap(); // half a length header
        let err = read_request(&mut server, std::time::Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no complete request"), "{err}");
    }

    #[tokio::test]
    async fn server_responds_to_ping() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("ohara.sock");
        let engine = Arc::new(make_test_engine());
        let stop = tokio_util::sync::CancellationToken::new();
        let task = {
            let s = sock.clone();
            let stop2 = stop.clone();
            tokio::spawn(async move { serve_unix(engine, &s, stop2).await })
        };
        // Wait for the socket file to appear (up to 500 ms).
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let mut conn = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let req = Request {
            id: 1,
            repo_path: None,
            method: RequestMethod::Ping,
        };
        let body = serde_json::to_vec(&req).unwrap();
        crate::ipc::write_frame(&mut conn, &body).await.unwrap();
        let resp_body = crate::ipc::read_frame(&mut conn).await.unwrap();
        let resp: Response = serde_json::from_slice(&resp_body).unwrap();
        // result must be present and error must be absent for a ping.
        assert!(
            resp.result.is_some(),
            "ping should return a result: {resp:?}"
        );
        assert!(
            resp.error.is_none(),
            "ping must not return an error: {resp:?}"
        );
        stop.cancel();
        let _ = task.await;
    }

    #[tokio::test]
    async fn server_shutdown_stops_listener() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("ohara2.sock");
        let engine = Arc::new(make_test_engine());
        let stop = tokio_util::sync::CancellationToken::new();
        let task = {
            let s = sock.clone();
            let stop2 = stop.clone();
            tokio::spawn(async move { serve_unix(engine, &s, stop2).await })
        };
        // Wait for the socket file to appear (up to 500 ms).
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let mut conn = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let req = Request {
            id: 2,
            repo_path: None,
            method: RequestMethod::Shutdown,
        };
        let body = serde_json::to_vec(&req).unwrap();
        crate::ipc::write_frame(&mut conn, &body).await.unwrap();
        // Read the ack so the handler has flushed before the cancel propagates.
        let resp_body = crate::ipc::read_frame(&mut conn).await.unwrap();
        let resp: Response = serde_json::from_slice(&resp_body).unwrap();
        assert!(
            resp.result.is_some(),
            "shutdown ack must carry a result: {resp:?}"
        );
        // The listener task must terminate within 1 s of the Shutdown ack.
        let timeout = tokio::time::timeout(std::time::Duration::from_secs(1), task);
        let join_result = timeout
            .await
            .expect("server must stop within 1 s after Shutdown");
        join_result
            .expect("task must not panic")
            .expect("serve_unix must return Ok");
    }

    /// Shared helper: spin up a listener, send `req`, return the response,
    /// then cancel the listener.
    async fn round_trip(req: Request) -> Response {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("rt.sock");
        let engine = Arc::new(make_test_engine());
        let stop = tokio_util::sync::CancellationToken::new();
        let task = {
            let s = sock.clone();
            let stop2 = stop.clone();
            tokio::spawn(async move { serve_unix(engine, &s, stop2).await })
        };
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let mut conn = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let body = serde_json::to_vec(&req).unwrap();
        crate::ipc::write_frame(&mut conn, &body).await.unwrap();
        let resp_body = crate::ipc::read_frame(&mut conn).await.unwrap();
        let resp: Response = serde_json::from_slice(&resp_body).unwrap();
        stop.cancel();
        let _ = task.await;
        resp
    }

    #[tokio::test]
    async fn index_status_requires_repo_path() {
        // IndexStatus without a repo_path must return an internal error
        // (missing required parameter), not a NotImplemented.
        let req = Request {
            id: 10,
            repo_path: None,
            method: RequestMethod::IndexStatus,
        };
        let resp = round_trip(req).await;
        assert!(
            resp.result.is_none(),
            "IndexStatus without repo_path must not return a result: {resp:?}"
        );
        let err = resp
            .error
            .expect("IndexStatus without repo_path must return an error");
        assert_eq!(
            err.code,
            ErrorCode::Internal,
            "missing repo_path must produce internal error, got {:?}",
            err.code
        );
    }

    #[tokio::test]
    async fn index_tip_requires_repo_path() {
        let resp = round_trip(Request {
            id: 12,
            repo_path: None,
            method: RequestMethod::IndexTip,
        })
        .await;
        assert!(resp.result.is_none(), "no result expected: {resp:?}");
        let err = resp.error.expect("IndexTip without repo_path must error");
        assert_eq!(err.code, ErrorCode::Internal);
        assert!(err.message.contains("index_tip requires repo_path"));
    }

    #[tokio::test]
    async fn ensure_indexed_rejects_a_malformed_sha() {
        let resp = round_trip(Request {
            id: 13,
            repo_path: Some("/nonexistent/ohara-test-repo".into()),
            method: RequestMethod::EnsureIndexed {
                sha: "not-a-sha".into(),
            },
        })
        .await;
        assert!(resp.result.is_none(), "no result expected: {resp:?}");
        let err = resp.error.expect("malformed sha must error");
        assert_eq!(err.code, ErrorCode::InvalidRequest, "got {err:?}");
    }

    #[tokio::test]
    async fn metrics_returns_not_implemented_error() {
        let req = Request {
            id: 11,
            repo_path: None,
            method: RequestMethod::Metrics,
        };
        let resp = round_trip(req).await;
        assert!(
            resp.result.is_none(),
            "Metrics must not return a result: {resp:?}"
        );
        let err = resp.error.expect("Metrics must return an error");
        assert_eq!(
            err.code,
            ErrorCode::NotImplemented,
            "code must be not_implemented, got {:?}",
            err.code
        );
    }
}
