//! CLI command handlers.
//!
//! Each subcommand connects to the daemon over local IPC, sends a request,
//! and renders the response.

mod daemon;
mod install;
mod log;
mod status;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};

use crate::cli_ui::{self, DisplayOpts};
use crate::config::{self, UserConfig};
use crate::git_ops;
use crate::paths::Paths;
use crate::sync::BranchState;
use crate::transport::{self, DaemonStream, Request, Response};

pub use daemon::{
    handle_daemon_restart, handle_daemon_run, handle_daemon_service, handle_daemon_start,
    handle_daemon_status, handle_daemon_stop,
};
pub use install::{handle_install, handle_uninstall};
pub use log::handle_log;
pub use status::{handle_check, handle_status};

/// How long to wait for the daemon's reply to a request that only reads or
/// swaps in-memory state. `Sync` is exempt: it runs fetches and pushes.
const DAEMON_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Load display options from user config (best-effort, defaults if config fails).
pub(super) fn load_display_opts(paths: &Paths) -> DisplayOpts {
    match UserConfig::load(paths) {
        Ok(cfg) => DisplayOpts {
            emoji: cfg.global.emoji,
            colors: cfg.global.colors,
        },
        Err(_) => DisplayOpts {
            emoji: true,
            colors: true,
        },
    }
}

/// Connect to the daemon, returning a consistent error if it's not running.
pub(super) async fn require_daemon(paths: &Paths) -> Result<DaemonStream> {
    transport::connect_to_daemon(&paths.socket_path)
        .await
        .context("daemon not running. Start it with `gitsitter daemon start`")
}

/// Best-effort notify the daemon to reload config.
async fn notify_daemon_reload(paths: &Paths) {
    if let Ok(mut stream) = transport::connect_to_daemon(&paths.socket_path).await {
        let _ = roundtrip(&mut stream, &Request::ReloadConfig).await;
    }
}

/// Send a request and receive a single response over a connected stream.
pub(super) async fn roundtrip<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    stream: &mut S,
    req: &Request,
) -> Result<Response> {
    let exchange = async {
        transport::send_request(stream, req).await?;
        transport::recv_response(stream).await
    };
    if matches!(req, Request::Sync { .. }) {
        return exchange.await;
    }
    tokio::time::timeout(DAEMON_REPLY_TIMEOUT, exchange)
        .await
        .unwrap_or_else(|_| {
            anyhow::bail!(
                "daemon is not responding (no reply within {} s); restart it with `gitsitter daemon restart`",
                DAEMON_REPLY_TIMEOUT.as_secs()
            )
        })
}

#[cfg(windows)]
pub(super) async fn sc_command(args: &[&str]) -> Result<std::process::Output> {
    tokio::process::Command::new("sc.exe")
        .args(args)
        .output()
        .await
        .with_context(|| format!("failed to run sc.exe {}", args.join(" ")))
}

/// Print a one-liner if a newer version is available (from cached state file).
pub(super) fn print_update_hint(paths: &Paths) {
    if std::env::var_os("GITSITTER_NO_UPDATE_CHECK").is_some() {
        return;
    }
    if let Some(v) = crate::self_update::cached_update_available(paths) {
        eprintln!(
            "\ngitsitter {v} available (current: v{}), run `gitsitter self-update`",
            crate::self_update::current_version()
        );
    }
}

/// Replace the user's home directory prefix with `~` for display.
pub(super) fn display_path(p: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let home_str = home.to_string_lossy();
        if p.starts_with(home_str.as_ref()) {
            return format!("~{}", &p[home_str.len()..]);
        }
    }
    p.to_string()
}

/// Convert an ISO 8601 / RFC 3339 timestamp string to a human-readable relative
/// time like "30s ago", "2m ago", "1h ago", "3d ago".
pub(super) fn format_relative_time(timestamp: &str) -> String {
    let parsed = DateTime::parse_from_rfc3339(timestamp).or_else(|_| {
        chrono::NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%d %H:%M:%S")
            .map(|naive| naive.and_utc().fixed_offset())
    });
    let dt = match parsed {
        Ok(dt) => dt,
        Err(_) => return timestamp.to_string(),
    };
    let now = Utc::now();
    let delta = now.signed_duration_since(dt);
    let secs = delta.num_seconds();
    if secs < 0 {
        return "just now".to_string();
    }
    if secs < 60 {
        return format!("{}s ago", secs);
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{}m ago", mins);
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{}h ago", hours);
    }
    let days = hours / 24;
    format!("{}d ago", days)
}

/// Resolve the repo path for the current directory.
pub(super) fn resolve_cwd_repo_path() -> Result<String> {
    let cwd = std::env::current_dir().context("failed to get current directory")?;
    let repo_id = git_ops::discover_repo_id(&cwd).context("not inside a git repository")?;
    Ok(repo_id.to_string_lossy().to_string())
}

/// Resolve a user-provided path or fall back to cwd.
pub(super) fn resolve_path_or_cwd(path: Option<&str>) -> Result<String> {
    let p = match path {
        Some(s) => {
            let pb = PathBuf::from(s);
            if pb.is_absolute() {
                pb
            } else {
                std::env::current_dir()?.join(pb)
            }
        }
        None => std::env::current_dir()?,
    };
    let canonical = p
        .canonicalize()
        .with_context(|| format!("path does not exist: {}", p.display()))?;
    Ok(canonical.to_string_lossy().to_string())
}

/// Resolve the remote target for enable/disable commands.
///
/// Returns `Some(name)` for a specific remote, `None` for whole-repo.
/// With no arguments and zero or one remote, targets the whole repo.
/// With no arguments and multiple remotes, errors with a hint to use --all or name a remote.
fn resolve_remote_target<'a>(
    remote: Option<&'a str>,
    all: bool,
    remote_urls: &HashMap<String, String>,
    verb: &str,
) -> Result<Option<&'a str>> {
    if all {
        return Ok(None);
    }
    if let Some(name) = remote {
        if !remote_urls.contains_key(name) {
            bail!("remote '{}' not found in this repo", name);
        }
        return Ok(Some(name));
    }
    if remote_urls.len() <= 1 {
        return Ok(None);
    }
    let mut names: Vec<&str> = remote_urls.keys().map(|s| s.as_str()).collect();
    names.sort();
    bail!(
        "multiple remotes found: {}. Specify a remote name or use --all:\n  gitsitter {} <remote>\n  gitsitter {} --all",
        names.join(", "),
        verb,
        verb,
    );
}

/// Print warnings about untrusted remotes for a repo (used by enable/register).
fn print_untrusted_remote_warnings(repo_id: &Path, cfg: &UserConfig, opts: DisplayOpts) {
    let remote_urls = git_ops::get_all_remote_urls(repo_id).unwrap_or_default();
    let repo_id_str = repo_id.to_string_lossy();
    for (name, url) in &remote_urls {
        if !cfg.is_remote_trusted(url)
            && let Some(host) = config::extract_host(url)
        {
            println!(
                "  {} remote '{}' ({}) is not trusted — won't sync",
                cli_ui::warning_icon(opts),
                name,
                host
            );
            println!("  Add with: gitsitter trust {}", host);
        }
        if cfg.is_remote_disabled(&repo_id_str, name) {
            println!(
                "  {} remote '{}' is disabled",
                cli_ui::warning_icon(opts),
                name
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Config / Repo / Sync / Prompt handlers
// ---------------------------------------------------------------------------

pub async fn handle_config(paths: &Paths) -> Result<()> {
    let cfg = UserConfig::load(paths)?;

    println!("Global settings:");
    println!("  refresh_interval: {:?}", cfg.global.refresh_interval);
    println!("  colors: {}", cfg.global.colors);
    println!("  emoji: {}", cfg.global.emoji);
    println!(
        "  notification_cooldown: {:?}",
        cfg.global.notification_cooldown
    );
    if let Some(ref gp) = cfg.global.git_path {
        println!("  git_path: {}", gp);
    }
    println!();

    if !cfg.trusted_hosts.is_empty() {
        println!("Trusted hosts:");
        let mut hosts: Vec<&str> = cfg.trusted_hosts.iter().map(|s| s.as_str()).collect();
        hosts.sort();
        for host in hosts {
            println!("  {}", host);
        }
        println!();
    }

    if !cfg.repos.is_empty() {
        let current_repo = resolve_cwd_repo_path().ok();
        println!("Per-repo overrides:");
        let mut repo_keys: Vec<&String> = cfg.repos.keys().collect();
        repo_keys.sort();
        for path in repo_keys {
            let repo_cfg = &cfg.repos[path];
            let dp = display_path(path);
            let marker = if current_repo.as_deref() == Some(path.as_str()) {
                " ←"
            } else {
                ""
            };
            println!("  {}:{}", dp, marker);
            if let Some(d) = &repo_cfg.disabled {
                match d {
                    config::Disabled::All(true) => println!("    disabled: true"),
                    config::Disabled::Remotes(remotes) => {
                        println!("    disabled remotes: {:?}", remotes)
                    }
                    _ => {}
                }
            }
            if let Some(ri) = repo_cfg.refresh_interval {
                println!("    refresh_interval: {:?}", ri);
            }
        }
    }

    println!();
    println!("Config file: {}", paths.config_file.display());
    Ok(())
}

pub async fn handle_enable(paths: &Paths, remote: Option<String>, all: bool) -> Result<()> {
    let opts = load_display_opts(paths);
    let repo_path = resolve_cwd_repo_path()?;
    let repo_id = git_ops::discover_repo_id(Path::new(&repo_path))?;
    let repo_id_str = repo_id.to_string_lossy().to_string();
    let remote_urls = git_ops::get_all_remote_urls(&repo_id)?;

    let target_remote = resolve_remote_target(remote.as_deref(), all, &remote_urls, "enable")?;

    match target_remote {
        Some(name) => {
            let cfg = UserConfig::load(paths)?;
            if cfg.is_repo_disabled(&repo_id_str) {
                bail!("repo is fully disabled — run `gitsitter enable --all` first");
            }
            let remote_name = name.to_string();
            UserConfig::update_repo(paths, &repo_id_str, move |entry| {
                if let Some(config::Disabled::Remotes(list)) = &mut entry.disabled {
                    list.retain(|r| r != &remote_name);
                    if list.is_empty() {
                        entry.disabled = Some(config::Disabled::All(false));
                    }
                }
            })?;
            notify_daemon_reload(paths).await;
            let icon = cli_ui::success_icon(opts);
            println!("{} Enabled remote '{}'", icon, name);
        }
        None => {
            UserConfig::update_repo(paths, &repo_id_str, |entry| {
                entry.disabled = Some(config::Disabled::All(false));
            })?;
            notify_daemon_reload(paths).await;
            let dp = display_path(&repo_id_str);
            let icon = cli_ui::success_icon(opts);
            println!("{} Enabled {}", icon, cli_ui::repo_header(&dp, opts));

            let cfg = UserConfig::load(paths)?;
            let daemon_running = transport::is_daemon_running(&paths.socket_path);
            cli_ui::print_daemon_warning(daemon_running, opts);
            print_untrusted_remote_warnings(&repo_id, &cfg, opts);
        }
    }
    Ok(())
}

pub async fn handle_disable(
    paths: &Paths,
    remote: Option<String>,
    all: bool,
    purge: bool,
) -> Result<()> {
    let opts = load_display_opts(paths);
    let repo_path = resolve_cwd_repo_path()?;
    let repo_id = git_ops::discover_repo_id(Path::new(&repo_path))?;
    let repo_id_str = repo_id.to_string_lossy().to_string();
    let remote_urls = git_ops::get_all_remote_urls(&repo_id)?;

    let target_remote = resolve_remote_target(remote.as_deref(), all, &remote_urls, "disable")?;

    match target_remote {
        Some(name) => {
            let cfg = UserConfig::load(paths)?;
            if cfg.is_repo_disabled(&repo_id_str) {
                bail!("repo is already fully disabled");
            }
            let remote_name = name.to_string();
            UserConfig::update_repo(paths, &repo_id_str, move |entry| {
                if let Some(config::Disabled::Remotes(list)) = &mut entry.disabled {
                    if !list.contains(&remote_name) {
                        list.push(remote_name);
                    }
                } else {
                    entry.disabled = Some(config::Disabled::Remotes(vec![remote_name]));
                }
            })?;
            notify_daemon_reload(paths).await;
            let icon = cli_ui::pause_icon(opts);
            println!("{} Disabled remote '{}'", icon, name);
        }
        None => {
            if purge {
                UserConfig::remove_repo(paths, &repo_id_str)?;
            } else {
                UserConfig::update_repo(paths, &repo_id_str, |entry| {
                    entry.disabled = Some(config::Disabled::All(true));
                })?;
            }
            notify_daemon_reload(paths).await;
            let dp = display_path(&repo_id_str);
            let icon = cli_ui::pause_icon(opts);
            println!("{} Disabled {}", icon, cli_ui::repo_header(&dp, opts));
        }
    }
    Ok(())
}

pub async fn handle_trust(paths: &Paths, host: &str) -> Result<()> {
    let opts = load_display_opts(paths);
    UserConfig::trust(paths, host)?;
    notify_daemon_reload(paths).await;

    let icon = cli_ui::success_icon(opts);
    println!("{} Trusted host '{}'", icon, host);
    Ok(())
}

pub async fn handle_untrust(paths: &Paths, host: &str) -> Result<()> {
    let opts = load_display_opts(paths);
    UserConfig::untrust(paths, host)?;
    notify_daemon_reload(paths).await;

    let icon = cli_ui::pause_icon(opts);
    println!("{} Untrusted host '{}'", icon, host);
    Ok(())
}

pub async fn handle_sync(paths: &Paths, all: bool) -> Result<()> {
    let opts = load_display_opts(paths);
    let mut stream = require_daemon(paths).await?;
    let repo_path = if all {
        None
    } else {
        Some(resolve_cwd_repo_path()?)
    };
    let req = Request::Sync { repo_path, all };
    let resp = roundtrip(&mut stream, &req).await?;
    match resp {
        Response::SyncComplete { data, events } => {
            let icon = cli_ui::success_icon(opts);
            let dp = &data.display_path;
            println!("{} Synced {}", icon, cli_ui::repo_header(dp, opts));
            for event in &events {
                match event {
                    transport::SyncEvent::Fetch { remotes } => {
                        println!("  fetched {}", remotes.join(", "));
                    }
                    transport::SyncEvent::Branch {
                        branch,
                        detail,
                        status,
                        ..
                    } => {
                        println!("  {}: {} → {}", branch, detail, status);
                    }
                }
            }
        }
        Response::Status { data } => {
            let icon = cli_ui::success_icon(opts);
            let dp = &data.display_path;
            println!("{} Synced {}", icon, cli_ui::repo_header(dp, opts));
            status::print_repo_status(&data, opts);
        }
        Response::Ok { message } => {
            let icon = cli_ui::success_icon(opts);
            println!("{} {}", icon, message);
        }
        Response::Error { message } => eprintln!("error: {}", message),
        _ => eprintln!("unexpected response"),
    }
    Ok(())
}

pub async fn handle_register(paths: &Paths, path: Option<String>) -> Result<()> {
    let opts = load_display_opts(paths);
    let repo_path = resolve_path_or_cwd(path.as_deref())?;
    let repo_id =
        git_ops::discover_repo_id(Path::new(&repo_path)).context("not a git repository")?;
    let repo_id_str = repo_id.to_string_lossy().to_string();

    UserConfig::update_repo(paths, &repo_id_str, |_| {})?;
    notify_daemon_reload(paths).await;

    let dp = display_path(&repo_id_str);
    let icon = cli_ui::celebrate_icon(opts);
    println!("{} Registered {}", icon, cli_ui::repo_header(&dp, opts));

    let cfg = UserConfig::load(paths)?;
    let daemon_running = transport::is_daemon_running(&paths.socket_path);
    cli_ui::print_daemon_warning(daemon_running, opts);
    print_untrusted_remote_warnings(&repo_id, &cfg, opts);

    Ok(())
}

/// Hidden command used by shell hooks to check for notifications.
pub async fn handle_prompt(paths: &Paths) -> Result<()> {
    let connect = tokio::time::timeout(
        std::time::Duration::from_millis(20),
        transport::connect_to_daemon(&paths.socket_path),
    )
    .await;

    let mut stream = match connect {
        Ok(Ok(s)) => s,
        _ => return Ok(()), // silently skip if daemon not available
    };

    let repo_path = match resolve_cwd_repo_path() {
        Ok(p) => p,
        Err(_) => return Ok(()), // not in a git repo
    };

    let req = Request::PromptCheck { repo_path };

    let resp = match tokio::time::timeout(
        std::time::Duration::from_millis(50),
        roundtrip(&mut stream, &req),
    )
    .await
    {
        Ok(Ok(r)) => r,
        _ => return Ok(()),
    };

    if let Response::Status { data } = resp {
        let opts = load_display_opts(paths);
        let dp = display_path(&data.display_path);
        let pkg_prefix = if opts.emoji { "\u{1F4E6} " } else { "" };
        let warn_prefix = if opts.emoji {
            "\u{26A0}\u{FE0F} "
        } else {
            "! "
        };
        let dirty_prefix = if opts.emoji { "\u{270F}\u{FE0F} " } else { "" };

        if data.newly_registered {
            let mut remote_names: Vec<&str> = data.remote_urls.keys().map(|s| s.as_str()).collect();
            remote_names.sort();
            if remote_names.is_empty() {
                println!(
                    "gitsitter: Registered repo {}{}, syncing tracking branches",
                    pkg_prefix, dp
                );
            } else {
                println!(
                    "gitsitter: Registered repo {}{}, syncing tracking branches on {}",
                    pkg_prefix,
                    dp,
                    remote_names.join(", ")
                );
            }
            for name in &data.untrusted_remotes {
                let url = data
                    .remote_urls
                    .get(name)
                    .map(|s| s.as_str())
                    .unwrap_or("?");
                let host = crate::config::extract_host(url).unwrap_or_else(|| url.to_string());
                println!(
                    "gitsitter: {}remote '{}' at {} not trusted \u{2014} run 'gitsitter trust {}' to enable syncing",
                    warn_prefix, name, url, host,
                );
            }
        }

        // (prefix, branch name, reason) for each branch that warrants a notice.
        // The explicit allowlist keeps quiet states (Synced, UpstreamGone,
        // history-rewrite, ...) silent — same set as before.
        let mut issues = Vec::new();

        for b in &data.branches {
            let (prefix, reason) = match &b.status {
                BranchState::LocalAheadNotOwned => (
                    pkg_prefix,
                    "unpushed changes (last remote commit by someone else)".to_string(),
                ),
                BranchState::DivergedNotOwned => (
                    pkg_prefix,
                    "diverged (last remote commit by someone else)".to_string(),
                ),
                BranchState::Diverged => (
                    pkg_prefix,
                    "diverged \u{2014} resolve manually (merge or rebase)".to_string(),
                ),
                BranchState::DirtyWorktree => (
                    dirty_prefix,
                    "dirty worktree \u{2014} commit or stash to sync".to_string(),
                ),
                BranchState::Failed(_) => (
                    pkg_prefix,
                    format!("sync error ({})", b.status.status_str().replace('_', " ")),
                ),
                _ => continue,
            };
            issues.push((prefix, b.name.as_str(), reason));
        }

        match issues.len() {
            0 => {}
            1 => {
                let (prefix, branch, reason) = &issues[0];
                println!("gitsitter: {}{}/{}  {}", prefix, dp, branch, reason);
            }
            n => {
                println!("gitsitter: {} \u{2014} {} branches need attention", dp, n);
                for (prefix, branch, reason) in &issues {
                    println!("  {}{}  {}", prefix, branch, reason);
                }
            }
        }
    }
    Ok(())
}
