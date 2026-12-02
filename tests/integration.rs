use std::path::Path;
use std::time::Duration;

use tempfile::TempDir;

use gitsitter::config::{self, InRepoConfig, RepoConfig, UserConfig};
use gitsitter::paths::Paths;
use gitsitter::transport::{self, Request, Response};

// ===========================================================================
// Helper functions
// ===========================================================================

fn temp_dir() -> TempDir {
    let base = std::env::current_dir()
        .unwrap()
        .join("target")
        .join("test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("gitsitter-test-")
        .tempdir_in(base)
        .unwrap()
}

#[cfg(unix)]
fn create_bare_repo(dir: &Path) -> git2::Repository {
    git2::Repository::init_bare(dir).unwrap()
}

#[cfg(unix)]
fn clone_repo(bare_path: &Path, working_path: &Path) -> git2::Repository {
    let url = format!("file://{}", bare_path.display());
    git2::build::RepoBuilder::new()
        .clone(&url, working_path)
        .unwrap()
}

fn make_commit(repo: &git2::Repository, filename: &str, content: &str, message: &str) {
    let workdir = repo.workdir().expect("not a bare repo");
    let file_path = workdir.join(filename);
    std::fs::write(&file_path, content).unwrap();

    let mut index = repo.index().unwrap();
    index.add_path(Path::new(filename)).unwrap();
    index.write().unwrap();

    let tree_oid = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_oid).unwrap();
    let sig = git2::Signature::now("Test User", "test@example.com").unwrap();

    let parent_commit = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
    let parents: Vec<&git2::Commit> = parent_commit.iter().collect();

    repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parents)
        .unwrap();
}

fn make_commit_as(
    repo: &git2::Repository,
    filename: &str,
    content: &str,
    message: &str,
    name: &str,
    email: &str,
) {
    let workdir = repo.workdir().expect("not a bare repo");
    let file_path = workdir.join(filename);
    std::fs::write(&file_path, content).unwrap();

    let mut index = repo.index().unwrap();
    index.add_path(Path::new(filename)).unwrap();
    index.write().unwrap();

    let tree_oid = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_oid).unwrap();
    let sig = git2::Signature::now(name, email).unwrap();

    let parent_commit = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
    let parents: Vec<&git2::Commit> = parent_commit.iter().collect();

    repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parents)
        .unwrap();
}

/// Build test Paths from a temp base directory.
fn test_paths(base: &Path) -> Paths {
    let config_dir = base.join("config");
    let state_dir = base.join("state");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    Paths {
        config_file: config_dir.join("config.toml"),
        repos_file: config_dir.join("repos.toml"),
        trusted_hosts_file: config_dir.join("trusted_hosts"),
        daemon_log: state_dir.join("daemon.log"),
        daemon_pid: state_dir.join("daemon.pid"),
        socket_path: base.join("gitsitter-test.sock"),
    }
}

// ===========================================================================
// 1. Config Tests
// ===========================================================================

mod config_tests {
    use super::*;

    // -----------------------------------------------------------------------
    // Config parsing tests
    // -----------------------------------------------------------------------

    #[test]
    fn parse_flat_config_toml() {
        let tmp = temp_dir();
        let paths = test_paths(tmp.path());

        let config_toml = r#"
refresh_interval = "120s"
colors = false
emoji = false
notification_cooldown = "10m"
git_path = "/usr/bin/git"
"#;
        std::fs::write(&paths.config_file, config_toml).unwrap();

        // Write repos
        let repos_toml = r#"
["/home/user/project"]
refresh_interval = "30s"
disabled = false
"#;
        std::fs::write(&paths.repos_file, repos_toml).unwrap();

        // Write trusted hosts
        std::fs::write(&paths.trusted_hosts_file, "github.com\nevil.example.com\n").unwrap();

        let cfg = UserConfig::load(&paths).unwrap();

        assert_eq!(cfg.global.refresh_interval, Duration::from_secs(120));
        assert!(!cfg.global.colors);
        assert!(!cfg.global.emoji);
        assert_eq!(cfg.global.notification_cooldown, Duration::from_secs(600));
        assert_eq!(cfg.global.git_path.as_deref(), Some("/usr/bin/git"));

        assert!(cfg.trusted_hosts.contains("github.com"));
        assert!(cfg.trusted_hosts.contains("evil.example.com"));

        let repo_cfg = cfg.repos.get("/home/user/project").unwrap();
        assert_eq!(repo_cfg.refresh_interval, Some(Duration::from_secs(30)));
        assert_eq!(repo_cfg.disabled, Some(config::Disabled::All(false)));
    }

    #[test]
    fn parse_in_repo_config() {
        let tmp = temp_dir();
        let repo_root = tmp.path();
        let toml_str = r#"
refresh_interval = "5m"
"#;
        std::fs::write(repo_root.join(".gitsitter.toml"), toml_str).unwrap();

        let irc = InRepoConfig::load(repo_root).unwrap().unwrap();
        assert_eq!(irc.refresh_interval, Some(Duration::from_secs(300)));
    }

    #[test]
    fn empty_config_uses_defaults() {
        let tmp = temp_dir();
        let paths = test_paths(tmp.path());

        // No files created — all defaults
        let cfg = UserConfig::load(&paths).unwrap();
        assert_eq!(cfg.global.refresh_interval, Duration::from_secs(60));
        assert!(cfg.global.colors);
        assert!(cfg.global.emoji);
        assert_eq!(cfg.global.notification_cooldown, Duration::from_secs(300));
        assert!(cfg.global.git_path.is_none());
        assert!(cfg.trusted_hosts.is_empty());
        assert!(cfg.repos.is_empty());
    }

    #[test]
    fn parse_missing_in_repo_config() {
        let tmp = temp_dir();
        let irc = InRepoConfig::load(tmp.path()).unwrap();
        assert!(irc.is_none());
    }

    #[test]
    fn duration_parsing_60s() {
        let tmp = temp_dir();
        std::fs::write(
            tmp.path().join(".gitsitter.toml"),
            "refresh_interval = \"60s\"",
        )
        .unwrap();
        let irc = InRepoConfig::load(tmp.path()).unwrap().unwrap();
        assert_eq!(irc.refresh_interval, Some(Duration::from_secs(60)));
    }

    #[test]
    fn duration_parsing_5m() {
        let tmp = temp_dir();
        std::fs::write(
            tmp.path().join(".gitsitter.toml"),
            "refresh_interval = \"5m\"",
        )
        .unwrap();
        let irc = InRepoConfig::load(tmp.path()).unwrap().unwrap();
        assert_eq!(irc.refresh_interval, Some(Duration::from_secs(300)));
    }

    #[test]
    fn duration_parsing_1h() {
        let tmp = temp_dir();
        std::fs::write(
            tmp.path().join(".gitsitter.toml"),
            "refresh_interval = \"1h\"",
        )
        .unwrap();
        let irc = InRepoConfig::load(tmp.path()).unwrap().unwrap();
        assert_eq!(irc.refresh_interval, Some(Duration::from_secs(3600)));
    }

    #[test]
    fn duration_parsing_500ms() {
        let tmp = temp_dir();
        std::fs::write(
            tmp.path().join(".gitsitter.toml"),
            "refresh_interval = \"500ms\"",
        )
        .unwrap();
        let irc = InRepoConfig::load(tmp.path()).unwrap().unwrap();
        assert_eq!(irc.refresh_interval, Some(Duration::from_millis(500)));
    }

    // -----------------------------------------------------------------------
    // Config resolution: host trust
    // -----------------------------------------------------------------------

    #[test]
    fn no_default_trusted_hosts() {
        let cfg = UserConfig::default();
        assert!(!cfg.is_host_trusted("github.com"));
        assert!(cfg.trusted_hosts.is_empty());
    }

    #[test]
    fn trusted_hosts_from_file() {
        let tmp = temp_dir();
        let paths = test_paths(tmp.path());
        std::fs::write(&paths.trusted_hosts_file, "github.com\ngitlab.com\n").unwrap();

        let cfg = UserConfig::load(&paths).unwrap();
        assert!(cfg.is_host_trusted("github.com"));
        assert!(cfg.is_host_trusted("gitlab.com"));
        assert!(!cfg.is_host_trusted("evil.example.com"));
    }

    #[test]
    fn unknown_host_untrusted() {
        let cfg = UserConfig::default();
        assert!(!cfg.is_host_trusted("evil.example.com"));
        assert!(!cfg.is_host_trusted("my-private-git.local"));
    }

    #[test]
    fn untrusted_remote_detected() {
        let tmp = temp_dir();
        let paths = test_paths(tmp.path());
        std::fs::write(&paths.trusted_hosts_file, "github.com\n").unwrap();

        let cfg = UserConfig::load(&paths).unwrap();
        assert!(!cfg.is_remote_trusted("git@evil.example.com:user/repo.git"));
        assert!(cfg.is_remote_trusted("git@github.com:user/repo.git"));
        assert!(cfg.is_remote_trusted("")); // no remote = trusted
        assert!(cfg.is_remote_trusted("file:///local/path")); // local = trusted
    }

    #[test]
    fn repo_disabled() {
        let mut cfg = UserConfig::default();
        cfg.repos.insert(
            "/home/user/repo".to_string(),
            RepoConfig {
                disabled: Some(config::Disabled::All(true)),
                ..Default::default()
            },
        );
        assert!(cfg.is_repo_disabled("/home/user/repo"));
        assert!(!cfg.is_repo_disabled("/home/user/other"));
    }

    #[test]
    fn remote_disabled() {
        let mut cfg = UserConfig::default();
        cfg.repos.insert(
            "/home/user/repo".to_string(),
            RepoConfig {
                disabled: Some(config::Disabled::Remotes(vec!["upstream".to_string()])),
                ..Default::default()
            },
        );
        assert!(cfg.is_remote_disabled("/home/user/repo", "upstream"));
        assert!(!cfg.is_remote_disabled("/home/user/repo", "origin"));
        assert!(!cfg.is_repo_disabled("/home/user/repo"));
    }

    // -----------------------------------------------------------------------
    // URL helpers
    // -----------------------------------------------------------------------

    #[test]
    fn extract_host_ssh_scp_style() {
        let host = config::extract_host("git@github.com:user/repo.git");
        assert_eq!(host.as_deref(), Some("github.com"));
    }

    #[test]
    fn extract_host_https() {
        let host = config::extract_host("https://github.com/user/repo.git");
        assert_eq!(host.as_deref(), Some("github.com"));
    }

    #[test]
    fn extract_host_ssh_scheme() {
        let host = config::extract_host("ssh://git@github.com/user/repo.git");
        assert_eq!(host.as_deref(), Some("github.com"));
    }

    // -----------------------------------------------------------------------
    // Trust/untrust and repo operations
    // -----------------------------------------------------------------------

    #[test]
    fn trust_and_untrust_round_trip() {
        let tmp = temp_dir();
        let paths = test_paths(tmp.path());

        UserConfig::trust(&paths, "github.com").unwrap();
        UserConfig::trust(&paths, "gitlab.com").unwrap();

        let cfg = UserConfig::load(&paths).unwrap();
        assert!(cfg.is_host_trusted("github.com"));
        assert!(cfg.is_host_trusted("gitlab.com"));

        UserConfig::untrust(&paths, "github.com").unwrap();

        let cfg = UserConfig::load(&paths).unwrap();
        assert!(!cfg.is_host_trusted("github.com"));
        assert!(cfg.is_host_trusted("gitlab.com"));
    }

    #[test]
    fn update_repo_and_remove_round_trip() {
        let tmp = temp_dir();
        let paths = test_paths(tmp.path());

        UserConfig::update_repo(&paths, "/home/user/project", |repo| {
            repo.refresh_interval = Some(Duration::from_secs(30));
        })
        .unwrap();

        let cfg = UserConfig::load(&paths).unwrap();
        let repo = cfg.repos.get("/home/user/project").unwrap();
        assert_eq!(repo.refresh_interval, Some(Duration::from_secs(30)));

        UserConfig::remove_repo(&paths, "/home/user/project").unwrap();

        let cfg = UserConfig::load(&paths).unwrap();
        assert!(!cfg.repos.contains_key("/home/user/project"));
    }
}

// ===========================================================================
// 2. Transport Protocol Tests
// ===========================================================================

mod transport_tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn request_round_trip() {
        let (mut client, mut server) = duplex(4096);
        let req = Request::ReloadConfig;
        transport::send_request(&mut client, &req).await.unwrap();
        let got = transport::recv_request(&mut server).await.unwrap();
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            serde_json::to_string(&got).unwrap(),
        );
    }

    #[tokio::test]
    async fn response_round_trip() {
        let (mut client, mut server) = duplex(4096);
        let resp = Response::Ok {
            message: "registered".into(),
        };
        transport::send_response(&mut client, &resp).await.unwrap();
        let got = transport::recv_response(&mut server).await.unwrap();
        assert_eq!(
            serde_json::to_string(&resp).unwrap(),
            serde_json::to_string(&got).unwrap(),
        );
    }

    #[tokio::test]
    async fn all_request_variants_serialize() {
        let variants: Vec<Request> = vec![
            Request::Status {
                repo_path: Some("/repo".into()),
                global: false,
            },
            Request::Status {
                repo_path: None,
                global: true,
            },
            Request::Sync {
                repo_path: Some("/repo".into()),
                all: false,
            },
            Request::Sync {
                repo_path: None,
                all: true,
            },
            Request::ReloadConfig,
            Request::PromptCheck {
                repo_path: "/repo".into(),
            },
            Request::DaemonStatus,
            Request::Shutdown,
        ];

        for req in &variants {
            let (mut client, mut server) = duplex(4096);
            transport::send_request(&mut client, req).await.unwrap();
            let got = transport::recv_request(&mut server).await.unwrap();
            assert_eq!(
                serde_json::to_string(req).unwrap(),
                serde_json::to_string(&got).unwrap(),
            );
        }
    }

    #[tokio::test]
    async fn all_response_variants_serialize() {
        let variants: Vec<Response> = vec![
            Response::Ok {
                message: "done".into(),
            },
            Response::Error {
                message: "fail".into(),
            },
            Response::Status {
                data: transport::StatusData {
                    repo_id: "id".into(),
                    display_path: "/path".into(),
                    last_sync: None,
                    branches: vec![transport::BranchStatusData {
                        name: "main".into(),
                        upstream: Some("origin/main".into()),
                        status: gitsitter::sync::BranchState::Synced,
                        last_action: None,
                        error_message: None,
                    }],
                    untrusted_remotes: vec![],
                    untrusted_hosts: vec![],
                    disabled_remotes: vec![],
                    remote_urls: std::collections::HashMap::new(),
                    newly_registered: false,
                },
            },
            Response::GlobalStatus {
                repos: vec![transport::RepoStatusData {
                    display_path: "/path".into(),
                    status_summary: "1 synced".into(),
                    last_sync: None,
                }],
            },
            Response::DaemonStatus {
                pid: 1234,
                uptime_secs: 3600,
                repos_watched: 5,
                latest_version: None,
            },
        ];

        for resp in &variants {
            let (mut client, mut server) = duplex(8192);
            transport::send_response(&mut client, resp).await.unwrap();
            let got = transport::recv_response(&mut server).await.unwrap();
            assert_eq!(
                serde_json::to_string(resp).unwrap(),
                serde_json::to_string(&got).unwrap(),
            );
        }
    }
}

// ===========================================================================
// 3. Git Operations Tests
// ===========================================================================

mod git_ops_tests {
    use super::*;
    use gitsitter::git_ops;

    #[test]
    fn discover_repo_id_finds_git_dir() {
        let tmp = temp_dir();
        let repo = git2::Repository::init(tmp.path()).unwrap();
        make_commit(&repo, "README.md", "hello", "Initial commit");

        let repo_id = git_ops::discover_repo_id(tmp.path()).unwrap();
        assert!(repo_id.exists());
        assert!(repo_id.is_dir());
    }

    #[test]
    fn get_display_path_returns_working_tree() {
        let tmp = temp_dir();
        let repo = git2::Repository::init(tmp.path()).unwrap();
        make_commit(&repo, "README.md", "hello", "Initial commit");

        let repo_id = git_ops::discover_repo_id(tmp.path()).unwrap();
        let display = git_ops::get_display_path(&repo_id).unwrap();
        assert_eq!(
            display.canonicalize().unwrap(),
            tmp.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn list_branches_finds_default_branch() {
        let tmp = temp_dir();
        let repo = git2::Repository::init(tmp.path()).unwrap();
        make_commit(&repo, "README.md", "hello", "Initial commit");

        let repo_id = git_ops::discover_repo_id(tmp.path()).unwrap();
        let branches = git_ops::list_branches(&repo_id).unwrap();
        assert!(!branches.is_empty());
        let names: Vec<&str> = branches.iter().map(|b| b.name.as_str()).collect();
        assert!(
            names.contains(&"main") || names.contains(&"master"),
            "expected 'main' or 'master', got: {:?}",
            names
        );
    }

    #[test]
    fn is_valid_repo_true_for_repo() {
        let tmp = temp_dir();
        git2::Repository::init(tmp.path()).unwrap();
        assert!(git_ops::is_valid_repo(tmp.path()));
    }

    #[test]
    fn is_valid_repo_false_for_random_dir() {
        let tmp = temp_dir();
        assert!(!git_ops::is_valid_repo(tmp.path()));
    }

    #[test]
    fn is_operation_in_progress_false_normally() {
        let tmp = temp_dir();
        let repo = git2::Repository::init(tmp.path()).unwrap();
        make_commit(&repo, "README.md", "hello", "Initial commit");

        let repo_id = git_ops::discover_repo_id(tmp.path()).unwrap();
        assert!(!git_ops::is_operation_in_progress(&repo_id));
    }

    #[test]
    fn is_operation_in_progress_true_with_index_lock() {
        let tmp = temp_dir();
        let repo = git2::Repository::init(tmp.path()).unwrap();
        make_commit(&repo, "README.md", "hello", "Initial commit");

        let repo_id = git_ops::discover_repo_id(tmp.path()).unwrap();
        let lock_path = repo_id.join("index.lock");
        std::fs::write(&lock_path, "").unwrap();

        assert!(git_ops::is_operation_in_progress(&repo_id));

        std::fs::remove_file(&lock_path).unwrap();
    }

    #[test]
    fn worktree_operation_in_progress_sees_linked_worktree_lock() {
        let tmp = temp_dir();
        let repo = git2::Repository::init(tmp.path().join("main")).unwrap();
        make_commit(&repo, "README.md", "hello", "Initial commit");
        let wt_path = tmp.path().join("linked");
        let wt = repo.worktree("linked", &wt_path, None).unwrap();

        let repo_id = git_ops::discover_repo_id(&wt_path).unwrap();
        assert!(!git_ops::is_worktree_operation_in_progress(&wt_path));

        let lock_path = repo_id
            .join("worktrees")
            .join(wt.name().unwrap())
            .join("index.lock");
        std::fs::write(&lock_path, "").unwrap();

        assert!(git_ops::is_worktree_operation_in_progress(&wt_path));
        // The common-dir check alone misses it — the gap this guards.
        assert!(!git_ops::is_operation_in_progress(&repo_id));
    }

    #[test]
    fn is_worktree_dirty_clean_repo() {
        let tmp = temp_dir();
        let repo = git2::Repository::init(tmp.path()).unwrap();
        make_commit(&repo, "README.md", "hello", "Initial commit");

        let dirty = git_ops::is_worktree_dirty(tmp.path()).unwrap();
        assert!(!dirty);
    }

    #[test]
    fn is_worktree_dirty_modified_file() {
        let tmp = temp_dir();
        let repo = git2::Repository::init(tmp.path()).unwrap();
        make_commit(&repo, "README.md", "hello", "Initial commit");

        std::fs::write(tmp.path().join("README.md"), "modified content").unwrap();
        let dirty = git_ops::is_worktree_dirty(tmp.path()).unwrap();
        assert!(dirty);
    }

    #[test]
    fn get_current_user_email_reads_config() {
        let tmp = temp_dir();
        let repo = git2::Repository::init(tmp.path()).unwrap();
        repo.config()
            .unwrap()
            .set_str("user.email", "me@example.com")
            .unwrap();

        let repo_id = git_ops::discover_repo_id(tmp.path()).unwrap();
        let email = git_ops::get_current_user_email(&repo_id).unwrap();
        assert_eq!(email.as_deref(), Some("me@example.com"));
    }

    #[cfg(unix)]
    #[test]
    fn is_branch_owned_by_user() {
        // Set up bare + clone to have a proper upstream
        let tmp = temp_dir();
        let bare_dir = tmp.path().join("bare");
        let work_dir = tmp.path().join("work");

        let _bare = create_bare_repo(&bare_dir);
        let work = clone_repo(&bare_dir, &work_dir);

        // Configure user email in the working repo
        work.config()
            .unwrap()
            .set_str("user.email", "me@example.com")
            .unwrap();

        // Make a commit as "me" and push
        make_commit_as(
            &work,
            "file.txt",
            "content",
            "my commit",
            "Me",
            "me@example.com",
        );
        // Push to origin
        let mut remote = work.find_remote("origin").unwrap();
        let branch = work.head().unwrap().shorthand().unwrap().to_string();
        remote
            .push(&[&format!("refs/heads/{}", branch)], None)
            .unwrap();
        drop(remote);

        // Fetch to update remote tracking refs
        let mut remote = work.find_remote("origin").unwrap();
        remote.fetch::<&str>(&[], None, None).unwrap();

        let repo_id = git_ops::discover_repo_id(work_dir.as_path()).unwrap();
        assert!(git_ops::is_branch_owned_by_user(&repo_id, &branch).unwrap());

        // Now push a commit from a different user
        make_commit_as(
            &work,
            "file2.txt",
            "other",
            "their commit",
            "Other",
            "other@example.com",
        );
        let mut remote = work.find_remote("origin").unwrap();
        remote
            .push(&[&format!("refs/heads/{}", branch)], None)
            .unwrap();
        drop(remote);

        let mut remote = work.find_remote("origin").unwrap();
        remote.fetch::<&str>(&[], None, None).unwrap();

        // Now the upstream tip is by "other" — should not be owned
        assert!(!git_ops::is_branch_owned_by_user(&repo_id, &branch).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn detect_history_rewrite_none_for_normal_divergence() {
        // Normal divergence: both sides add new commits on top of a shared base.
        // The reflog shows the branch always advancing forward, so no rewrite is detected.
        let tmp = temp_dir();
        let bare_dir = tmp.path().join("bare");
        let work_dir = tmp.path().join("work");

        let _bare = create_bare_repo(&bare_dir);
        let work = clone_repo(&bare_dir, &work_dir);

        // Initial commit + push
        make_commit(&work, "a.txt", "a", "initial");
        let branch = work.head().unwrap().shorthand().unwrap().to_string();
        let mut remote = work.find_remote("origin").unwrap();
        remote
            .push(&[&format!("refs/heads/{}", branch)], None)
            .unwrap();
        drop(remote);

        // Simulate remote advancing: push a commit directly to bare
        {
            let bare_repo = git2::Repository::open(&bare_dir).unwrap();
            let head_oid = bare_repo.head().unwrap().target().unwrap();
            let head_commit = bare_repo.find_commit(head_oid).unwrap();
            let tree = head_commit.tree().unwrap();
            // Create a new blob + tree for the remote commit
            let blob_oid = bare_repo.blob(b"remote content").unwrap();
            let mut tb = bare_repo.treebuilder(Some(&tree)).unwrap();
            tb.insert("remote.txt", blob_oid, 0o100644).unwrap();
            let new_tree_oid = tb.write().unwrap();
            let new_tree = bare_repo.find_tree(new_tree_oid).unwrap();
            let sig = git2::Signature::now("Remote", "remote@example.com").unwrap();
            bare_repo
                .commit(
                    Some(&format!("refs/heads/{}", branch)),
                    &sig,
                    &sig,
                    "remote commit",
                    &new_tree,
                    &[&head_commit],
                )
                .unwrap();
        }

        // Add a local commit (normal divergence — local just advances)
        make_commit(&work, "b.txt", "b", "local commit");

        // Fetch to get the remote advance
        let mut remote = work.find_remote("origin").unwrap();
        remote.fetch::<&str>(&[], None, None).unwrap();
        drop(remote);

        let repo_id = git_ops::discover_repo_id(work_dir.as_path()).unwrap();
        let analysis = git_ops::analyze_merge(&repo_id, &branch).unwrap();
        assert_eq!(analysis, git_ops::MergeAnalysis::Diverged);

        let rewrite = git_ops::detect_history_rewrite(&repo_id, &branch).unwrap();
        assert_eq!(rewrite, git_ops::HistoryRewrite::None);
    }

    #[cfg(unix)]
    #[test]
    fn detect_history_rewrite_remote_unchanged() {
        // Simulate: user publishes commits, then rewrites local history (e.g. rebase -i).
        // Remote stays at the old published tip.
        let tmp = temp_dir();
        let bare_dir = tmp.path().join("bare");
        let work_dir = tmp.path().join("work");

        let _bare = create_bare_repo(&bare_dir);
        let work = clone_repo(&bare_dir, &work_dir);

        // Commit A + push
        make_commit(&work, "a.txt", "a", "commit A");
        let branch = work.head().unwrap().shorthand().unwrap().to_string();
        let mut remote = work.find_remote("origin").unwrap();
        remote
            .push(&[&format!("refs/heads/{}", branch)], None)
            .unwrap();
        drop(remote);

        // Commit B + push (this is the published tip H that will become R)
        make_commit(&work, "b.txt", "b", "commit B");
        let mut remote = work.find_remote("origin").unwrap();
        remote
            .push(&[&format!("refs/heads/{}", branch)], None)
            .unwrap();
        drop(remote);

        // Now "rewrite" local history: reset to commit A and make a new commit.
        // This simulates `git rebase -i` that squashed B away.
        let published_oid = work.head().unwrap().target().unwrap();
        let commit_a = work.find_commit(published_oid).unwrap().parent(0).unwrap();
        work.reset(commit_a.as_object(), git2::ResetType::Hard, None)
            .unwrap();
        // Make a new, different commit (the rewritten history)
        make_commit(&work, "c.txt", "c", "rewritten commit C");

        // Fetch to update tracking refs
        let mut remote = work.find_remote("origin").unwrap();
        remote.fetch::<&str>(&[], None, None).unwrap();
        drop(remote);

        let repo_id = git_ops::discover_repo_id(work_dir.as_path()).unwrap();
        let analysis = git_ops::analyze_merge(&repo_id, &branch).unwrap();
        assert_eq!(analysis, git_ops::MergeAnalysis::Diverged);

        let rewrite = git_ops::detect_history_rewrite(&repo_id, &branch).unwrap();
        assert_eq!(rewrite, git_ops::HistoryRewrite::RemoteUnchanged);
    }

    #[cfg(unix)]
    #[test]
    fn detect_history_rewrite_remote_advanced() {
        // Simulate: user publishes commits, then rewrites local history,
        // but remote has also advanced past the old published tip.
        let tmp = temp_dir();
        let bare_dir = tmp.path().join("bare");
        let work_dir = tmp.path().join("work");

        let _bare = create_bare_repo(&bare_dir);
        let work = clone_repo(&bare_dir, &work_dir);

        // Commit A + push (base)
        make_commit(&work, "a.txt", "a", "commit A");
        let branch = work.head().unwrap().shorthand().unwrap().to_string();
        let mut remote = work.find_remote("origin").unwrap();
        remote
            .push(&[&format!("refs/heads/{}", branch)], None)
            .unwrap();
        drop(remote);

        let base_oid = work.head().unwrap().target().unwrap();

        // Commit B + push (published tip — this becomes H in the reflog)
        make_commit(&work, "b.txt", "b", "commit B");
        let mut remote = work.find_remote("origin").unwrap();
        remote
            .push(&[&format!("refs/heads/{}", branch)], None)
            .unwrap();
        drop(remote);

        // "Rewrite" local: reset back to A, then create a different commit
        let commit_a = work.find_commit(base_oid).unwrap();
        work.reset(commit_a.as_object(), git2::ResetType::Hard, None)
            .unwrap();
        make_commit(&work, "d.txt", "d", "rewritten commit D");

        // Simulate remote advancing past the published tip B
        {
            let bare_repo = git2::Repository::open(&bare_dir).unwrap();
            let head_oid = bare_repo.head().unwrap().target().unwrap();
            let head_commit = bare_repo.find_commit(head_oid).unwrap();
            let tree = head_commit.tree().unwrap();
            let blob_oid = bare_repo.blob(b"remote extra").unwrap();
            let mut tb = bare_repo.treebuilder(Some(&tree)).unwrap();
            tb.insert("remote_extra.txt", blob_oid, 0o100644).unwrap();
            let new_tree_oid = tb.write().unwrap();
            let new_tree = bare_repo.find_tree(new_tree_oid).unwrap();
            let sig = git2::Signature::now("Remote", "remote@example.com").unwrap();
            bare_repo
                .commit(
                    Some(&format!("refs/heads/{}", branch)),
                    &sig,
                    &sig,
                    "remote advance",
                    &new_tree,
                    &[&head_commit],
                )
                .unwrap();
        }

        // Fetch
        let mut remote = work.find_remote("origin").unwrap();
        remote.fetch::<&str>(&[], None, None).unwrap();
        drop(remote);

        let repo_id = git_ops::discover_repo_id(work_dir.as_path()).unwrap();
        let analysis = git_ops::analyze_merge(&repo_id, &branch).unwrap();
        assert_eq!(analysis, git_ops::MergeAnalysis::Diverged);

        let rewrite = git_ops::detect_history_rewrite(&repo_id, &branch).unwrap();
        assert_eq!(rewrite, git_ops::HistoryRewrite::RemoteAdvanced);
    }
}

// ===========================================================================
// 4. Daemon Sync Regression Tests
// ===========================================================================

#[cfg(unix)]
mod daemon_sync_regression_tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Instant;

    use tokio::sync::{Notify, RwLock, watch};

    use super::*;
    use gitsitter::config::Disabled;
    use gitsitter::daemon::{self, ConfigCell, Daemon, TrackedRepo};
    use gitsitter::forge::ForgeCache;
    use gitsitter::git_ops;
    use gitsitter::sync::BranchState;

    fn make_daemon(
        paths: Paths,
        config: UserConfig,
        repo_id: &str,
        display_path: &str,
    ) -> Arc<Daemon> {
        let remote_urls = git_ops::get_all_remote_urls(Path::new(repo_id)).unwrap_or_default();
        let mut repos = HashMap::new();
        repos.insert(
            repo_id.to_string(),
            TrackedRepo::new(repo_id.to_string(), display_path.to_string(), remote_urls),
        );
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        Arc::new(Daemon {
            paths,
            config: ConfigCell::new(config),
            start_time: Instant::now(),
            repos: RwLock::new(repos),
            sync_notify: Notify::new(),
            shutdown_tx,
            forge_cache: ForgeCache::new(),
            latest_version: RwLock::new(None),
        })
    }

    fn setup_tracked_clone(tmp: &Path) -> (std::path::PathBuf, std::path::PathBuf, String) {
        let bare_dir = tmp.join("origin.git");
        let work_dir = tmp.join("work");
        create_bare_repo(&bare_dir);
        let repo = clone_repo(&bare_dir, &work_dir);
        repo.config()
            .unwrap()
            .set_str("user.name", "Test User")
            .unwrap();
        repo.config()
            .unwrap()
            .set_str("user.email", "test@example.com")
            .unwrap();

        make_commit(&repo, "README.md", "# hello", "initial");
        let branch = repo.head().unwrap().shorthand().unwrap().to_string();
        let mut remote = repo.find_remote("origin").unwrap();
        remote
            .push(&[&format!("refs/heads/{branch}")], None)
            .unwrap();
        drop(remote);

        // Fetch and set upstream tracking ref
        let mut remote = repo.find_remote("origin").unwrap();
        remote.fetch::<&str>(&[], None, None).unwrap();
        drop(remote);
        let mut local_branch = repo.find_branch(&branch, git2::BranchType::Local).unwrap();
        local_branch
            .set_upstream(Some(&format!("origin/{branch}")))
            .unwrap();

        (bare_dir, work_dir, branch)
    }

    #[tokio::test]
    async fn disabled_remote_is_not_pushed() {
        let tmp = temp_dir();
        let (bare_dir, work_dir, branch) = setup_tracked_clone(tmp.path());
        let bare_before = git2::Repository::open(&bare_dir)
            .unwrap()
            .find_reference(&format!("refs/heads/{branch}"))
            .unwrap()
            .target()
            .unwrap();

        // Make a local commit ahead of origin
        let repo = git2::Repository::open(&work_dir).unwrap();
        make_commit(&repo, "local.txt", "do not push", "local commit");

        let repo_id = git_ops::discover_repo_id(&work_dir)
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut cfg = UserConfig::default();
        cfg.repos.insert(
            repo_id.clone(),
            RepoConfig {
                refresh_interval: None,
                disabled: Some(Disabled::Remotes(vec!["origin".to_string()])),
            },
        );
        let daemon = make_daemon(
            test_paths(tmp.path()),
            cfg,
            &repo_id,
            &work_dir.to_string_lossy(),
        );

        let events = daemon::sync_repo(&daemon, &repo_id).await.unwrap();
        assert!(events.is_empty(), "disabled remote should emit no events");

        let bare_after = git2::Repository::open(&bare_dir)
            .unwrap()
            .find_reference(&format!("refs/heads/{branch}"))
            .unwrap()
            .target()
            .unwrap();
        assert_eq!(
            bare_before, bare_after,
            "disabled remote must not be pushed"
        );
    }

    #[tokio::test]
    async fn untrusted_remote_is_not_pushed_or_fetched() {
        let tmp = temp_dir();
        let (_bare_dir, work_dir, branch) = setup_tracked_clone(tmp.path());

        let repo = git2::Repository::open(&work_dir).unwrap();
        // Point origin to an untrusted remote host URL
        repo.remote_set_url("origin", "https://untrusted.example/org/repo.git")
            .unwrap();
        make_commit(&repo, "secret.txt", "local only", "local commit");

        let repo_id = git_ops::discover_repo_id(&work_dir)
            .unwrap()
            .to_string_lossy()
            .to_string();
        // UserConfig::default() has no trusted hosts
        let daemon = make_daemon(
            test_paths(tmp.path()),
            UserConfig::default(),
            &repo_id,
            &work_dir.to_string_lossy(),
        );

        let events = daemon::sync_repo(&daemon, &repo_id).await.unwrap();
        assert!(
            events.is_empty(),
            "untrusted remote must be completely skipped (no fetch or push)"
        );

        let repos = daemon.repos.read().await;
        let tr = &repos[&repo_id];
        assert!(
            !tr.branches.contains_key(&branch),
            "branch on untrusted remote should not be processed"
        );
        assert_eq!(
            tr.backoff.fetch_consecutive_failures, 0,
            "skipping untrusted remotes must not accumulate fetch backoff"
        );
    }

    #[tokio::test]
    async fn fast_forward_ref_updates_non_checked_out_branch_in_single_sync() {
        let tmp = temp_dir();
        let (bare_dir, work_dir, main_branch) = setup_tracked_clone(tmp.path());

        // Create and push a second branch, then switch back to main_branch so
        // `feature` is NOT checked out.
        let repo = git2::Repository::open(&work_dir).unwrap();
        let head_commit = repo.head().unwrap().peel_to_commit().unwrap();
        let mut feature = repo.branch("feature", &head_commit, false).unwrap();
        let mut remote = repo.find_remote("origin").unwrap();
        remote.push(&["refs/heads/feature"], None).unwrap();
        remote.fetch::<&str>(&[], None, None).unwrap();
        drop(remote);
        feature.set_upstream(Some("origin/feature")).unwrap();
        drop(feature);

        // Advance origin/feature directly in the bare repo (simulating another dev)
        let new_remote_oid = {
            let bare = git2::Repository::open(&bare_dir).unwrap();
            let tip = bare
                .find_reference("refs/heads/feature")
                .unwrap()
                .peel_to_commit()
                .unwrap();
            let tree = tip.tree().unwrap();
            let blob = bare.blob(b"from remote").unwrap();
            let mut tb = bare.treebuilder(Some(&tree)).unwrap();
            tb.insert("remote.txt", blob, 0o100644).unwrap();
            let new_tree = bare.find_tree(tb.write().unwrap()).unwrap();
            let sig = git2::Signature::now("Other Dev", "other@example.com").unwrap();
            bare.commit(
                Some("refs/heads/feature"),
                &sig,
                &sig,
                "remote commit on feature",
                &new_tree,
                &[&tip],
            )
            .unwrap()
        };

        let repo_id = git_ops::discover_repo_id(&work_dir)
            .unwrap()
            .to_string_lossy()
            .to_string();
        let daemon = make_daemon(
            test_paths(tmp.path()),
            UserConfig::default(),
            &repo_id,
            &work_dir.to_string_lossy(),
        );

        // ONE sync cycle must fetch AND update-ref `feature` to `new_remote_oid`
        let _ = daemon::sync_repo(&daemon, &repo_id).await.unwrap();

        let local_feature_oid = repo
            .find_reference("refs/heads/feature")
            .unwrap()
            .target()
            .unwrap();
        assert_eq!(
            local_feature_oid, new_remote_oid,
            "FastForwardRef must update to the freshly fetched remote OID in a single sync"
        );
        // Ensure main_branch is still checked out
        assert_eq!(repo.head().unwrap().shorthand(), Some(main_branch.as_str()));

        // A second UpToDate sync must preserve `last_pull_at` on `feature`
        let _ = daemon::sync_repo(&daemon, &repo_id).await.unwrap();
        {
            let repos = daemon.repos.read().await;
            let state = &repos[&repo_id].branches["feature"];
            assert_eq!(state.state, BranchState::Synced);
            assert!(
                state.last_pull_at.is_some(),
                "last_pull_at should be preserved across subsequent UpToDate scans"
            );
        }

        // Deleting local `feature` must prune it from daemon state on next sync
        repo.find_branch("feature", git2::BranchType::Local)
            .unwrap()
            .delete()
            .unwrap();
        let _ = daemon::sync_repo(&daemon, &repo_id).await.unwrap();
        {
            let repos = daemon.repos.read().await;
            assert!(
                !repos[&repo_id].branches.contains_key("feature"),
                "deleted branch should be pruned from in-memory branch state"
            );
        }
    }

    async fn rpc(socket: &Path, req: &Request) -> Response {
        let mut stream = transport::connect_to_daemon(socket).await.unwrap();
        transport::send_request(&mut stream, req).await.unwrap();
        transport::recv_response(&mut stream).await.unwrap()
    }

    #[tokio::test]
    async fn daemon_ipc_end_to_end_lifecycle() {
        // Use system temp dir so the Unix socket path stays well under 108 bytes.
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(tmp.path());

        // Set up two repos: one active (with 2 branches to check sorting) and one disabled.
        let (_bare1, work1, _branch1) = setup_tracked_clone(&tmp.path().join("r1"));
        {
            let repo1 = git2::Repository::open(&work1).unwrap();
            let tip = repo1.head().unwrap().peel_to_commit().unwrap();
            let mut b_alpha = repo1.branch("alpha", &tip, false).unwrap();
            let mut remote = repo1.find_remote("origin").unwrap();
            remote.push(&["refs/heads/alpha"], None).unwrap();
            remote.fetch::<&str>(&[], None, None).unwrap();
            drop(remote);
            b_alpha.set_upstream(Some("origin/alpha")).unwrap();
        }

        let (_bare2, work2, _) = setup_tracked_clone(&tmp.path().join("r2"));
        let disabled_repo_id = git_ops::discover_repo_id(&work2)
            .unwrap()
            .to_string_lossy()
            .to_string();
        UserConfig::update_repo(&paths, &disabled_repo_id, |entry| {
            entry.disabled = Some(Disabled::All(true));
        })
        .unwrap();

        // Start real daemon on temp socket
        let daemon_paths = paths.clone();
        let daemon_handle = tokio::spawn(async move { daemon::run_daemon(&daemon_paths).await });

        // Wait for socket to become ready
        let ready_deadline = Instant::now() + Duration::from_secs(5);
        while !transport::is_daemon_running(&paths.socket_path) {
            assert!(
                Instant::now() < ready_deadline,
                "daemon socket did not become ready in time"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // Single-instance guard: starting a second daemon on the same socket must fail
        let second = daemon::run_daemon(&paths).await;
        assert!(
            second.is_err(),
            "second daemon run must fail while first daemon is active"
        );
        assert!(
            transport::is_daemon_running(&paths.socket_path),
            "failed second daemon must not break the running daemon's socket"
        );

        // DaemonStatus
        match rpc(&paths.socket_path, &Request::DaemonStatus).await {
            Response::DaemonStatus { repos_watched, .. } => assert_eq!(repos_watched, 0),
            other => panic!("unexpected DaemonStatus response: {other:?}"),
        }

        // PromptCheck on disabled repo must NOT rewrite repos.toml or auto-register
        let repos_before = std::fs::read_to_string(&paths.repos_file).unwrap();
        match rpc(
            &paths.socket_path,
            &Request::PromptCheck {
                repo_path: work2.to_string_lossy().to_string(),
            },
        )
        .await
        {
            Response::Error { message } => assert!(
                message.contains("disabled"),
                "expected disabled message, got: {message}"
            ),
            other => panic!("expected Error for disabled repo, got: {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(&paths.repos_file).unwrap(),
            repos_before,
            "PromptCheck on disabled repo must not modify repos.toml"
        );

        // PromptCheck on active repo auto-registers it
        match rpc(
            &paths.socket_path,
            &Request::PromptCheck {
                repo_path: work1.to_string_lossy().to_string(),
            },
        )
        .await
        {
            Response::Status { data } => assert!(data.newly_registered),
            other => panic!("unexpected PromptCheck response: {other:?}"),
        }

        // Sync active repo and verify branches are sorted and have upstreams cached in-memory
        match rpc(
            &paths.socket_path,
            &Request::Sync {
                repo_path: Some(work1.to_string_lossy().to_string()),
                all: false,
            },
        )
        .await
        {
            Response::SyncComplete { data, .. } => {
                let names: Vec<&str> = data.branches.iter().map(|b| b.name.as_str()).collect();
                let mut sorted = names.clone();
                sorted.sort();
                assert_eq!(names, sorted, "branches should be deterministically sorted");
                assert!(names.contains(&"alpha"));
                assert!(
                    data.branches.iter().all(|b| b.upstream.is_some()),
                    "all synced branches should have cached upstream names"
                );
            }
            other => panic!("unexpected Sync response: {other:?}"),
        }

        // GlobalStatus
        match rpc(
            &paths.socket_path,
            &Request::Status {
                repo_path: None,
                global: true,
            },
        )
        .await
        {
            Response::GlobalStatus { repos } => assert_eq!(repos.len(), 1),
            other => panic!("unexpected GlobalStatus response: {other:?}"),
        }

        // Graceful shutdown
        match rpc(&paths.socket_path, &Request::Shutdown).await {
            Response::Ok { .. } => {}
            other => panic!("unexpected Shutdown response: {other:?}"),
        }

        let res = tokio::time::timeout(Duration::from_secs(6), daemon_handle)
            .await
            .expect("daemon did not shut down in time")
            .expect("daemon task panicked");
        res.expect("daemon exited with error");
        assert!(!paths.socket_path.exists(), "socket should be cleaned up");
        assert!(!paths.daemon_pid.exists(), "PID file should be cleaned up");
    }
}
