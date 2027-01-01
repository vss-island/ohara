//! `ohara daemon` subcommands: inspect and manage the daemon registry.

use anyhow::Result;
use clap::Subcommand;
use ohara_engine::client::{registry_path, Client};
use ohara_engine::ipc::{Request, RequestMethod};
use ohara_engine::registry::{DaemonRecord, Registry};
use tracing;

#[derive(Subcommand, Debug)]
pub enum DaemonAction {
    /// List all registered daemon records (including stale/dead entries).
    List,
    /// Show currently-alive, healthy daemons and their idle time.
    Status,
    /// Ask every alive daemon, whatever its home, to shut down. Each finishes a running index
    /// job first, then removes its own entry.
    Stop,
}

/// The data directory a daemon serves, for display.
fn home_label(record: &DaemonRecord) -> String {
    match &record.ohara_home {
        Some(home) => home.as_path().display().to_string(),
        None => "?".into(),
    }
}

pub async fn run(action: DaemonAction) -> Result<()> {
    let reg_path = registry_path().map_err(|e| anyhow::anyhow!("registry_path: {e}"))?;
    let reg = Registry::open(&reg_path).map_err(|e| anyhow::anyhow!("Registry::open: {e}"))?;

    match action {
        DaemonAction::List => {
            let all = reg.list().map_err(|e| anyhow::anyhow!("list: {e}"))?;
            println!("PID\tVERSION\tSTARTED\tHEALTH\tSOCKET\tHOME");
            for d in all {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    d.pid,
                    d.ohara_version,
                    d.started_at_unix,
                    d.last_health_unix,
                    d.socket_path.display(),
                    home_label(&d)
                );
            }
        }
        DaemonAction::Status => {
            let alive = reg
                .list_alive()
                .map_err(|e| anyhow::anyhow!("list_alive: {e}"))?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs();
            for d in alive {
                let last_heartbeat = now.saturating_sub(d.last_health_unix);
                println!(
                    "{}\t{}\tstarted_at={}\tlast_heartbeat={}s\thome={}",
                    d.pid,
                    d.ohara_version,
                    d.started_at_unix,
                    last_heartbeat,
                    home_label(&d)
                );
            }
        }
        DaemonAction::Stop => {
            let alive = reg
                .list_alive()
                .map_err(|e| anyhow::anyhow!("list_alive: {e}"))?;
            for d in alive {
                let req = Request {
                    id: 1,
                    repo_path: None,
                    method: RequestMethod::Shutdown,
                };
                // The daemon drops its own entry once it has stopped. Until
                // then a running index job must stay visible to `ohara index`.
                if let Err(e) = Client::connect(&d.socket_path).call(req).await {
                    tracing::warn!(
                        pid = d.pid,
                        error = %e,
                        "daemon shutdown call failed; leaving registry entry for stale-prune"
                    );
                }
            }
        }
    }
    Ok(())
}
