//! Daemon sync loop and management.
//!
//! The daemon runs in the background, watches registered repos, and keeps
//! local branches in sync with their tracking remotes. It listens on a local
//! IPC endpoint for CLI requests and periodically runs sync cycles.
//!
//! All runtime state lives in memory. Config files are the source of truth for
//! which repos are tracked. No database is used.

/// Log macros that prefix messages with the canonical repo path (the .git dir).
/// This makes log output semi-structured and easy to filter by repo.
macro_rules! repo_info {
    ($repo:expr, $($arg:tt)*) => { tracing::info!("{} · {}", $repo, format_args!($($arg)*)) };
}
macro_rules! repo_warn {
    ($repo:expr, $($arg:tt)*) => { tracing::warn!("{} · {}", $repo, format_args!($($arg)*)) };
}
macro_rules! repo_error {
    ($repo:expr, $($arg:tt)*) => { tracing::error!("{} · {}", $repo, format_args!($($arg)*)) };
}

mod rpc;
mod state;
mod sync_engine;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::{Mutex, Notify, RwLock, Semaphore, watch};
use tracing::{info, warn};
use tracing_subscriber::fmt::writer::MakeWriterExt;

use crate::config::UserConfig;
use crate::forge::ForgeCache;
use crate::git_ops;
use crate::paths::Paths;
use crate::transport;

pub use state::{BackoffState, BranchRuntimeState, ConfigCell, Daemon, TrackedRepo};
pub use sync_engine::sync_repo;

pub(crate) use rpc::reload_config;

/// Maximum number of repositories synced concurrently by the background loop.
const MAX_CONCURRENT_SYNCS: usize = 4;

pub(crate) type SharedDaemon = Arc<Daemon>;

// ---------------------------------------------------------------------------
// Main entry point
// ---------------------------------------------------------------------------

/// Run the daemon. This is the main entry point called by `gitsitter daemon run`.
pub async fn run_daemon(paths: &Paths) -> Result<()> {
    // 1. Ensure directories exist
    paths.ensure_dirs()?;

    // 1b. Single-instance guard: acquire an exclusive non-blocking process lock
    // held through shutdown cleanup so concurrent starts cannot race on bind/unlink.
    let _daemon_lock = acquire_daemon_lock(&paths.daemon_pid)?;
    if transport::is_daemon_running(&paths.socket_path) {
        anyhow::bail!(
            "gitsitter daemon is already running (active endpoint at {})",
            paths.socket_path.display()
        );
    }

    // 2. Write PID file
    let pid = std::process::id();
    std::fs::write(&paths.daemon_pid, pid.to_string())
        .with_context(|| format!("failed to write PID file at {}", paths.daemon_pid.display()))?;

    // 3. Set up tracing — write to both stderr (for service managers) and daemon.log
    let log_dir = paths
        .daemon_log
        .parent()
        .expect("daemon_log has parent dir");
    let file_appender = tracing_appender::rolling::RollingFileAppender::builder()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("daemon.log")
        .max_log_files(1) // keep only today + yesterday; system journal is the primary log
        .build(log_dir)
        .expect("failed to create log appender");
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr.and(file_appender))
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .try_init();

    info!("gitsitter daemon starting (pid={})", pid);

    // 4. Load config
    let config = UserConfig::load(paths).context("failed to load config")?;
    info!("initialized config from {}", paths.config_file.display());

    // 5. Seed repos from config
    let mut repo_states: HashMap<String, TrackedRepo> = HashMap::new();
    for (repo_path, repo_cfg) in &config.repos {
        if repo_cfg
            .disabled
            .as_ref()
            .is_some_and(|d| d.is_repo_disabled())
        {
            continue;
        }
        let repo_id_path = PathBuf::from(repo_path);
        let display_path = git_ops::get_display_path(&repo_id_path)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| repo_path.clone());
        let remote_urls = git_ops::get_all_remote_urls(&repo_id_path).unwrap_or_default();
        repo_states.insert(
            repo_path.clone(),
            TrackedRepo::new(repo_path.clone(), display_path, remote_urls),
        );
    }
    let repo_count = repo_states.len();
    info!("loaded {} repos from config", repo_count);

    // 6. Shutdown channel (created early so it can be stored in Daemon)
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // 7. Build shared state
    let daemon = Arc::new(Daemon {
        paths: paths.clone(),
        config: ConfigCell::new(config),
        start_time: Instant::now(),
        repos: RwLock::new(repo_states),
        sync_notify: Notify::new(),
        shutdown_tx,
        forge_cache: ForgeCache::new(),
        latest_version: RwLock::new(crate::self_update::cached_update_available(paths)),
    });

    // 8. Remove stale endpoint if it exists
    transport::cleanup_endpoint(&paths.socket_path);

    // 9. Start listener
    let listener = transport::bind_listener(&paths.socket_path)?;
    info!("listening on {}", paths.socket_path.display());

    // 10. Spawn socket handler task
    let daemon_for_socket = Arc::clone(&daemon);
    let shutdown_rx_socket = shutdown_rx.clone();
    let socket_task = tokio::spawn(async move {
        rpc::socket_accept_loop(daemon_for_socket, listener, shutdown_rx_socket).await;
    });

    // 11. Spawn sync loop task
    let daemon_for_sync = Arc::clone(&daemon);
    let shutdown_rx_sync = shutdown_rx.clone();
    let sync_task = tokio::spawn(async move {
        sync_loop(daemon_for_sync, shutdown_rx_sync).await;
    });

    // 11b. Spawn file watcher task
    let daemon_for_watcher = Arc::clone(&daemon);
    let shutdown_rx_watcher = shutdown_rx.clone();
    let watcher_task = tokio::spawn(async move {
        crate::watcher::run(daemon_for_watcher, shutdown_rx_watcher).await;
    });

    // 11c. Spawn update check task (best-effort). Polls at startup and hourly;
    // `check_for_update` answers from its persisted state and only queries
    // GitHub when that is older than 24h, so the network cadence is daily.
    let daemon_for_update = Arc::clone(&daemon);
    let mut shutdown_rx_update = shutdown_rx.clone();
    let update_task = tokio::spawn(async move {
        // The first tick fires immediately, so the loop checks at startup.
        let mut interval = tokio::time::interval(Duration::from_secs(60 * 60));
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    match crate::self_update::check_for_update(&daemon_for_update.paths).await {
                        Ok(Some(v)) => {
                            info!("update available: {v}");
                            *daemon_for_update.latest_version.write().await = Some(v);
                        }
                        Ok(None) => {
                            *daemon_for_update.latest_version.write().await = None;
                        }
                        Err(e) => {
                            warn!("update check failed: {e:#}");
                        }
                    }
                }
                _ = shutdown_rx_update.changed() => {
                    if *shutdown_rx_update.borrow() { return; }
                }
            }
        }
    });

    // 12. Wait for shutdown signal
    let mut shutdown_rx_main = shutdown_rx.clone();
    wait_for_shutdown_signal(&mut shutdown_rx_main).await?;

    // 13. Signal shutdown to all tasks
    info!("shutting down...");
    let _ = daemon.shutdown_tx.send(true);

    // Give tasks a moment to finish
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        let _ = socket_task.await;
        let _ = sync_task.await;
        let _ = watcher_task.await;
        let _ = update_task.await;
    })
    .await;

    // 14. Cleanup: remove endpoint and PID file before releasing the process lock
    transport::cleanup_endpoint(&paths.socket_path);
    let _ = std::fs::remove_file(&paths.daemon_pid);
    drop(_daemon_lock);

    info!("daemon stopped cleanly");
    Ok(())
}

// ---------------------------------------------------------------------------
// Sync loop
// ---------------------------------------------------------------------------

async fn sync_loop(daemon: SharedDaemon, mut shutdown_rx: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_SYNCS));
    let mut in_flight: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = daemon.sync_notify.notified() => {
                // Immediate sync requested
            }
            Some(_) = in_flight.join_next(), if !in_flight.is_empty() => {
                // A background worker finished; pick up any remaining due repos immediately.
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }

        // Reap any other completed worker handles.
        while in_flight.try_join_next().is_some() {}

        // Check shutdown
        if *shutdown_rx.borrow() {
            break;
        }

        // Collect repos that are due for a sync (purely in-memory under read lock),
        // ordered least-recently-synced first (never-synced highest priority) so
        // busy repos cannot starve other repos across ticks.
        let repos_to_sync: Vec<(String, Arc<Mutex<()>>)> = {
            let repos = daemon.repos.read().await;
            let config = daemon.config.get();
            let mut due: Vec<(Option<Instant>, String, Arc<Mutex<()>>)> = Vec::new();

            for (repo_id, tracked) in repos.iter() {
                if tracked.is_in_sync() {
                    continue;
                }

                // Skip disabled repos
                if config.is_repo_disabled(repo_id) {
                    continue;
                }

                let refresh_interval =
                    config.effective_refresh_interval(repo_id, tracked.in_repo_config.as_ref());

                // sync_reason is set by CLI sync / watcher to bypass the timer
                let is_due = if tracked.sync_reason.is_some() {
                    true
                } else {
                    match tracked.last_sync {
                        None => true,
                        Some(last) => last.elapsed() >= refresh_interval,
                    }
                };

                if is_due {
                    due.push((
                        tracked.last_sync,
                        repo_id.clone(),
                        Arc::clone(&tracked.sync_lock),
                    ));
                }
            }
            due.sort_by_key(|(last_sync, _, _)| *last_sync);
            due.into_iter().map(|(_, id, lock)| (id, lock)).collect()
        };

        // Sync due repos concurrently up to MAX_CONCURRENT_SYNCS. Acquire the
        // semaphore permit before locking `sync_lock` so unstarted repos stay
        // unlocked (explicit `gitsitter sync` / `check --sync` can bypass a busy
        // background queue, and untracked repos are never queued).
        for (repo_id, lock) in repos_to_sync {
            let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                break;
            };
            let Ok(guard) = lock.try_lock_owned() else {
                continue;
            };
            let d = Arc::clone(&daemon);
            in_flight.spawn(async move {
                let _permit = permit;
                let _repo_guard = guard;
                if let Err(e) = sync_engine::sync_repo_inner(&d, &repo_id).await {
                    repo_warn!(repo_log_label(&repo_id), "sync error: {:#}", e);
                }
            });
        }
    }

    info!("sync loop shutting down");
    if !in_flight.is_empty() {
        // Give active background syncs a brief window to finish cleanly; abort
        // and join any stragglers so no git child outlives socket/lock cleanup.
        let drained = tokio::time::timeout(Duration::from_secs(4), async {
            while in_flight.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            in_flight.abort_all();
            while in_flight.join_next().await.is_some() {}
        }
    }
}

// ---------------------------------------------------------------------------
// Shared display / path helpers
// ---------------------------------------------------------------------------

pub(crate) fn display_repo_label(path: &str) -> String {
    strip_windows_device_prefix(path)
        .trim_end_matches(['\\', '/'])
        .to_string()
}

pub(crate) fn display_path_label(path: &Path) -> String {
    strip_windows_device_prefix(&path.display().to_string())
}

pub(crate) fn repo_log_label(repo_id: &str) -> String {
    display_repo_label(repo_id)
}

fn strip_windows_device_prefix(path: &str) -> String {
    path.strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('\\', "/")
}

/// Check whether another daemon process currently holds the exclusive daemon lock.
pub fn is_daemon_lock_held(daemon_pid: &Path) -> bool {
    let lock_path = daemon_pid.with_extension("lock");
    if !lock_path.exists() {
        return false;
    }
    acquire_daemon_lock(daemon_pid).is_err()
}

/// Acquire a non-blocking exclusive process lock beside `daemon_pid` so two
/// daemon starts cannot race past the socket check and unlink each other's endpoint.
fn acquire_daemon_lock(daemon_pid: &Path) -> Result<std::fs::File> {
    let lock_path = daemon_pid.with_extension("lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("failed to open daemon lock file: {}", lock_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock {
                anyhow::bail!(
                    "gitsitter daemon is already running (lock held on {})",
                    lock_path.display()
                );
            }
            return Err(err).context("failed to acquire daemon process lock");
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as _,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
        };
        if ok == 0 {
            anyhow::bail!(
                "gitsitter daemon is already running (lock held on {})",
                lock_path.display()
            );
        }
    }

    Ok(file)
}

async fn wait_for_shutdown_signal(shutdown_rx: &mut watch::Receiver<bool>) -> Result<()> {
    #[cfg(unix)]
    {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .context("failed to register SIGTERM handler")?;
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .context("failed to register SIGINT handler")?;

        tokio::select! {
            _ = sigterm.recv() => info!("received SIGTERM"),
            _ = sigint.recv() => info!("received SIGINT"),
            _ = shutdown_rx.changed() => info!("shutdown requested via socket"),
        }

        Ok(())
    }

    #[cfg(windows)]
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => info!("received Ctrl-C"),
            _ = shutdown_rx.changed() => info!("shutdown requested via socket"),
        }

        Ok(())
    }
}
