//! IPC socket accept loop and RPC request handlers.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::watch;
use tracing::{error, info, warn};

use crate::config::UserConfig;
use crate::git_ops;
use crate::sync::BranchState;
use crate::transport::{self, RepoStatusData, Request, Response};

use super::state::{TrackedRepo, build_status_data};
use super::{SharedDaemon, display_repo_label, sync_repo};

pub(crate) async fn socket_accept_loop(
    daemon: SharedDaemon,
    mut listener: transport::DaemonListener,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            result = transport::accept_connection(&mut listener, &daemon.paths.socket_path) => {
                match result {
                    Ok(stream) => {
                        let d = Arc::clone(&daemon);
                        tokio::spawn(async move {
                            if let Err(e) = handle_connection(d, stream).await {
                                warn!("connection handler error: {:#}", e);
                            }
                        });
                    }
                    Err(e) => {
                        error!("failed to accept connection: {}", e);
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    info!("socket accept loop shutting down");
                    return;
                }
            }
        }
    }
}

async fn handle_connection(
    daemon: SharedDaemon,
    mut stream: transport::DaemonStream,
) -> Result<()> {
    let request = match transport::recv_request(&mut stream).await {
        Ok(req) => req,
        Err(e) if is_eof(&e) => return Ok(()), // probe or client disconnected
        Err(e) => return Err(e),
    };

    let response = process_request(&daemon, request).await;

    transport::send_response(&mut stream, &response).await?;
    Ok(())
}

fn is_eof(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>()
            && io_err.kind() == std::io::ErrorKind::UnexpectedEof
        {
            return true;
        }
    }
    false
}

async fn process_request(daemon: &SharedDaemon, request: Request) -> Response {
    match request {
        Request::Status { repo_path, global } => {
            if global {
                handle_global_status(daemon).await
            } else {
                handle_status(daemon, repo_path).await
            }
        }
        Request::Sync { repo_path, all } => handle_sync(daemon, repo_path, all).await,
        Request::PromptCheck { repo_path } => handle_prompt_check(daemon, &repo_path).await,
        Request::ReloadConfig => handle_reload_config(daemon).await,
        Request::DaemonStatus => handle_daemon_status(daemon).await,
        Request::Shutdown => handle_shutdown(daemon).await,
    }
}

async fn handle_status(daemon: &SharedDaemon, repo_path: Option<String>) -> Response {
    let repo_path = match repo_path {
        Some(p) => p,
        None => {
            return Response::Error {
                message: "repo_path is required for non-global status".into(),
            };
        }
    };

    let repo_id = match resolve_repo_id_from_path(&repo_path) {
        Ok(id) => id,
        Err(e) => {
            return Response::Error {
                message: format!("failed to resolve repo: {}", e),
            };
        }
    };
    let repo_id_str = repo_id.to_string_lossy().to_string();

    let repos = daemon.repos.read().await;
    let config = daemon.config.get();

    match repos.get(&repo_id_str) {
        Some(tr) => {
            let data = build_status_data(tr, &config);
            Response::Status { data }
        }
        None => Response::Error {
            message: format!("repo not registered: {}", repo_path),
        },
    }
}

async fn handle_global_status(daemon: &SharedDaemon) -> Response {
    let repos = daemon.repos.read().await;
    let config = daemon.config.get();

    let mut result = Vec::with_capacity(repos.len());
    for tr in repos.values() {
        let total = tr.branches.len();
        let synced = tr.branches.values().filter(|b| b.state.is_synced()).count();
        let attention = total - synced;
        let diverged = tr
            .branches
            .values()
            .filter(|b| {
                matches!(
                    b.state,
                    BranchState::Diverged | BranchState::DivergedNotOwned
                )
            })
            .count();

        let disabled = config.is_repo_disabled(&tr.repo_id);
        let status_summary = if disabled {
            "disabled".to_string()
        } else if attention > 0 && attention == diverged {
            format!("{}/{} diverged", diverged, total)
        } else if attention > 0 {
            format!("{}/{} need attention", attention, total)
        } else {
            format!("{} synced", synced)
        };

        result.push(RepoStatusData {
            display_path: tr.display_path.clone(),
            status_summary,
            last_sync: tr.last_sync_wall.clone(),
        });
    }

    result.sort_by(|a, b| a.display_path.cmp(&b.display_path));
    Response::GlobalStatus { repos: result }
}

async fn handle_sync(daemon: &SharedDaemon, repo_path: Option<String>, all: bool) -> Response {
    if all {
        let repo_ids: Vec<String> = {
            let repos = daemon.repos.read().await;
            repos.keys().cloned().collect()
        };
        info!("⚡ cli sync requested (all repos)");
        for repo_id in &repo_ids {
            if let Err(e) = sync_repo(daemon, repo_id).await {
                repo_warn!(display_repo_label(repo_id), "sync error: {:#}", e);
            }
        }
        Response::Ok {
            message: format!("synced {} repos", repo_ids.len()),
        }
    } else if let Some(path) = repo_path {
        match resolve_repo_id_from_path(&path) {
            Ok(repo_id) => {
                let repo_id_str = repo_id.to_string_lossy().to_string();
                {
                    let repos = daemon.repos.read().await;
                    if !repos.contains_key(&repo_id_str) {
                        return Response::Error {
                            message: format!("repo not registered: {}", path),
                        };
                    }
                }
                repo_info!(display_repo_label(&path), "⚡ cli sync requested");
                let sync_events = match sync_repo(daemon, &repo_id_str).await {
                    Ok(evts) => evts,
                    Err(e) => {
                        return Response::Error {
                            message: format!("sync failed: {:#}", e),
                        };
                    }
                };
                let repos = daemon.repos.read().await;
                let config = daemon.config.get();
                match repos.get(&repo_id_str) {
                    Some(tr) => {
                        let data = build_status_data(tr, &config);
                        Response::SyncComplete {
                            data,
                            events: sync_events,
                        }
                    }
                    None => Response::Ok {
                        message: format!("synced {}", path),
                    },
                }
            }
            Err(e) => Response::Error {
                message: format!("failed to resolve repo: {}", e),
            },
        }
    } else {
        Response::Error {
            message: "repo_path required when --all is not set".into(),
        }
    }
}

/// Combined register + status for the prompt hook.
///
/// Ensures the repo is in repos.toml (writes if missing), reloads config,
/// then returns status. All in one RPC round-trip.
async fn handle_prompt_check(daemon: &SharedDaemon, repo_path: &str) -> Response {
    let path = Path::new(repo_path);

    let repo_id = match git_ops::discover_repo_id(path) {
        Ok(id) => id,
        Err(_) => {
            return Response::Error {
                message: "not a git repository".into(),
            };
        }
    };
    let repo_id_str = repo_id.to_string_lossy().to_string();

    let already_tracked = {
        let repos = daemon.repos.read().await;
        repos.contains_key(&repo_id_str)
    };

    if !already_tracked {
        // Don't auto-register or rewrite repos.toml on every prompt for a repo
        // that the user explicitly disabled.
        if daemon.config.get().is_repo_disabled(&repo_id_str) {
            return Response::Error {
                message: format!("repo is disabled: {}", repo_path),
            };
        }

        let id = repo_id_str.clone();
        if let Err(e) = UserConfig::update_repo(&daemon.paths, &id, |_| {}) {
            repo_warn!(repo_id_str, "failed to register: {:#}", e);
        }
        reload_config(daemon).await;
    }

    let resp = handle_status(daemon, Some(repo_id_str)).await;

    if !already_tracked && let Response::Status { mut data } = resp {
        data.newly_registered = true;
        return Response::Status { data };
    }

    resp
}

async fn handle_reload_config(daemon: &SharedDaemon) -> Response {
    reload_config(daemon).await;
    Response::Ok {
        message: "config reloaded".into(),
    }
}

/// Reload config from disk and sync in-memory repo tracking.
///
/// Called from: ReloadConfig RPC, PromptCheck, and the file watcher.
pub(crate) async fn reload_config(daemon: &SharedDaemon) {
    // Load and apply under the repos write lock so concurrent reloads (watcher,
    // prompt hook, RPC) serialize: otherwise a reload that read the file first
    // could publish its older config after a newer one.
    let mut repos = daemon.repos.write().await;
    let new_config = match UserConfig::load(&daemon.paths) {
        Ok(c) => c,
        Err(e) => {
            warn!("failed to reload config: {:#}", e);
            return;
        }
    };

    {
        for (repo_path, repo_cfg) in &new_config.repos {
            if repo_cfg
                .disabled
                .as_ref()
                .is_some_and(|d| d.is_repo_disabled())
            {
                continue;
            }
            if repos.contains_key(repo_path) {
                // Existing tracked repo: remote URLs and `.gitsitter.toml` are
                // refreshed during sync cycles, so avoid blocking under the write lock.
                continue;
            }
            let repo_id_path = PathBuf::from(repo_path);
            let display_path = git_ops::get_display_path(&repo_id_path)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| repo_path.clone());
            let remote_urls = git_ops::get_all_remote_urls(&repo_id_path).unwrap_or_default();
            repos.insert(
                repo_path.clone(),
                TrackedRepo::new(repo_path.clone(), display_path, remote_urls),
            );
            repo_info!(repo_path, "tracking new repo");
        }
        let to_remove: Vec<String> = repos
            .keys()
            .filter(|id| !new_config.repos.contains_key(*id))
            .cloned()
            .collect();
        for id in &to_remove {
            repo_info!(id, "untracking repo");
        }
        for id in to_remove {
            repos.remove(&id);
        }
    }

    daemon.config.replace(new_config);
    drop(repos);
    info!("config reloaded");
}

async fn handle_daemon_status(daemon: &SharedDaemon) -> Response {
    let uptime = daemon.start_time.elapsed();
    let repos = daemon.repos.read().await;
    let latest_version = daemon.latest_version.read().await.clone();
    Response::DaemonStatus {
        pid: std::process::id(),
        uptime_secs: uptime.as_secs(),
        repos_watched: repos.len(),
        latest_version,
    }
}

async fn handle_shutdown(daemon: &SharedDaemon) -> Response {
    info!("shutdown requested via socket");
    let _ = daemon.shutdown_tx.send(true);
    Response::Ok {
        message: "shutting down".into(),
    }
}

/// Resolve a user-provided path to a canonical repo_id.
fn resolve_repo_id_from_path(path: &str) -> Result<PathBuf> {
    git_ops::discover_repo_id(Path::new(path))
}
