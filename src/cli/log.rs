//! Cross-platform `gitsitter log` viewer and follower.
//!
//! Reads and filters `daemon.log*` files directly in Rust so it works identically
//! on Linux, macOS, and Windows (no dependency on `cat`, `grep`, or `tail`).
//! When printing interactively on Unix, streams into `less -Rf +G` if available,
//! falling back cleanly to stdout otherwise.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, IsTerminal, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::git_ops;
use crate::paths::Paths;

/// Number of recent matching lines to print initially when running `log -f`.
const FOLLOW_INITIAL_LINES: usize = 50;

/// Poll interval for new bytes in `log -f`.
const FOLLOW_POLL_INTERVAL: Duration = Duration::from_millis(150);

pub async fn handle_log(
    paths: &Paths,
    global: bool,
    follow: bool,
    path: Option<String>,
) -> Result<()> {
    let log_dir = paths
        .daemon_log
        .parent()
        .context("daemon_log has no parent")?;

    let log_files = list_log_files(log_dir)?;
    if log_files.is_empty() {
        println!("No log files found in {}", log_dir.display());
        return Ok(());
    }

    // Resolve repo filter: --global skips filtering, otherwise try to find .git.
    // Normalize using `display_repo_label` so Windows paths match log prefixes.
    let repo_filter = if global {
        None
    } else {
        let target = path
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        match git_ops::discover_repo_id(&target) {
            Ok(repo_id) => Some(crate::daemon::display_repo_label(
                &repo_id.to_string_lossy(),
            )),
            Err(_) => None, // not in a repo — fall back to global
        }
    };

    if follow {
        follow_logs(log_dir, repo_filter.as_deref()).await
    } else {
        stream_or_page(&log_files, repo_filter.as_deref())
    }
}

/// Find all `daemon.log*` files in `log_dir`, sorted chronologically.
fn list_log_files(log_dir: &Path) -> Result<Vec<PathBuf>> {
    if !log_dir.exists() {
        return Ok(Vec::new());
    }
    let mut log_files: Vec<PathBuf> = std::fs::read_dir(log_dir)
        .with_context(|| format!("failed to read log directory: {}", log_dir.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("daemon.log"))
        })
        .collect();
    log_files.sort();
    Ok(log_files)
}

/// Write a line to `writer`, returning `Ok(false)` on `BrokenPipe` (downstream
/// closed, e.g. `| head` or user quit `less`).
fn write_line_checked<W: Write>(writer: &mut W, line: &str) -> io::Result<bool> {
    match writeln!(writer, "{line}") {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e),
    }
}

/// Flush `writer`, returning `Ok(false)` on `BrokenPipe`.
fn flush_checked<W: Write>(writer: &mut W) -> io::Result<bool> {
    match writer.flush() {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e),
    }
}

/// Stream matching lines from `log_files` directly into `writer` with O(1) memory.
fn stream_filtered_lines<W: Write>(
    log_files: &[PathBuf],
    filter: Option<&str>,
    writer: &mut W,
) -> Result<()> {
    let mut buf = Vec::new();
    for path in log_files {
        let file = File::open(path)
            .with_context(|| format!("failed to open log file: {}", path.display()))?;
        let mut reader = BufReader::new(file);
        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            let line = String::from_utf8_lossy(&buf);
            let line = line.trim_end_matches(['\r', '\n']);
            if filter.is_none_or(|f| line.contains(f)) && !write_line_checked(writer, line)? {
                return Ok(());
            }
        }
    }
    let _ = flush_checked(writer)?;
    Ok(())
}

/// Stream `log_files` to an interactive pager (`less -Rf +G`) when stdout is a
/// TTY and `less` is available; otherwise stream directly to stdout.
fn stream_or_page(log_files: &[PathBuf], filter: Option<&str>) -> Result<()> {
    if io::stdout().is_terminal()
        && let Ok(mut child) = std::process::Command::new("less")
            .args(["-Rf", "+G"])
            .stdin(std::process::Stdio::piped())
            .spawn()
    {
        if let Some(stdin) = child.stdin.take() {
            let mut writer = BufWriter::new(stdin);
            let _ = stream_filtered_lines(log_files, filter, &mut writer);
        }
        let _ = child.wait();
        return Ok(());
    }

    let stdout = io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    stream_filtered_lines(log_files, filter, &mut writer)
}

/// Read the last `max_lines` complete matching lines from `path`, returning the
/// open file positioned at the exact number of bytes consumed plus any trailing
/// incomplete line bytes so the follow loop neither replays nor drops records.
fn tail_matching_lines(
    path: &Path,
    filter: Option<&str>,
    max_lines: usize,
) -> Result<(Vec<String>, File, u64, Vec<u8>)> {
    let file =
        File::open(path).with_context(|| format!("failed to open log file: {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut ring: VecDeque<String> = VecDeque::with_capacity(max_lines);
    let mut buf = Vec::new();
    let mut consumed: u64 = 0;
    let mut partial = Vec::new();

    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        consumed += n as u64;
        if buf.ends_with(b"\n") {
            let line = String::from_utf8_lossy(&buf);
            let line = line.trim_end_matches(['\r', '\n']);
            if filter.is_none_or(|f| line.contains(f)) {
                if ring.len() == max_lines {
                    ring.pop_front();
                }
                ring.push_back(line.to_string());
            }
        } else {
            partial.extend_from_slice(&buf);
        }
    }

    let file = reader.into_inner();
    Ok((ring.into_iter().collect(), file, consumed, partial))
}

/// Drain newly appended complete lines from an open `file` starting at `offset`,
/// writing matches to `writer`. Returns `Ok(false)` if downstream closed the pipe.
fn drain_file_lines<W: Write>(
    file: &mut File,
    offset: &mut u64,
    partial: &mut Vec<u8>,
    filter: Option<&str>,
    writer: &mut W,
) -> Result<bool> {
    let len = file.metadata()?.len();
    if len < *offset {
        // File was truncated
        *offset = 0;
        partial.clear();
    }
    if len == *offset {
        return Ok(true);
    }
    file.seek(SeekFrom::Start(*offset))?;

    let mut reader = BufReader::new(file);
    let mut wrote_any = false;
    let mut chunk = Vec::new();

    loop {
        chunk.clear();
        let n = reader.read_until(b'\n', &mut chunk)?;
        if n == 0 {
            break;
        }
        *offset += n as u64;
        partial.extend_from_slice(&chunk);
        if partial.ends_with(b"\n") {
            let line = String::from_utf8_lossy(partial);
            let line = line.trim_end_matches(['\r', '\n']);
            if filter.is_none_or(|f| line.contains(f)) {
                if !write_line_checked(writer, line)? {
                    partial.clear();
                    return Ok(false);
                }
                wrote_any = true;
            }
            partial.clear();
        }
    }

    if wrote_any && !flush_checked(writer)? {
        return Ok(false);
    }
    Ok(true)
}

/// Follow the latest `daemon.log*` file (draining the old handle across daily
/// rotation so no trailing lines are dropped) until Ctrl-C or `BrokenPipe`.
async fn follow_logs(log_dir: &Path, filter: Option<&str>) -> Result<()> {
    let files = list_log_files(log_dir)?;
    let Some(mut current_path) = files.into_iter().last() else {
        println!("No log files found in {}", log_dir.display());
        return Ok(());
    };

    let (initial, mut current_file, mut offset, mut partial) =
        tail_matching_lines(&current_path, filter, FOLLOW_INITIAL_LINES)?;
    {
        let stdout = io::stdout();
        let mut writer = BufWriter::new(stdout.lock());
        for line in &initial {
            if !write_line_checked(&mut writer, line)? {
                return Ok(());
            }
        }
        if !flush_checked(&mut writer)? {
            return Ok(());
        }
    }

    let mut interval = tokio::time::interval(FOLLOW_POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = interval.tick() => {
                // Drain current open file handle first (even if rotated/unlinked).
                {
                    let stdout = io::stdout();
                    let mut writer = BufWriter::new(stdout.lock());
                    if !drain_file_lines(&mut current_file, &mut offset, &mut partial, filter, &mut writer)? {
                        return Ok(());
                    }
                }

                // Check for daily log rotation and switch only after draining old file.
                if let Ok(files) = list_log_files(log_dir)
                    && let Some(latest) = files.into_iter().last()
                    && latest != current_path
                    && let Ok(new_file) = File::open(&latest)
                {
                    current_path = latest;
                    current_file = new_file;
                    offset = 0;
                    partial.clear();

                    let stdout = io::stdout();
                    let mut writer = BufWriter::new(stdout.lock());
                    if !drain_file_lines(&mut current_file, &mut offset, &mut partial, filter, &mut writer)? {
                        return Ok(());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_log_files_filters_and_sorts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("daemon.log.2026-12-02"), "day2\n").unwrap();
        std::fs::write(dir.path().join("daemon.log.2026-12-01"), "day1\n").unwrap();
        std::fs::write(dir.path().join("daemon.pid"), "1234").unwrap();
        std::fs::write(dir.path().join("update_check.json"), "{}").unwrap();

        let files = list_log_files(dir.path()).unwrap();
        let names: Vec<&str> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["daemon.log.2026-12-01", "daemon.log.2026-12-02"]);
    }

    #[test]
    fn stream_filtered_lines_uses_literal_match() {
        let dir = tempfile::tempdir().unwrap();
        let log1 = dir.path().join("daemon.log.2026-12-01");
        let log2 = dir.path().join("daemon.log.2026-12-02");
        std::fs::write(
            &log1,
            "/work/app/.git · synced\n/work/app/Xgit · should not match regex dot\n",
        )
        .unwrap();
        std::fs::write(&log2, "/work/app/.git · pushed :main\n").unwrap();

        let mut out = Vec::new();
        stream_filtered_lines(&[log1, log2], Some("/work/app/.git"), &mut out).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines,
            ["/work/app/.git · synced", "/work/app/.git · pushed :main"]
        );
    }

    #[test]
    fn tail_matching_lines_returns_last_n_and_carries_partial() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("daemon.log.2026-12-02");
        std::fs::write(&log, "a 1\nb 2\na 3\na 4\na 5\na partial").unwrap();

        let (lines, mut file, mut offset, mut partial) =
            tail_matching_lines(&log, Some("a "), 2).unwrap();
        assert_eq!(lines, ["a 4", "a 5"]);
        assert_eq!(offset, std::fs::metadata(&log).unwrap().len());
        assert_eq!(partial, b"a partial");

        // Completing the partial line emits it cleanly without replaying earlier lines.
        let mut appender = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        appender.write_all(b" done\n").unwrap();
        appender.flush().unwrap();

        let mut out = Vec::new();
        let keep_going =
            drain_file_lines(&mut file, &mut offset, &mut partial, Some("a "), &mut out).unwrap();
        assert!(keep_going);
        assert_eq!(String::from_utf8(out).unwrap(), "a partial done\n");
        assert!(partial.is_empty());
    }
}
