fn main() {
    // Expose the current git commit hash via env var (used by `--version`).
    // Prefer a hash injected by the build environment (the nix flake passes
    // self.shortRev, since the build sandbox has no .git); otherwise ask git.
    let hash = std::env::var("GIT_COMMIT_HASH")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::process::Command::new("git")
                .args(["rev-parse", "--short", "HEAD"])
                .output()
                .ok()
                .and_then(|o| {
                    if o.status.success() {
                        String::from_utf8(o.stdout)
                            .ok()
                            .map(|s| s.trim().to_string())
                    } else {
                        None
                    }
                })
        })
        .unwrap_or_else(|| "unknown".to_string());

    println!("cargo:rerun-if-env-changed=GIT_COMMIT_HASH");
    println!("cargo:rustc-env=GIT_COMMIT_HASH={hash}");

    // Rebuild when the commit changes. HEAD only changes on branch switches, so
    // also watch the ref it points at (where new commits on a branch land) and
    // packed-refs (where refs live after `git pack-refs`). Only existing paths
    // are emitted: cargo treats a missing one as always stale, which made every
    // build of a tree without `.git` recompile (#24). git resolves the dirs
    // because `.git` is a file in linked worktrees.
    if let (Some(git_dir), Some(common_dir)) = (git_path("--git-dir"), git_path("--git-common-dir"))
    {
        let head_path = git_dir.join("HEAD");
        rerun_if_exists(&head_path);
        rerun_if_exists(&common_dir.join("packed-refs"));
        if let Ok(head) = std::fs::read_to_string(&head_path)
            && let Some(ref_path) = head.strip_prefix("ref: ")
        {
            rerun_if_exists(&common_dir.join(ref_path.trim()));
        }
    }
}

fn git_path(flag: &str) -> Option<std::path::PathBuf> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--path-format=absolute", flag])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8(output.stdout).ok()?;
    Some(std::path::PathBuf::from(path.trim()))
}

fn rerun_if_exists(path: &std::path::Path) {
    if path.exists() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}
