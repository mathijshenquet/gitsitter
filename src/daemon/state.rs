//! In-memory daemon state, backoff tracking, and status projection.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, Notify, RwLock, watch};

use crate::config::{InRepoConfig, UserConfig};
use crate::forge::ForgeCache;
use crate::paths::Paths;
use crate::sync::BranchState;
use crate::transport::{BranchStatusData, StatusData};

/// Initial backoff duration for fetch/push failures.
const INITIAL_BACKOFF_SECS: u64 = 30;

/// Maximum backoff duration (1 hour).
const MAX_BACKOFF_SECS: u64 = 3600;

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

    pub(crate) fn replace(&self, config: UserConfig) {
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
    pub(crate) fn new() -> Self {
        Self {
            fetch_backoff_until: None,
            fetch_consecutive_failures: 0,
            per_ref_backoff: HashMap::new(),
        }
    }

    pub(crate) fn should_skip_fetch(&self) -> bool {
        self.fetch_backoff_until
            .map(|until| Instant::now() < until)
            .unwrap_or(false)
    }

    pub(crate) fn record_fetch_failure(&mut self) {
        self.fetch_consecutive_failures += 1;
        let secs = std::cmp::min(
            INITIAL_BACKOFF_SECS * 2u64.saturating_pow(self.fetch_consecutive_failures - 1),
            MAX_BACKOFF_SECS,
        );
        self.fetch_backoff_until = Some(Instant::now() + Duration::from_secs(secs));
    }

    pub(crate) fn reset_fetch_backoff(&mut self) {
        self.fetch_backoff_until = None;
        self.fetch_consecutive_failures = 0;
    }

    pub(crate) fn should_skip_push(&self, ref_name: &str) -> bool {
        self.per_ref_backoff
            .get(ref_name)
            .map(|(until, _)| Instant::now() < *until)
            .unwrap_or(false)
    }

    pub(crate) fn record_push_failure(&mut self, ref_name: &str) {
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

    pub(crate) fn reset_push_backoff(&mut self, ref_name: &str) {
        self.per_ref_backoff.remove(ref_name);
    }
}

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

    pub(crate) fn set_branch(&mut self, name: &str, state: BranchRuntimeState) {
        self.branches.insert(name.to_string(), state);
    }
}

/// Build an immutable [`StatusData`] snapshot from in-memory state.
pub(crate) fn build_status_data(tr: &TrackedRepo, config: &UserConfig) -> StatusData {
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
