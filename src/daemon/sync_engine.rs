//! Per-repo sync execution engine.
//!
//! Blocking `git2` and filesystem metadata calls are offloaded to Tokio's
//! blocking thread pool via `tokio::task::spawn_blocking` so large repositories
//! never stall async IPC handlers (such as the 50ms shell prompt check).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;

use crate::config::{InRepoConfig, UserConfig};
use crate::git_ops::{self, HistoryRewrite, MergeAnalysis, PushResult};
use crate::sync::{ActionError, BranchInputs, BranchState, SyncAction, decide_branch_action};
use crate::transport::SyncEvent;

use super::state::BranchRuntimeState;
use super::{SharedDaemon, repo_log_label};

/// Default timeout for git CLI commands (seconds).
const GIT_TIMEOUT_SECS: u64 = 30;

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

pub(crate) async fn sync_repo_inner(
    daemon: &SharedDaemon,
    repo_id: &str,
) -> Result<Vec<SyncEvent>> {
    let sync_start = Instant::now();
    let repo_path = PathBuf::from(repo_id);
    let repo_label = repo_log_label(repo_id);
    let mut had_activity = false;
    let mut events: Vec<SyncEvent> = Vec::new();

    // Skip if repo was untracked/purged before this worker started
    if !daemon.repos.read().await.contains_key(repo_id) {
        return Ok(events);
    }

    // 1. Check repo exists & 2. Check for in-progress operations (offloaded)
    let repo_path_check = repo_path.clone();
    let (exists, op_in_progress) = tokio::task::spawn_blocking(move || {
        let exists = repo_path_check.exists();
        let op = exists && git_ops::is_operation_in_progress(&repo_path_check);
        (exists, op)
    })
    .await
    .unwrap_or((false, false));

    if !exists {
        repo_warn!(repo_label, "repo path missing");
        mark_skipped(daemon, repo_id).await;
        return Ok(events);
    }

    if op_in_progress {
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

    // Refresh remote URLs, `.gitsitter.toml`, worktrees, and initial branch list
    // in a single blocking pass so we don't block async worker threads.
    let display_path_for_irc = {
        let repos = daemon.repos.read().await;
        repos.get(repo_id).map(|tr| tr.display_path.clone())
    };
    let repo_path_scan = repo_path.clone();
    let (fresh_urls, fresh_irc_result, worktrees, branches) =
        tokio::task::spawn_blocking(move || {
            let urls = git_ops::get_all_remote_urls(&repo_path_scan).unwrap_or_default();
            let irc = display_path_for_irc.map(|dp| InRepoConfig::load(Path::new(&dp)));
            let worktrees = git_ops::list_worktrees(&repo_path_scan).unwrap_or_default();
            let branches = git_ops::list_branches(&repo_path_scan).unwrap_or_default();
            (urls, irc, worktrees, branches)
        })
        .await
        .unwrap_or_else(|_| (HashMap::new(), None, Vec::new(), Vec::new()));

    let fresh_irc = match fresh_irc_result {
        Some(Ok(irc)) => irc,
        Some(Err(e)) => {
            repo_warn!(repo_label, "failed to load .gitsitter.toml: {:#}", e);
            None
        }
        None => None,
    };

    let remote_urls = {
        let mut repos = daemon.repos.write().await;
        if let Some(tr) = repos.get_mut(repo_id) {
            if fresh_urls != tr.remote_urls {
                tr.remote_urls = fresh_urls.clone();
            }
            tr.in_repo_config = fresh_irc;
        }
        fresh_urls
    };

    let git_path = config.global.git_path.clone();
    let git_path_ref = git_path.as_deref();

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
    let repo_path_refresh = repo_path.clone();
    let (worktrees_res, branches_res) = match tokio::task::spawn_blocking(move || {
        (
            git_ops::list_worktrees(&repo_path_refresh),
            git_ops::list_branches(&repo_path_refresh),
        )
    })
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            repo_warn!(
                repo_label,
                "post-fetch refresh task panicked, skipping branch updates: {}",
                e
            );
            return Ok(events);
        }
    };
    let worktrees = match worktrees_res {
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
    let branches = branches_res.unwrap_or(branches);
    let occupancy = git_ops::branch_occupancy_from(&worktrees);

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

        // 5a. Analyze merge status + conditional worktree dirty check in one blocking pass
        let is_checked_out = occupancy.contains_key(&branch.name);
        let wt_path_opt = occupancy.get(&branch.name).map(PathBuf::from);
        let repo_path_analyze = repo_path.clone();
        let branch_name_owned = branch.name.clone();
        let (analysis, is_worktree_dirty) =
            match tokio::task::spawn_blocking(move || -> Result<_> {
                let analysis = git_ops::analyze_merge(&repo_path_analyze, &branch_name_owned)?;
                // Only scan the worktree for dirtiness / in-progress ops when a
                // fast-forward merge into that checked-out worktree is actually needed.
                let dirty = if matches!(analysis, MergeAnalysis::FastForward)
                    && let Some(wt_path) = wt_path_opt
                {
                    // A commit/rebase/merge in progress in that worktree must block the
                    // ff-merge just like uncommitted changes do.
                    git_ops::is_worktree_operation_in_progress(&wt_path)
                        || git_ops::is_worktree_dirty(&wt_path).unwrap_or(true)
                } else {
                    false
                };
                Ok((analysis, dirty))
            })
            .await
            {
                Ok(Ok(res)) => res,
                Ok(Err(e)) => {
                    repo_warn!(
                        repo_label,
                        "merge analysis failed for :{}: {:#}",
                        branch.name,
                        e
                    );
                    continue;
                }
                Err(e) => {
                    repo_warn!(
                        repo_label,
                        "merge analysis task panicked for :{}: {}",
                        branch.name,
                        e
                    );
                    continue;
                }
            };

        let ref_name = format!("refs/heads/{}", branch.name);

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
            let rp = repo_path.clone();
            let bn = branch.name.clone();
            tokio::task::spawn_blocking(move || git_ops::is_local_merge_of_remote(&rp, &bn))
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or(false)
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
            let rp = repo_path.clone();
            let bn = branch.name.clone();
            tokio::task::spawn_blocking(move || git_ops::detect_history_rewrite(&rp, &bn))
                .await
                .ok()
                .and_then(|r| r.ok())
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
        // outcome (state write, backoff, event) in one place below.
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
            let remote_oid = if *state == BranchState::UpstreamGone {
                None
            } else {
                branch.remote_oid.clone()
            };
            let mut out = BranchOutcome::held(state.clone(), branch.local_oid.clone(), remote_oid);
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
            let wt_check = wt_path_buf.clone();
            let branch_check = branch.name.clone();
            let still_on_branch = tokio::task::spawn_blocking(move || {
                git_ops::is_worktree_on_branch(&wt_check, &branch_check)
            })
            .await
            .unwrap_or(false);
            if !still_on_branch {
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
            let rp_check = repo_path.to_path_buf();
            let branch_check = branch.name.clone();
            let now_checked_out = tokio::task::spawn_blocking(move || {
                git_ops::branch_occupancy(&rp_check)
                    .map(|occ| occ.contains_key(&branch_check))
                    .unwrap_or(true)
            })
            .await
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
