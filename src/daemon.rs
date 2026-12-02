//! Daemon sync loop and management.
//!
//! The daemon runs in the background, watches registered repos, and keeps
//! local branches in sync with their tracking remotes. It listens on a Unix
//! domain socket for CLI requests and periodically runs sync cycles.
//!
//! All runtime state lives in memory. Config.toml is the source of truth for
//! which repos are tracked. No SQLite database is used.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::{Mutex, Notify, RwLock, Semaphore, watch};
use tracing::{error, info, warn};

/// Log macros that prefix messages with the canonical repo path (the .git dir).
/// This makes log output semi-structured and easy to filter by repo.
macro_rules! repo_info {
    ($repo:expr, $($arg:tt)*) => { info!("{} · {}", $repo, format_args!($($arg)*)) };
}
macro_rules! repo_warn {
    ($repo:expr, $($arg:tt)*) => { warn!("{} · {}", $repo, format_args!($($arg)*)) };
}
macro_rules! repo_error {
    ($repo:expr, $($arg:tt)*) => { error!("{} · {}", $repo, format_args!($($arg)*)) };
}
use tracing_subscriber::fmt::writer::MakeWriterExt;

use crate::config::{InRepoConfig, UserConfig};
use crate::forge::ForgeCache;
use crate::git_ops::{self, HistoryRewrite, MergeAnalysis, PushResult};
use crate::paths::Paths;
use crate::sync::{ActionError, BranchInputs, BranchState, SyncAction, decide_branch_action};
use crate::transport::{
    self, BranchStatusData, RepoStatusData, Request, Response, StatusData, SyncEvent,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Default timeout for git CLI commands (seconds).
const GIT_TIMEOUT_SECS: u64 = 30;

/// Initial backoff duration for fetch/push failures.
const INITIAL_BACKOFF_SECS: u64 = 30;

/// Maximum backoff duration (1 hour).
const MAX_BACKOFF_SECS: u64 = 3600;

/// Maximum number of repositories synced concurrently by the background loop.
const MAX_CONCURRENT_SYNCS: usize = 4;

// ---------------------------------------------------------------------------
// Daemon state
// ---------------------------------------------------------------------------

/// Shared daemon state, held behind an `Arc` so multiple tasks can access it.
pub struct Daemon {
    pub paths: Paths,
    pub config: ConfigCell,
    pub start_time: Instant,
    pub repos: RwLock<HashMap<String, TrackedRepo>>,
    pub sync_notify: Notify,
    pub shutdown_tx: watch::Sender<bool>,
    pub forge_cache: ForgeCache,
    /// Latest available version if newer than current, checked periodically.
    pub latest_version: RwLock<Option<String>>,
}

/// The current config, handed out as cheap immutable snapshots.
///
/// A plain (non-async) lock held only for the `Arc` clone or swap, so it is
/// never held across an `.await` and cannot form a lock-order cycle with
/// `Daemon::repos`. The tokio `RwLock` this replaces deadlocked the daemon (#29):
/// a sync held `config.read()` across fetches and `repos` locks while a
/// reload's queued `config.write()` stalled a status request that held `repos`.
pub struct ConfigCell(std::sync::RwLock<Arc<UserConfig>>);

impl ConfigCell {
    pub fn new(config: UserConfig) -> Self {
        Self(std::sync::RwLock::new(Arc::new(config)))
    }

    pub fn get(&self) -> Arc<UserConfig> {
        Arc::clone(&self.0.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn replace(&self, config: UserConfig) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(config);
    }
}

/// In-memory tracking info for a single repo.
pub struct TrackedRepo {
    pub repo_id: String,
    pub display_path: String,
    /// Map of remote_name -> URL for all git remotes.
    pub remote_urls: HashMap<String, String>,
    /// Cached `.gitsitter.toml` settings (refreshed on startup, reload, and sync).
    pub in_repo_config: Option<InRepoConfig>,
    pub last_sync: Option<Instant>,
    pub last_sync_wall: Option<String>,
    pub sync_reason: Option<String>,
    pub sync_lock: Arc<Mutex<()>>,
    pub backoff: BackoffState,
    pub branches: HashMap<String, BranchRuntimeState>,
}

/// Runtime state for a single branch, kept in memory only.
#[derive(Debug, Clone)]
pub struct BranchRuntimeState {
    pub state: BranchState,
    pub upstream: Option<String>,
    pub last_pull_at: Option<String>,
    pub last_push_at: Option<String>,
    pub local_oid: Option<String>,
    pub remote_oid: Option<String>,
    pub error_message: Option<String>,
}

/// Backoff state for a repo's network operations.
pub struct BackoffState {
    /// Per-remote fetch backoff (covers auth/network failures).
    pub fetch_backoff_until: Option<Instant>,
    pub fetch_consecutive_failures: u32,
    /// Per-ref push backoff (covers push rejections).
    pub per_ref_backoff: HashMap<String, (Instant, u32)>,
}

impl BackoffState {
    fn new() -> Self {
        Self {
            fetch_backoff_until: None,
            fetch_consecutive_failures: 0,
            per_ref_backoff: HashMap::new(),
        }
    }

    fn should_skip_fetch(&self) -> bool {
        self.fetch_backoff_until
            .map(|until| Instant::now() < until)
            .unwrap_or(false)
    }

    fn record_fetch_failure(&mut self) {
        self.fetch_consecutive_failures += 1;
        let secs = std::cmp::min(
            INITIAL_BACKOFF_SECS * 2u64.saturating_pow(self.fetch_consecutive_failures - 1),
            MAX_BACKOFF_SECS,
        );
        self.fetch_backoff_until = Some(Instant::now() + Duration::from_secs(secs));
    }

    fn reset_fetch_backoff(&mut self) {
        self.fetch_backoff_until = None;
        self.fetch_consecutive_failures = 0;
    }

    fn should_skip_push(&self, ref_name: &str) -> bool {
        self.per_ref_backoff
            .get(ref_name)
            .map(|(until, _)| Instant::now() < *until)
            .unwrap_or(false)
    }

    fn record_push_failure(&mut self, ref_name: &str) {
        let (_, count) = self
            .per_ref_backoff
            .entry(ref_name.to_string())
            .or_insert((Instant::now(), 0));
        *count += 1;
        let secs = std::cmp::min(
            INITIAL_BACKOFF_SECS * 2u64.saturating_pow(*count - 1),
            MAX_BACKOFF_SECS,
        );
        let entry = self.per_ref_backoff.get_mut(ref_name).unwrap();
        entry.0 = Instant::now() + Duration::from_secs(secs);
    }

    fn reset_push_backoff(&mut self, ref_name: &str) {
        self.per_ref_backoff.remove(ref_name);
    }
}

type SharedDaemon = Arc<Daemon>;

impl TrackedRepo {
    pub fn new(
        repo_id: String,
        display_path: String,
        remote_urls: HashMap<String, String>,
    ) -> Self {
        let in_repo_config = InRepoConfig::load(Path::new(&display_path)).ok().flatten();
        Self {
            repo_id,
            display_path,
            remote_urls,
            in_repo_config,
            last_sync: None,
            last_sync_wall: None,
            sync_reason: None,
            sync_lock: Arc::new(Mutex::new(())),
            backoff: BackoffState::new(),
            branches: HashMap::new(),
        }
    }

    /// True if a sync cycle is currently executing for this repo.
    pub fn is_in_sync(&self) -> bool {
        self.sync_lock.try_lock().is_err()
    }

    fn set_branch(&mut self, name: &str, state: BranchRuntimeState) {
        self.branches.insert(name.to_string(), state);
    }
}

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

    // 5. Seed repos from config.toml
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
        socket_accept_loop(daemon_for_socket, listener, shutdown_rx_socket).await;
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
// Socket handling
// ---------------------------------------------------------------------------

async fn socket_accept_loop(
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
        // Collect all repo IDs, then sync each one.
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
                // Check that the repo is registered.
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
                // Return full status + events after sync.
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
/// Ensures the repo is in config.toml (writes if missing), reloads config,
/// then returns status. All in one RPC round-trip.
async fn handle_prompt_check(daemon: &SharedDaemon, repo_path: &str) -> Response {
    let path = Path::new(repo_path);

    // Discover canonical repo_id
    let repo_id = match git_ops::discover_repo_id(path) {
        Ok(id) => id,
        Err(_) => {
            // Not a git repo — just return error, don't spam logs
            return Response::Error {
                message: "not a git repository".into(),
            };
        }
    };
    let repo_id_str = repo_id.to_string_lossy().to_string();

    // Check if already tracked — skip config write if so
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

        // Write to repos.toml under lock and reload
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

    // Sync in-memory repos with new config
    {
        // Add new repos from config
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
        // Remove repos no longer in config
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

// ---------------------------------------------------------------------------
// Status building (from in-memory state)
// ---------------------------------------------------------------------------

fn build_status_data(tr: &TrackedRepo, config: &UserConfig) -> StatusData {
    // Collect untrusted and disabled remote names for status warnings
    let mut untrusted_remotes = Vec::new();
    let mut untrusted_hosts = Vec::new();
    let mut disabled_remotes = Vec::new();
    for (remote_name, remote_url) in &tr.remote_urls {
        if !config.is_remote_trusted(remote_url) {
            untrusted_remotes.push(remote_name.clone());
            if let Some(host) = crate::config::extract_host(remote_url)
                && !untrusted_hosts.contains(&host)
            {
                untrusted_hosts.push(host);
            }
        }
        if config.is_remote_disabled(&tr.repo_id, remote_name) {
            disabled_remotes.push(remote_name.clone());
        }
    }
    untrusted_remotes.sort();
    untrusted_hosts.sort();
    disabled_remotes.sort();

    let mut branches: Vec<BranchStatusData> = tr
        .branches
        .iter()
        .map(|(name, bs)| BranchStatusData {
            name: name.clone(),
            upstream: bs.upstream.clone(),
            status: bs.state.clone(),
            last_action: format_last_action(bs.last_pull_at.as_deref(), bs.last_push_at.as_deref()),
            error_message: if matches!(bs.state, BranchState::Failed(_)) {
                bs.error_message.clone()
            } else {
                None
            },
        })
        .collect();
    branches.sort_by(|a, b| a.name.cmp(&b.name));

    StatusData {
        repo_id: tr.repo_id.clone(),
        display_path: tr.display_path.clone(),
        last_sync: tr.last_sync_wall.clone(),
        branches,
        untrusted_remotes,
        untrusted_hosts,
        disabled_remotes,
        remote_urls: tr.remote_urls.clone(),
        newly_registered: false,
    }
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
                if let Err(e) = sync_repo_inner(&d, &repo_id).await {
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
// Per-repo sync
// ---------------------------------------------------------------------------

/// Sync a repo, waiting for any in-flight sync on the same repo to finish first.
/// Used by explicit CLI `sync` / `check --sync` and tests so the caller always
/// observes a completed sync.
pub async fn sync_repo(daemon: &SharedDaemon, repo_id: &str) -> Result<Vec<SyncEvent>> {
    let lock = {
        let repos = daemon.repos.read().await;
        match repos.get(repo_id) {
            Some(tr) => Arc::clone(&tr.sync_lock),
            None => return Ok(vec![]),
        }
    };
    let _guard = lock.lock().await;
    sync_repo_inner(daemon, repo_id).await
}

/// Defer a repo that can't be synced right now to its next scheduled refresh.
/// Clears `sync_reason` too: a pending reason makes the repo due on every 1s
/// tick, which for a missing repo meant a warning per second, forever.
async fn mark_skipped(daemon: &SharedDaemon, repo_id: &str) {
    let mut repos = daemon.repos.write().await;
    if let Some(tr) = repos.get_mut(repo_id) {
        tr.last_sync = Some(Instant::now());
        tr.sync_reason = None;
    }
}

async fn sync_repo_inner(daemon: &SharedDaemon, repo_id: &str) -> Result<Vec<SyncEvent>> {
    let sync_start = Instant::now();
    let repo_path = PathBuf::from(repo_id);
    let repo_label = repo_log_label(repo_id);
    let mut had_activity = false;
    let mut events: Vec<SyncEvent> = Vec::new();

    // Skip if repo was untracked/purged before this worker started
    if !daemon.repos.read().await.contains_key(repo_id) {
        return Ok(events);
    }

    // 1. Check repo exists
    if !repo_path.exists() {
        repo_warn!(repo_label, "repo path missing");
        mark_skipped(daemon, repo_id).await;
        return Ok(events);
    }

    // 2. Check for in-progress operations
    if git_ops::is_operation_in_progress(&repo_path) {
        // Skip silently — user is mid-operation
        mark_skipped(daemon, repo_id).await;
        return Ok(events);
    }

    // Load config and determine modes
    let config = daemon.config.get();

    // Skip disabled repos
    if config.is_repo_disabled(repo_id) {
        drop(config);
        mark_skipped(daemon, repo_id).await;
        return Ok(events);
    }

    // Refresh remote URLs and in-repo `.gitsitter.toml` on every sync cycle so
    // stale cached values don't cause incorrect trust checks, status output, or
    // refresh intervals (#8), without doing disk I/O every second in sync_loop.
    let remote_urls = {
        let fresh_urls = git_ops::get_all_remote_urls(Path::new(repo_id)).unwrap_or_default();
        let display_path_for_irc = {
            let repos = daemon.repos.read().await;
            repos.get(repo_id).map(|tr| tr.display_path.clone())
        };
        let fresh_irc = display_path_for_irc.and_then(|dp| {
            InRepoConfig::load(Path::new(&dp)).unwrap_or_else(|e| {
                repo_warn!(repo_label, "failed to load .gitsitter.toml: {:#}", e);
                None
            })
        });
        let mut repos = daemon.repos.write().await;
        if let Some(tr) = repos.get_mut(repo_id) {
            if fresh_urls != tr.remote_urls {
                tr.remote_urls = fresh_urls.clone();
            }
            tr.in_repo_config = fresh_irc;
            fresh_urls
        } else {
            fresh_urls
        }
    };

    let git_path = config.global.git_path.clone();
    let git_path_ref = git_path.as_deref();

    // 3. Discover worktrees (needed for fetch working dir)
    let worktrees = git_ops::list_worktrees(&repo_path).unwrap_or_default();

    // 4. List branches (needed to determine remotes for fetch)
    let branches = git_ops::list_branches(&repo_path).unwrap_or_default();

    // 5. Fetch all trusted, non-disabled remotes
    {
        let skip_fetch = {
            let repos = daemon.repos.read().await;
            repos
                .get(repo_id)
                .map(|tr| tr.backoff.should_skip_fetch())
                .unwrap_or(false)
        };

        if !skip_fetch {
            // Determine the work directory for fetch (use the main worktree or repo path)
            let fetch_path = worktrees
                .first()
                .map(|wt| PathBuf::from(&wt.path))
                .unwrap_or_else(|| repo_path.clone());

            // Collect unique remotes from all tracked branches,
            // filtering out untrusted and disabled remotes.
            let mut remotes: Vec<String> = branches
                .iter()
                .filter(|b| b.upstream_name.is_some())
                .map(|b| b.remote.clone())
                .collect::<HashSet<_>>()
                .into_iter()
                .filter(|remote_name| {
                    is_remote_allowed(&config, repo_id, &remote_urls, remote_name)
                })
                .collect();
            if remotes.is_empty() && !remote_urls.is_empty() {
                // Only add "origin" fallback if there are actual remotes configured
                if remote_urls.contains_key("origin")
                    && is_remote_allowed(&config, repo_id, &remote_urls, "origin")
                {
                    remotes.push("origin".to_string());
                }
            }

            if !remotes.is_empty() {
                let mut any_success = false;
                for remote in &remotes {
                    match git_ops::git_fetch(&fetch_path, remote, git_path_ref, GIT_TIMEOUT_SECS)
                        .await
                    {
                        Ok(()) => {
                            any_success = true;
                        }
                        Err(e) => {
                            repo_warn!(repo_label, "fetch failed for remote {}: {:#}", remote, e);
                        }
                    }
                }

                if any_success {
                    events.push(SyncEvent::Fetch {
                        remotes: remotes.clone(),
                    });
                    let mut repos = daemon.repos.write().await;
                    if let Some(tr) = repos.get_mut(repo_id) {
                        tr.backoff.reset_fetch_backoff();
                    }
                } else {
                    let mut repos = daemon.repos.write().await;
                    if let Some(tr) = repos.get_mut(repo_id) {
                        tr.backoff.record_fetch_failure();
                    }
                    // Continue anyway — we can still process local state
                }
            }
        }
    }

    // Re-read worktrees, occupancy, and branches after fetch so remote_oid
    // reflects the freshly fetched remote tracking refs (FastForwardRef) and
    // any branch checked out during the fetch isn't updated via update-ref.
    // If occupancy discovery fails, skip mutations rather than acting on stale data.
    let worktrees = match git_ops::list_worktrees(&repo_path) {
        Ok(wts) => wts,
        Err(e) => {
            repo_warn!(
                repo_label,
                "failed to refresh worktrees after fetch, skipping branch updates: {:#}",
                e
            );
            return Ok(events);
        }
    };
    let occupancy = git_ops::branch_occupancy_from(&worktrees);
    let branches = git_ops::list_branches(&repo_path).unwrap_or(branches);

    // Build a set of canonical branches per (remote, remote_ref) pair,
    // excluding branches whose remote is disabled or untrusted.
    // If multiple local branches track the same remote ref, the one whose
    // local name matches the remote ref is canonical; the rest are skipped.
    // If none match by name, skip all of them (ambiguous).
    let canonical: HashSet<usize> = {
        let mut by_target: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
        for (i, b) in branches.iter().enumerate() {
            if b.upstream_name.is_some()
                && is_remote_allowed(&config, repo_id, &remote_urls, &b.remote)
            {
                by_target
                    .entry((&b.remote, &b.remote_ref))
                    .or_default()
                    .push(i);
            }
        }
        let mut set = HashSet::new();
        for ((remote, remote_ref), indices) in &by_target {
            if indices.len() == 1 {
                set.insert(indices[0]);
            } else {
                // Multiple locals track the same remote ref — pick the one whose name matches
                if let Some(&canon) = indices.iter().find(|&&i| branches[i].name == *remote_ref) {
                    set.insert(canon);
                    for &i in indices {
                        if i != canon {
                            repo_info!(
                                repo_label,
                                "skipping :{} — also tracks {}/{} which is canonical via :{}",
                                branches[i].name,
                                remote,
                                remote_ref,
                                branches[canon].name
                            );
                        }
                    }
                } else {
                    // No name match — ambiguous, skip all
                    for &i in indices {
                        repo_warn!(
                            repo_label,
                            "skipping :{} — multiple branches track {}/{} with no name match",
                            branches[i].name,
                            remote,
                            remote_ref
                        );
                    }
                }
            }
        }
        set
    };

    let mut seen_branches: HashSet<String> = HashSet::new();

    for (branch_idx, branch) in branches.iter().enumerate() {
        if !canonical.contains(&branch_idx) {
            continue;
        }

        // Only process branches with upstreams
        let upstream_name = match &branch.upstream_name {
            Some(u) => u.clone(),
            None => continue,
        };

        seen_branches.insert(branch.name.clone());

        // 5a. Analyze merge status
        let analysis = match git_ops::analyze_merge(&repo_path, &branch.name) {
            Ok(a) => a,
            Err(e) => {
                repo_warn!(
                    repo_label,
                    "merge analysis failed for :{}: {:#}",
                    branch.name,
                    e
                );
                continue;
            }
        };

        let ref_name = format!("refs/heads/{}", branch.name);

        // Gather inputs for the pure decision function.
        // Only scan the worktree for dirtiness / in-progress ops when a
        // fast-forward merge into that checked-out worktree is actually needed.
        let is_checked_out = occupancy.contains_key(&branch.name);
        let is_worktree_dirty = if is_checked_out && matches!(analysis, MergeAnalysis::FastForward)
        {
            let wt_path = PathBuf::from(occupancy.get(&branch.name).unwrap());
            // A commit/rebase/merge in progress in that worktree must block the
            // ff-merge just like uncommitted changes do.
            git_ops::is_worktree_operation_in_progress(&wt_path)
                || git_ops::is_worktree_dirty(&wt_path).unwrap_or(true)
        } else {
            false
        };

        let branch_remote_url = remote_urls.get(&branch.remote).map(|s| s.as_str());
        let is_owner = if matches!(
            analysis,
            MergeAnalysis::LocalAhead | MergeAnalysis::Diverged
        ) {
            git_ops::is_branch_owned_by_user_with_forge(
                &repo_path,
                &branch.name,
                &branch.remote_ref,
                branch_remote_url,
                &daemon.forge_cache,
            )
            .await
            .unwrap_or(false)
        } else {
            false
        };
        let is_merge_of_remote = if matches!(analysis, MergeAnalysis::LocalAhead) && !is_owner {
            git_ops::is_local_merge_of_remote(&repo_path, &branch.name).unwrap_or(false)
        } else {
            false
        };
        let push_backoff_active = {
            let repos = daemon.repos.read().await;
            repos
                .get(repo_id)
                .map(|tr| tr.backoff.should_skip_push(&ref_name))
                .unwrap_or(false)
        };
        // History-rewrite detection is only meaningful (and only paid for) on an
        // owned divergence: it distinguishes a rebase/squash from plain concurrent
        // divergence, and whether the remote also advanced past the old tip.
        let rewrite = if matches!(analysis, MergeAnalysis::Diverged) && is_owner {
            git_ops::detect_history_rewrite(&repo_path, &branch.name)
                .unwrap_or(HistoryRewrite::None)
        } else {
            HistoryRewrite::None
        };

        let analysis_str = format!("{:?}", analysis);
        let inputs = BranchInputs {
            analysis,
            is_checked_out,
            is_worktree_dirty,
            is_owner,
            is_merge_of_remote,
            push_backoff_active,
            rewrite: rewrite.clone(),
        };
        let action = decide_branch_action(&inputs);

        // 5b. Execute the decided action into a single outcome, then apply that
        // outcome (state write, backoff, event) in one place below. This keeps
        // the executor free of repeated lock/set_branch/event boilerplate.
        let outcome = execute_action(
            &repo_path,
            &repo_label,
            branch,
            &action,
            &occupancy,
            &worktrees,
            &upstream_name,
            &ref_name,
            git_path_ref,
            &rewrite,
        )
        .await;

        let Some(outcome) = outcome else { continue };

        if outcome.had_activity {
            had_activity = true;
        }

        let timestamp = if outcome.mark_pull || outcome.mark_push {
            Some(chrono::Utc::now().to_rfc3339())
        } else {
            None
        };

        {
            let mut repos = daemon.repos.write().await;
            if let Some(tr) = repos.get_mut(repo_id) {
                match outcome.backoff {
                    BackoffOp::None => {}
                    BackoffOp::ResetPush => tr.backoff.reset_push_backoff(&ref_name),
                    BackoffOp::RecordPush => tr.backoff.record_push_failure(&ref_name),
                    BackoffOp::RecordFetch => tr.backoff.record_fetch_failure(),
                }
                let (prev_pull, prev_push) = tr
                    .branches
                    .get(&branch.name)
                    .map(|b| (b.last_pull_at.clone(), b.last_push_at.clone()))
                    .unwrap_or((None, None));
                tr.set_branch(
                    &branch.name,
                    BranchRuntimeState {
                        state: outcome.state.clone(),
                        upstream: if outcome.state == BranchState::UpstreamGone {
                            None
                        } else {
                            Some(upstream_name.clone())
                        },
                        last_pull_at: if outcome.mark_pull {
                            timestamp.clone()
                        } else {
                            prev_pull
                        },
                        last_push_at: if outcome.mark_push {
                            timestamp.clone()
                        } else {
                            prev_push
                        },
                        local_oid: outcome.local_oid.clone(),
                        remote_oid: outcome.remote_oid.clone(),
                        error_message: outcome.error_message.clone(),
                    },
                );
            }
        }

        if outcome.emit_event {
            events.push(SyncEvent::Branch {
                branch: branch.name.clone(),
                analysis: analysis_str.clone(),
                sync_action: action.label().to_string(),
                rewrite: outcome.rewrite_label.clone(),
                status: outcome.state.status_str().to_string(),
                detail: outcome.detail.clone(),
            });
        }
    }

    // 6. Prune deleted / untracked / disabled branches and update sync timestamp
    let now_wall = chrono::Utc::now().to_rfc3339();
    let reason = {
        let mut repos = daemon.repos.write().await;
        let reason = repos.get(repo_id).and_then(|tr| tr.sync_reason.clone());
        if let Some(tr) = repos.get_mut(repo_id) {
            tr.branches.retain(|name, _| seen_branches.contains(name));
            tr.last_sync = Some(Instant::now());
            tr.last_sync_wall = Some(now_wall);
            tr.sync_reason = None;
        }
        reason
    };

    let elapsed = sync_start.elapsed();
    let remote_count = remote_urls.len();
    let branch_count = branches.len();
    let summary = format!("{} remote(s), {} branch(es)", remote_count, branch_count);
    match reason {
        Some(r) if had_activity => repo_info!(
            repo_label,
            "✅ sync completed in {:.1?}, {} ({})",
            elapsed,
            summary,
            r
        ),
        Some(r) => repo_info!(
            repo_label,
            "• scan completed in {:.1?}, {} ({})",
            elapsed,
            summary,
            r
        ),
        None if had_activity => repo_info!(
            repo_label,
            "✅ sync completed in {:.1?}, {} (scheduled)",
            elapsed,
            summary
        ),
        None => repo_info!(
            repo_label,
            "• scheduled scan completed in {:.1?}, {}",
            elapsed,
            summary
        ),
    }

    Ok(events)
}

// ---------------------------------------------------------------------------
// Action executor
// ---------------------------------------------------------------------------

/// A backoff bookkeeping operation to apply after an action runs.
enum BackoffOp {
    None,
    ResetPush,
    RecordPush,
    RecordFetch,
}

/// The result of executing a single branch's [`SyncAction`]: the new observable
/// state plus everything the caller needs to record it once.
struct BranchOutcome {
    state: BranchState,
    local_oid: Option<String>,
    remote_oid: Option<String>,
    error_message: Option<String>,
    detail: String,
    rewrite_label: Option<String>,
    mark_pull: bool,
    mark_push: bool,
    had_activity: bool,
    backoff: BackoffOp,
    emit_event: bool,
}

impl BranchOutcome {
    /// A held state: no write performed, detail/message derived from the state.
    fn held(state: BranchState, local_oid: String, remote_oid: Option<String>) -> Self {
        let detail = state.hold_detail().to_string();
        let error_message = state.hold_message().map(|s| s.to_string());
        Self {
            state,
            local_oid: Some(local_oid),
            remote_oid,
            error_message,
            detail,
            rewrite_label: None,
            mark_pull: false,
            mark_push: false,
            had_activity: false,
            backoff: BackoffOp::None,
            emit_event: true,
        }
    }
}

/// A failed push outcome. Push failures record state + backoff but, matching the
/// daemon's long-standing behavior, do not emit a sync event.
fn push_failure(
    branch: &git_ops::RepoBranch,
    err: ActionError,
    message: String,
    backoff: BackoffOp,
) -> BranchOutcome {
    BranchOutcome {
        state: BranchState::Failed(err),
        local_oid: Some(branch.local_oid.clone()),
        remote_oid: branch.remote_oid.clone(),
        error_message: Some(message),
        detail: "push failed".to_string(),
        rewrite_label: None,
        mark_pull: false,
        mark_push: false,
        had_activity: false,
        backoff,
        emit_event: false,
    }
}

/// Execute the decided action for a single branch, performing any git side
/// effects and returning the outcome to record. Returns `None` when there is
/// nothing to record (silent skip).
#[allow(clippy::too_many_arguments)]
async fn execute_action(
    repo_path: &Path,
    repo_label: &str,
    branch: &git_ops::RepoBranch,
    action: &SyncAction,
    occupancy: &HashMap<String, String>,
    worktrees: &[git_ops::WorktreeInfo],
    upstream_name: &str,
    ref_name: &str,
    git_path_ref: Option<&str>,
    rewrite: &HistoryRewrite,
) -> Option<BranchOutcome> {
    match action {
        SyncAction::SkipPushBackoff => None,

        SyncAction::Noop => Some(BranchOutcome {
            state: BranchState::Synced,
            local_oid: Some(branch.local_oid.clone()),
            remote_oid: branch.remote_oid.clone(),
            error_message: None,
            detail: "up to date".to_string(),
            rewrite_label: None,
            mark_pull: false,
            mark_push: false,
            had_activity: false,
            backoff: BackoffOp::None,
            emit_event: true,
        }),

        SyncAction::Hold(state) => {
            match state {
                BranchState::UpstreamGone => {
                    repo_info!(repo_label, "upstream gone :{}", branch.name)
                }
                BranchState::DirtyWorktree => {
                    repo_info!(repo_label, "skipping ff :{} — worktree dirty", branch.name)
                }
                BranchState::DivergedNotOwned | BranchState::Diverged => {
                    repo_warn!(repo_label, "diverged :{}", branch.name)
                }
                BranchState::HistoryRewritten => repo_info!(
                    repo_label,
                    "history rewritten (remote unchanged) :{}",
                    branch.name
                ),
                BranchState::HistoryRewrittenRemoteAdvanced => repo_info!(
                    repo_label,
                    "history rewritten (remote advanced) :{}",
                    branch.name
                ),
                _ => {}
            }
            // The upstream ref is gone, so there is no meaningful remote oid.
            let remote_oid = if *state == BranchState::UpstreamGone {
                None
            } else {
                branch.remote_oid.clone()
            };
            let mut out = BranchOutcome::held(state.clone(), branch.local_oid.clone(), remote_oid);
            // Surface the rewrite classification for divergence-derived states.
            if matches!(
                state,
                BranchState::Diverged
                    | BranchState::HistoryRewritten
                    | BranchState::HistoryRewrittenRemoteAdvanced
            ) {
                out.rewrite_label = Some(format!("{:?}", rewrite));
            }
            Some(out)
        }

        SyncAction::FastForwardMerge => {
            let remote_oid = branch.remote_oid.clone()?;
            let wt_path = occupancy.get(&branch.name)?;
            let wt_path_buf = PathBuf::from(wt_path);
            // Revalidate HEAD right before merging so a branch switch since
            // occupancy discovery cannot fast-forward the wrong branch.
            if !git_ops::is_worktree_on_branch(&wt_path_buf, &branch.name) {
                repo_info!(
                    repo_label,
                    "skipping ff-merge :{} — worktree HEAD changed",
                    branch.name
                );
                return None;
            }
            match git_ops::git_ff_merge(&wt_path_buf, upstream_name, git_path_ref, GIT_TIMEOUT_SECS)
                .await
            {
                Ok(()) => {
                    repo_info!(repo_label, "ff-merged :{}", branch.name);
                    Some(BranchOutcome {
                        state: BranchState::Synced,
                        local_oid: Some(remote_oid.clone()),
                        remote_oid: Some(remote_oid),
                        error_message: None,
                        detail: "fast-forwarded".to_string(),
                        rewrite_label: None,
                        mark_pull: true,
                        mark_push: false,
                        had_activity: true,
                        backoff: BackoffOp::None,
                        emit_event: true,
                    })
                }
                Err(e) => {
                    repo_warn!(repo_label, "ff-merge failed :{}: {:#}", branch.name, e);
                    Some(BranchOutcome {
                        state: BranchState::Failed(ActionError::Other),
                        local_oid: Some(branch.local_oid.clone()),
                        remote_oid: Some(remote_oid),
                        error_message: Some(format!("{:#}", e)),
                        detail: "fast-forward failed".to_string(),
                        rewrite_label: None,
                        mark_pull: false,
                        mark_push: false,
                        had_activity: false,
                        backoff: BackoffOp::None,
                        emit_event: true,
                    })
                }
            }
        }

        SyncAction::FastForwardRef => {
            let remote_oid = branch.remote_oid.clone()?;
            // Guard against the branch becoming checked out in a worktree
            // since the post-fetch occupancy scan.
            let now_checked_out = git_ops::branch_occupancy(repo_path)
                .map(|occ| occ.contains_key(&branch.name))
                .unwrap_or(true);
            if now_checked_out {
                repo_info!(
                    repo_label,
                    "skipping update-ref :{} — branch is now checked out",
                    branch.name
                );
                return None;
            }
            match git_ops::git_update_ref(
                repo_path,
                ref_name,
                &remote_oid,
                &branch.local_oid,
                git_path_ref,
                GIT_TIMEOUT_SECS,
            )
            .await
            {
                Ok(()) => {
                    repo_info!(repo_label, "update-ref :{}", branch.name);
                    Some(BranchOutcome {
                        state: BranchState::Synced,
                        local_oid: Some(remote_oid.clone()),
                        remote_oid: Some(remote_oid),
                        error_message: None,
                        detail: "fast-forwarded (ref update)".to_string(),
                        rewrite_label: None,
                        mark_pull: true,
                        mark_push: false,
                        had_activity: true,
                        backoff: BackoffOp::None,
                        emit_event: true,
                    })
                }
                Err(e) => {
                    repo_warn!(repo_label, "update-ref failed :{}: {:#}", branch.name, e);
                    Some(BranchOutcome {
                        state: BranchState::Failed(ActionError::Other),
                        local_oid: Some(branch.local_oid.clone()),
                        remote_oid: Some(remote_oid),
                        error_message: Some(format!("{:#}", e)),
                        detail: "fast-forward ref update failed".to_string(),
                        rewrite_label: None,
                        mark_pull: false,
                        mark_push: false,
                        had_activity: false,
                        backoff: BackoffOp::None,
                        emit_event: true,
                    })
                }
            }
        }

        SyncAction::Push => {
            let push_path = worktrees
                .first()
                .map(|wt| PathBuf::from(&wt.path))
                .unwrap_or_else(|| repo_path.to_path_buf());

            match git_ops::git_push(
                &push_path,
                &branch.remote,
                &branch.name,
                &branch.remote_ref,
                git_path_ref,
                GIT_TIMEOUT_SECS,
            )
            .await
            {
                Ok(PushResult::Success) => {
                    repo_info!(repo_label, "pushed :{}", branch.name);
                    Some(BranchOutcome {
                        state: BranchState::Synced,
                        local_oid: Some(branch.local_oid.clone()),
                        remote_oid: Some(branch.local_oid.clone()),
                        error_message: None,
                        detail: "pushed".to_string(),
                        rewrite_label: None,
                        mark_pull: false,
                        mark_push: true,
                        had_activity: true,
                        backoff: BackoffOp::ResetPush,
                        emit_event: true,
                    })
                }
                Ok(PushResult::Rejected(msg)) => {
                    repo_warn!(repo_label, "push rejected :{}: {}", branch.name, msg);
                    Some(push_failure(
                        branch,
                        ActionError::PushRejected,
                        msg,
                        BackoffOp::RecordPush,
                    ))
                }
                Ok(PushResult::AuthFailed(msg)) => {
                    repo_warn!(repo_label, "push auth failed :{}: {}", branch.name, msg);
                    Some(push_failure(
                        branch,
                        ActionError::AuthFailed,
                        msg,
                        BackoffOp::RecordFetch,
                    ))
                }
                Ok(PushResult::NetworkError(msg)) => {
                    repo_warn!(repo_label, "push network error :{}: {}", branch.name, msg);
                    Some(push_failure(
                        branch,
                        ActionError::NetworkError,
                        msg,
                        BackoffOp::RecordFetch,
                    ))
                }
                Ok(PushResult::HookTimeout) => {
                    repo_warn!(repo_label, "push hook timeout :{}", branch.name);
                    Some(push_failure(
                        branch,
                        ActionError::HookTimeout,
                        "push hook timed out".to_string(),
                        BackoffOp::RecordPush,
                    ))
                }
                Err(e) => {
                    repo_error!(repo_label, "push error :{}: {:#}", branch.name, e);
                    Some(BranchOutcome {
                        state: BranchState::Failed(ActionError::Other),
                        local_oid: Some(branch.local_oid.clone()),
                        remote_oid: branch.remote_oid.clone(),
                        error_message: Some(format!("{:#}", e)),
                        detail: "push failed".to_string(),
                        rewrite_label: None,
                        mark_pull: false,
                        mark_push: false,
                        had_activity: false,
                        backoff: BackoffOp::None,
                        emit_event: true,
                    })
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Check whether a remote is both enabled and trusted for syncing.
fn is_remote_allowed(
    config: &UserConfig,
    repo_id: &str,
    remote_urls: &HashMap<String, String>,
    remote_name: &str,
) -> bool {
    if config.is_remote_disabled(repo_id, remote_name) {
        return false;
    }
    match remote_urls.get(remote_name) {
        Some(url) => config.is_remote_trusted(url),
        None => config.is_remote_trusted(remote_name),
    }
}

/// Format the most recent pull/push timestamp as e.g. `"pulled 2m ago"` or `"pushed 45s ago"`.
fn format_last_action(last_pull_at: Option<&str>, last_push_at: Option<&str>) -> Option<String> {
    let parse = |ts: &str| chrono::DateTime::parse_from_rfc3339(ts).ok();
    let (verb, dt) = match (last_pull_at.and_then(parse), last_push_at.and_then(parse)) {
        (Some(pull), Some(push)) => {
            if push >= pull {
                ("pushed", push)
            } else {
                ("pulled", pull)
            }
        }
        (Some(pull), None) => ("pulled", pull),
        (None, Some(push)) => ("pushed", push),
        (None, None) => return None,
    };

    let secs = chrono::Utc::now()
        .signed_duration_since(dt.with_timezone(&chrono::Utc))
        .num_seconds();
    let rel = if secs < 0 {
        "just now".to_string()
    } else if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    };
    Some(format!("{verb} {rel}"))
}

/// Resolve a user-provided path to a canonical repo_id.
fn resolve_repo_id_from_path(path: &str) -> Result<PathBuf> {
    let p = Path::new(path);
    git_ops::discover_repo_id(p)
}

pub(crate) fn display_repo_label(path: &str) -> String {
    strip_windows_device_prefix(path)
        .trim_end_matches(['\\', '/'])
        .to_string()
}

pub(crate) fn display_path_label(path: &Path) -> String {
    strip_windows_device_prefix(&path.display().to_string())
}

fn repo_log_label(repo_id: &str) -> String {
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
