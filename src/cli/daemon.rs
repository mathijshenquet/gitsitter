//! `gitsitter daemon ...` lifecycle subcommands.

use anyhow::{Context, Result, bail};

use crate::cli_ui;
use crate::paths::Paths;
use crate::transport::{self, Request, Response};

#[cfg(windows)]
use super::sc_command;
use super::{load_display_opts, roundtrip};

pub async fn handle_daemon_status(paths: &Paths) -> Result<()> {
    let opts = load_display_opts(paths);
    match transport::connect_to_daemon(&paths.socket_path).await {
        Ok(mut stream) => {
            let req = Request::DaemonStatus;
            let resp = roundtrip(&mut stream, &req).await?;
            match resp {
                Response::DaemonStatus {
                    pid,
                    uptime_secs,
                    repos_watched,
                    latest_version,
                } => {
                    let icon = cli_ui::success_icon(opts);
                    println!("{} Daemon is running", icon);
                    println!("  PID:           {}", pid);
                    println!("  Uptime:        {}", format_uptime(uptime_secs));
                    println!("  Repos watched: {}", repos_watched);
                    if let Some(v) = latest_version {
                        println!();
                        println!(
                            "  Update available: {v} (current: v{})",
                            crate::self_update::current_version()
                        );
                        println!("  Run 'gitsitter self-update' to update.");
                    }
                }
                Response::Error { message } => {
                    eprintln!("error: {}", message);
                }
                _ => {
                    eprintln!("unexpected response from daemon");
                }
            }
        }
        Err(_) => {
            println!("\u{00B7} Daemon is not running");
        }
    }
    Ok(())
}

fn format_uptime(secs: u64) -> String {
    if secs < 60 {
        return format!("{}s", secs);
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{}m {}s", mins, secs % 60);
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{}h {}m", hours, mins % 60);
    }
    let days = hours / 24;
    format!("{}d {}h", days, hours % 24)
}

async fn wait_for_daemon_ready(paths: &Paths, timeout: std::time::Duration) -> bool {
    let start = std::time::Instant::now();
    let poll_interval = std::time::Duration::from_millis(50);

    while start.elapsed() < timeout {
        if transport::is_daemon_running(&paths.socket_path) {
            return true;
        }
        tokio::time::sleep(poll_interval).await;
    }

    false
}

async fn wait_for_daemon_stopped(paths: &Paths, timeout: std::time::Duration) -> bool {
    let start = std::time::Instant::now();
    let poll_interval = std::time::Duration::from_millis(50);

    while start.elapsed() < timeout {
        if !transport::is_daemon_running(&paths.socket_path)
            && !crate::daemon::is_daemon_lock_held(&paths.daemon_pid)
        {
            return true;
        }
        tokio::time::sleep(poll_interval).await;
    }

    false
}

pub async fn handle_daemon_start(paths: &Paths) -> Result<()> {
    if transport::is_daemon_running(&paths.socket_path) {
        println!("\u{00B7} Daemon is already running");
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        let plist_path =
            dirs::home_dir().map(|h| h.join("Library/LaunchAgents/com.gitsitter.daemon.plist"));
        if let Some(ref p) = plist_path
            && p.exists()
        {
            let domain_target = format!("gui/{}", unsafe { libc::getuid() });
            let result = tokio::process::Command::new("launchctl")
                .args(["bootstrap", &domain_target, &p.display().to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .status()
                .await;
            if let Ok(status) = result
                && status.success()
            {
                if wait_for_daemon_ready(paths, std::time::Duration::from_secs(3)).await {
                    println!("\u{2713} Daemon started via launchd");
                    return Ok(());
                }
                bail!("launchd accepted the job, but the daemon socket did not appear");
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let systemd_result = tokio::process::Command::new("systemctl")
            .args(["--user", "start", "gitsitter"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .status()
            .await;

        match systemd_result {
            Ok(status) if status.success() => {
                if wait_for_daemon_ready(paths, std::time::Duration::from_secs(3)).await {
                    println!("\u{2713} Daemon started via systemd");
                    return Ok(());
                }
                bail!("systemd accepted the job, but the daemon socket did not appear");
            }
            _ => {
                // systemd not available or unit not installed -- spawn directly
            }
        }
    }

    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "linux")))]
    {
        eprintln!(
            "warning: no supported Unix service manager configured on this platform; starting detached daemon directly"
        );
    }

    #[cfg(windows)]
    {
        let service_result = sc_command(&["start", crate::service::SERVICE_NAME]).await;
        match service_result {
            Ok(output) if output.status.success() => {
                println!("\u{2713} Daemon started via Windows Service Control Manager");
                return Ok(());
            }
            Ok(_) | Err(_) => {
                // Service not installed or SCM unavailable -- spawn directly.
            }
        }
    }

    let exe = std::env::current_exe().context("failed to determine own executable path")?;
    paths.ensure_dirs()?;

    let mut cmd = std::process::Command::new(&exe);
    cmd.args(["daemon", "run"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x00000008;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    let child = cmd.spawn().context("failed to spawn daemon process")?;

    if wait_for_daemon_ready(paths, std::time::Duration::from_secs(3)).await {
        println!("\u{2713} Daemon started, PID: {}", child.id());
        return Ok(());
    }

    bail!(
        "spawned daemon process (PID: {}), but the daemon socket did not appear; check {}",
        child.id(),
        paths.daemon_log.clone().display()
    )
}

pub async fn handle_daemon_stop(paths: &Paths) -> Result<()> {
    #[cfg(windows)]
    {
        let service_result = sc_command(&["stop", crate::service::SERVICE_NAME]).await;
        if let Ok(output) = service_result
            && output.status.success()
        {
            println!("\u{2713} Daemon stopped");
            return Ok(());
        }
    }

    match transport::connect_to_daemon(&paths.socket_path).await {
        Ok(mut stream) => {
            let req = Request::Shutdown;
            let resp = roundtrip(&mut stream, &req).await;
            match resp {
                Ok(Response::Ok { .. }) | Err(_) => println!("\u{2713} Daemon stopped"),
                Ok(Response::Error { message }) => eprintln!("error: {}", message),
                _ => println!("\u{2713} Daemon stopped"),
            }
        }
        Err(_) => {
            println!("\u{00B7} Daemon is not running");
        }
    }
    Ok(())
}

pub async fn handle_daemon_restart(paths: &Paths) -> Result<()> {
    if transport::is_daemon_running(&paths.socket_path)
        && let Ok(mut stream) = transport::connect_to_daemon(&paths.socket_path).await
    {
        let req = Request::Shutdown;
        let _ = roundtrip(&mut stream, &req).await;
        if !wait_for_daemon_stopped(paths, std::time::Duration::from_secs(6)).await {
            bail!("daemon did not stop within 6s; stop it manually and retry");
        }
    }
    handle_daemon_start(paths).await
}

pub async fn handle_daemon_run(paths: &Paths) -> Result<()> {
    crate::daemon::run_daemon(paths).await
}

pub async fn handle_daemon_service() -> Result<()> {
    crate::service::run_service_dispatcher()
}
