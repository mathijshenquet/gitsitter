//! Self-update: check for new releases and replace the running binary.
//!
//! Uses GitHub Releases API to find the latest version, downloads the
//! platform-appropriate tarball, and replaces the binary via `self-replace`.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::paths::Paths;

const REPO: &str = "mathijshenquet/gitsitter";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60); // 24h

// ---------------------------------------------------------------------------
// Version check (used by daemon)
// ---------------------------------------------------------------------------

/// Path to the file that caches the latest known version + last check time.
pub fn update_state_path(paths: &Paths) -> PathBuf {
    paths
        .daemon_log
        .parent()
        .expect("daemon_log has parent dir")
        .join("update_check.json")
}

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
pub struct UpdateState {
    pub latest_version: String,
    pub checked_at: u64, // unix timestamp
}

impl UpdateState {
    fn load(path: &Path) -> Option<Self> {
        let data = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&data).ok()
    }

    fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_string(self)?;
        std::fs::write(path, data)?;
        Ok(())
    }

    fn is_stale(&self) -> bool {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        now.saturating_sub(self.checked_at) > CHECK_INTERVAL.as_secs()
    }
}

/// Returns the latest version string if it is newer than the current version,
/// or None if we're up to date or can't determine.
pub fn cached_update_available(paths: &Paths) -> Option<String> {
    let state = UpdateState::load(&update_state_path(paths))?;
    if is_newer(&state.latest_version, CURRENT_VERSION) {
        Some(state.latest_version)
    } else {
        None
    }
}

/// Check GitHub for the latest release. Called by the daemon periodically.
/// Returns Ok(Some(version)) if a newer version exists.
pub async fn check_for_update(paths: &Paths) -> Result<Option<String>> {
    let state_path = update_state_path(paths);

    // Don't check if we recently checked
    if let Some(state) = UpdateState::load(&state_path)
        && !state.is_stale()
    {
        return Ok(if is_newer(&state.latest_version, CURRENT_VERSION) {
            Some(state.latest_version)
        } else {
            None
        });
    }

    let latest = fetch_latest_version().await?;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let state = UpdateState {
        latest_version: latest.clone(),
        checked_at: now,
    };
    // Best-effort save
    let _ = state.save(&state_path);

    Ok(if is_newer(&latest, CURRENT_VERSION) {
        Some(latest)
    } else {
        None
    })
}

// ---------------------------------------------------------------------------
// Self-update (used by CLI)
// ---------------------------------------------------------------------------

/// Perform the self-update: download latest release and replace the binary.
pub async fn self_update(paths: &Paths) -> Result<()> {
    // Skip if installed via nix
    if is_nix_managed() {
        bail!("gitsitter is managed by Nix — update via your flake instead");
    }

    println!("Current version: v{CURRENT_VERSION}");
    println!("Checking for updates...");

    let latest = fetch_latest_version().await?;
    if !is_newer(&latest, CURRENT_VERSION) {
        println!("Already up to date (v{CURRENT_VERSION})");
        return Ok(());
    }

    println!("Updating to {latest}...");

    let target = detect_target()?;
    let archive_name = format!("gitsitter-{target}.tar.gz");
    let url = format!("https://github.com/{REPO}/releases/download/{latest}/{archive_name}");
    let checksums_url = format!("https://github.com/{REPO}/releases/download/{latest}/SHA256SUMS");

    // Download to temp dir
    let tmpdir = tempfile::tempdir().context("failed to create temp dir")?;
    let archive_path = tmpdir.path().join(&archive_name);
    let checksums_path = tmpdir.path().join("SHA256SUMS");

    download_file(&url, &archive_path).await?;
    download_file(&checksums_url, &checksums_path).await?;
    verify_archive_checksum(&archive_path, &archive_name, &checksums_path)?;

    // Extract
    let binary_path = tmpdir.path().join("gitsitter");
    extract_tar_gz(&archive_path, tmpdir.path())?;

    if !binary_path.exists() {
        bail!("extracted archive does not contain 'gitsitter' binary");
    }

    // Replace the running binary
    self_replace::self_replace(&binary_path).context("failed to replace binary")?;

    // Update state cache
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let _ = UpdateState {
        latest_version: latest.clone(),
        checked_at: now,
    }
    .save(&update_state_path(paths));

    println!("Updated to {latest}");
    println!("Run 'gitsitter install' to update the daemon service if needed.");

    Ok(())
}

// ---------------------------------------------------------------------------
// Internals
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
}

async fn fetch_latest_version() -> Result<String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let client = reqwest::Client::builder()
        .user_agent("gitsitter-updater")
        .timeout(Duration::from_secs(10))
        .build()?;

    let resp = client
        .get(&url)
        .send()
        .await
        .context("failed to reach GitHub API")?;

    if !resp.status().is_success() {
        bail!("GitHub API returned {}", resp.status());
    }

    let release: GithubRelease = resp.json().await.context("failed to parse release")?;
    Ok(release.tag_name)
}

async fn download_file(url: &str, dest: &Path) -> Result<()> {
    let client = reqwest::Client::builder()
        .user_agent("gitsitter-updater")
        .timeout(Duration::from_secs(120))
        .build()?;

    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to download {url}"))?;

    if !resp.status().is_success() {
        bail!("download failed: HTTP {}", resp.status());
    }

    let bytes = resp.bytes().await?;
    std::fs::write(dest, &bytes)?;
    Ok(())
}

fn verify_archive_checksum(
    archive_path: &Path,
    archive_name: &str,
    checksums_path: &Path,
) -> Result<()> {
    let manifest = std::fs::read_to_string(checksums_path).context("failed to read SHA256SUMS")?;
    let expected = parse_checksum_for(&manifest, archive_name)
        .with_context(|| format!("checksum for '{archive_name}' not found in SHA256SUMS"))?;
    let actual = compute_sha256(archive_path)?;
    if !actual.eq_ignore_ascii_case(&expected) {
        bail!("checksum mismatch for {archive_name}: expected {expected}, got {actual}");
    }
    Ok(())
}

fn parse_checksum_for(manifest: &str, filename: &str) -> Option<String> {
    for line in manifest.lines() {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        if name == filename {
            return Some(hash.to_string());
        }
    }
    None
}

fn compute_sha256(path: &Path) -> Result<String> {
    let try_cmd = |program: &str, args: &[&str]| -> Option<Result<String>> {
        let output = match std::process::Command::new(program)
            .args(args)
            .arg(path)
            .output()
        {
            Ok(o) => o,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => return Some(Err(e.into())),
        };
        if !output.status.success() {
            return Some(Err(anyhow::anyhow!(
                "{program} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let hash = stdout.split_whitespace().next().unwrap_or("").to_string();
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(Err(anyhow::anyhow!(
                "unexpected {program} output: {}",
                stdout.trim()
            )));
        }
        Some(Ok(hash))
    };

    if let Some(res) = try_cmd("sha256sum", &[]) {
        return res;
    }
    if let Some(res) = try_cmd("shasum", &["-a", "256"]) {
        return res;
    }
    bail!("neither 'sha256sum' nor 'shasum' found to verify release checksum")
}

fn extract_tar_gz(archive: &Path, dest: &Path) -> Result<()> {
    let status = std::process::Command::new("tar")
        .args([
            "xzf",
            &archive.display().to_string(),
            "-C",
            &dest.display().to_string(),
        ])
        .status()
        .context("failed to run tar")?;

    if !status.success() {
        bail!("tar extraction failed");
    }
    Ok(())
}

fn detect_target() -> Result<String> {
    let arch = std::env::consts::ARCH;
    let os = std::env::consts::OS;

    let arch = match arch {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        _ => bail!("unsupported architecture: {arch}"),
    };

    let os = match os {
        "linux" => "unknown-linux-gnu",
        "macos" => "apple-darwin",
        _ => bail!("unsupported OS: {os}"),
    };

    Ok(format!("{arch}-{os}"))
}

/// Compare semver-ish version strings (including optional `-pre` suffixes like
/// `v0.3.0-rc.1`). Returns true if `latest` is newer than `current`.
fn is_newer(latest: &str, current: &str) -> bool {
    fn parse(v: &str) -> Option<(u64, u64, u64, bool, &str)> {
        let v = v.strip_prefix('v').unwrap_or(v);
        let (core, pre) = match v.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (v, None),
        };
        let mut parts = core.splitn(3, '.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        // Stable releases (`is_stable = true`) sort higher than prereleases of the same version.
        Some((major, minor, patch, pre.is_none(), pre.unwrap_or("")))
    }
    match (parse(latest), parse(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// Detect if we're running from the nix store.
fn is_nix_managed() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.starts_with("/nix/store/")))
        .unwrap_or(false)
}

pub fn current_version() -> &'static str {
    CURRENT_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_newer() {
        assert!(is_newer("v0.2.0", "0.1.0"));
        assert!(is_newer("v1.0.0", "0.9.9"));
        assert!(is_newer("0.1.1", "0.1.0"));
        assert!(is_newer("v0.3.0-rc.1", "0.2.4"));
        assert!(is_newer("v0.3.0", "0.3.0-rc.1"));
        assert!(is_newer("v0.3.0-rc.2", "0.3.0-rc.1"));
        assert!(!is_newer("v0.3.0-rc.1", "0.3.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
    }

    #[test]
    fn test_is_nix_managed() {
        // current_exe in tests won't be in /nix/store
        assert!(!is_nix_managed());
    }

    #[test]
    fn test_parse_checksum_for() {
        let manifest = "\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  gitsitter-x86_64-unknown-linux-gnu.tar.gz
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb *gitsitter-aarch64-apple-darwin.tar.gz
";
        assert_eq!(
            parse_checksum_for(manifest, "gitsitter-x86_64-unknown-linux-gnu.tar.gz").as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            parse_checksum_for(manifest, "gitsitter-aarch64-apple-darwin.tar.gz").as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert!(parse_checksum_for(manifest, "missing.tar.gz").is_none());
    }
}
