//! Filesystem watcher for near-instant reaction to local git changes.
//!
//! Uses the `notify` crate to watch `.git/refs/heads/`, `.git/refs/remotes/`,
//! and `.git/` (non-recursively, filtered to `HEAD` and `packed-refs`, so
//! atomic renames like `HEAD.lock -> HEAD` don't lose the inotify inode watch).
//! Events are debounced per-repo before triggering a sync cycle.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

use crate::daemon::Daemon;

/// Default debounce interval for filesystem events.
const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(200);
const SELF_TRIGGER_SUPPRESSION: Duration = Duration::from_secs(5);

/// Subdirectories within a git dir that we watch recursively.
const WATCH_SUBDIRS: &[&str] = &["refs/heads", "refs/remotes", "worktrees"];

/// Run the file watcher loop. Spawned as a tokio task from the daemon.
pub async fn run(daemon: Arc<Daemon>, mut shutdown_rx: watch::Receiver<bool>) {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<(PathBuf, Event)>();

    // Create the notify watcher — events are forwarded into the tokio channel.
    let tx = event_tx.clone();
    let mut watcher: RecommendedWatcher =
        match notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
            if let Ok(event) = res {
                // Only react to actual writes — ignore Access events
                // (e.g. VSCode's git extension constantly reads .git/HEAD).
                match event.kind {
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {}
                    _ => return,
                }
                for path in &event.paths {
                    let _ = tx.send((path.clone(), event.clone()));
                }
            }
        }) {
            Ok(w) => w,
            Err(e) => {
                error!("🔍  failed to create file watcher: {:#}", e);
                warn!("file watching disabled — falling back to polling only");
                return;
            }
        };

    // Track which repos we're watching and per-repo debounce timers.
    let mut watched_repos: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut pending: HashMap<String, (Instant, String)> = HashMap::new();

    // Watch config.toml for changes.
    let config_path = daemon.paths.config_file.clone();
    if let Some(config_dir) = config_path.parent()
        && config_dir.exists()
    {
        if let Err(e) = watcher.watch(config_dir, RecursiveMode::NonRecursive) {
            warn!("🔍  failed to watch config dir: {:#}", e);
        } else {
            info!("👁️  watching config {}", config_path.display());
        }
    }

    // Initial setup: watch all currently registered repos.
    {
        let repos = daemon.repos.read().await;
        for repo_id in repos.keys() {
            if let Err(e) = add_repo_watches(&mut watcher, repo_id, &mut watched_repos) {
                warn!("🔍  failed to watch {}: {:#}", repo_id, e);
            }
        }
    }

    let mut poll_interval = tokio::time::interval(Duration::from_secs(5));
    poll_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let debounce = daemon
            .config
            .get()
            .global
            .watcher_debounce
            .unwrap_or(DEFAULT_DEBOUNCE);

        let next_deadline = pending
            .values()
            .map(|(last_event, _)| *last_event + debounce)
            .min();

        let debounce_sleep = async {
            match next_deadline {
                Some(deadline) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                }
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            // Wake up as soon as the earliest debounced event matures.
            _ = debounce_sleep => {}

            // Receive filesystem events.
            Some((path, _event)) = event_rx.recv() => {
                // Ignore .lock files — git creates these transiently during
                // ref updates; we'll react to the actual ref file change.
                if path.extension().is_some_and(|ext| ext == "lock") {
                    continue;
                }

                // Check if this is a config file change (config.toml, repos.toml, trusted_hosts)
                if path.parent().is_some_and(|p| p == config_path.parent().unwrap_or(Path::new(""))) {
                    let is_config_file = path.file_name().is_some_and(|f| {
                        f == "config.toml" || f == "repos.toml" || f == "trusted_hosts"
                    });
                    if is_config_file {
                        info!("⚡ {} changed, reloading", path.file_name().unwrap_or_default().to_string_lossy());
                        crate::daemon::reload_config(&daemon).await;
                        continue;
                    }
                }

                // Only react to relevant git ref/HEAD paths (ignoring index,
                // COMMIT_EDITMSG, FETCH_HEAD, etc. in the watched git_dir).
                if !is_relevant_git_path(&path) {
                    continue;
                }

                // Ignore refs/remotes/ changes when a sync recently ran or
                // is currently running — these are our own fetch/push
                // updating the remote tracking ref.
                if is_remote_ref(&path) {
                    let dominated = {
                        let repos_guard = daemon.repos.read().await;
                        resolve_repo_id_for_path(&path, &watched_repos)
                            .and_then(|rid| repos_guard.get(&rid))
                            .map(|tr| match tr.last_sync {
                                None => tr.is_in_sync(),
                                Some(last) => tr.is_in_sync() || last.elapsed() < SELF_TRIGGER_SUPPRESSION,
                            })
                            .unwrap_or(false)
                    };
                    if dominated {
                        continue;
                    }
                }

                if let Some(repo_id) = resolve_repo_id_for_path(&path, &watched_repos) {
                    let reason = describe_change(&path);
                    pending
                        .entry(repo_id)
                        .and_modify(|entry| {
                            entry.0 = Instant::now();
                            entry.1 = reason.clone();
                        })
                        .or_insert_with(|| (Instant::now(), reason));
                }
            }

            // Periodically check for new repos and newly created git subdirs.
            _ = poll_interval.tick() => {
                let repos = daemon.repos.read().await;
                for repo_id in repos.keys() {
                    if !watched_repos.contains_key(repo_id) {
                        if let Err(e) = add_repo_watches(&mut watcher, repo_id, &mut watched_repos) {
                            warn!("🔍  failed to watch {}: {:#}", repo_id, e);
                        }
                    } else {
                        // Pick up subdirs (like refs/remotes or worktrees) created after initial watch.
                        refresh_repo_watches(&mut watcher, repo_id, &mut watched_repos);
                    }
                }
                // Remove watches for repos that are no longer registered.
                let to_remove: Vec<String> = watched_repos
                    .keys()
                    .filter(|id| !repos.contains_key(*id))
                    .cloned()
                    .collect();
                drop(repos);
                for repo_id in to_remove {
                    remove_repo_watches(&mut watcher, &repo_id, &mut watched_repos);
                }
            }

            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    info!("🔍  file watcher shutting down");
                    return;
                }
            }
        }

        // Process debounced events — fire any that have aged past the debounce window.
        let now = Instant::now();
        let mut fired = Vec::new();
        for (repo_id, (last_event, trigger_path)) in &pending {
            if now.duration_since(*last_event) >= debounce {
                fired.push((repo_id.clone(), trigger_path.clone()));
            }
        }
        for (repo_id, reason) in fired {
            pending.remove(&repo_id);
            info!(
                "⚡ event {} -> sync {}",
                reason,
                crate::daemon::display_repo_label(&repo_id)
            );
            let mut repos = daemon.repos.write().await;
            if let Some(tr) = repos.get_mut(&repo_id) {
                tr.sync_reason = Some(reason.clone());
            }
            drop(repos);
            daemon.sync_notify.notify_one();
        }
    }
}

/// Add filesystem watches for a repo's git directory.
fn add_repo_watches(
    watcher: &mut RecommendedWatcher,
    repo_id: &str,
    watched: &mut HashMap<String, Vec<PathBuf>>,
) -> Result<()> {
    let git_dir = PathBuf::from(repo_id);
    if !git_dir.exists() {
        anyhow::bail!("git dir does not exist: {}", git_dir.display());
    }

    let mut paths = Vec::new();

    // Watch git_dir non-recursively so atomic renames of HEAD and packed-refs
    // (HEAD.lock -> HEAD) keep generating events on Linux inotify.
    watcher.watch(&git_dir, RecursiveMode::NonRecursive)?;
    paths.push(git_dir.clone());

    for subdir in WATCH_SUBDIRS {
        let p = git_dir.join(subdir);
        if p.exists() {
            watcher.watch(&p, RecursiveMode::Recursive)?;
            paths.push(p);
        }
    }

    info!(
        "👁️  watching {}",
        crate::daemon::display_path_label(&git_dir)
    );
    watched.insert(repo_id.to_string(), paths);
    Ok(())
}

/// Add watches for any watched subdirectories that were created after the repo
/// was initially registered (e.g. `refs/remotes` or `worktrees`).
fn refresh_repo_watches(
    watcher: &mut RecommendedWatcher,
    repo_id: &str,
    watched: &mut HashMap<String, Vec<PathBuf>>,
) {
    let git_dir = PathBuf::from(repo_id);
    let Some(paths) = watched.get_mut(repo_id) else {
        return;
    };
    for subdir in WATCH_SUBDIRS {
        let p = git_dir.join(subdir);
        if p.exists() && !paths.contains(&p) && watcher.watch(&p, RecursiveMode::Recursive).is_ok()
        {
            paths.push(p);
        }
    }
}

/// Remove filesystem watches for a repo.
fn remove_repo_watches(
    watcher: &mut RecommendedWatcher,
    repo_id: &str,
    watched: &mut HashMap<String, Vec<PathBuf>>,
) {
    if let Some(paths) = watched.remove(repo_id) {
        for p in &paths {
            let _ = watcher.unwatch(p);
        }
        info!("👁️  unwatched {}", repo_id);
    }
}

/// Derive a human-readable reason from a changed path.
///
/// Examples: "local branch main changed", "HEAD changed", "remote origin/main changed"
fn describe_change(path: &Path) -> String {
    let components: Vec<&str> = path
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();

    // refs/heads/<branch>
    if let Some(pos) = components.iter().position(|&c| c == "heads") {
        let branch = components[pos + 1..].join("/");
        if !branch.is_empty() {
            return format!("local branch {branch} changed");
        }
    }

    // refs/remotes/<remote>/<branch>
    if let Some(pos) = components.iter().position(|&c| c == "remotes") {
        let rest = components[pos + 1..].join("/");
        if !rest.is_empty() {
            return format!("remote {rest} changed");
        }
    }

    // HEAD
    if components.last() == Some(&"HEAD") {
        return "HEAD changed".to_string();
    }

    // packed-refs
    if components.last() == Some(&"packed-refs") {
        return "packed-refs changed".to_string();
    }

    format!(
        "git metadata changed ({})",
        crate::daemon::display_path_label(path)
    )
}

/// Filter watched git paths to actual ref / HEAD changes so watching `git_dir`
/// non-recursively doesn't fire on unrelated files like `index` or `FETCH_HEAD`.
fn is_relevant_git_path(path: &Path) -> bool {
    if is_ref_path(path, "heads") || is_ref_path(path, "remotes") {
        return true;
    }
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("HEAD" | "packed-refs")
    )
}

fn is_ref_path(path: &Path, kind: &str) -> bool {
    let mut saw_refs = false;
    for c in path.components() {
        let s = c.as_os_str();
        if saw_refs && s == kind {
            return true;
        }
        saw_refs = s == "refs";
    }
    false
}

/// Check if a path is under refs/remotes/.
fn is_remote_ref(path: &Path) -> bool {
    is_ref_path(path, "remotes")
}

/// Given a changed path, figure out which repo_id it belongs to.
fn resolve_repo_id_for_path(
    path: &Path,
    watched: &HashMap<String, Vec<PathBuf>>,
) -> Option<String> {
    for (repo_id, paths) in watched {
        for watched_path in paths {
            if path.starts_with(watched_path) || path == watched_path {
                return Some(repo_id.clone());
            }
        }
    }
    None
}
