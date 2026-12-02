use clap::{Parser, Subcommand};

use gitsitter::cli;
use gitsitter::paths::Paths;

#[derive(Parser)]
#[command(
    name = "gitsitter",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("GIT_COMMIT_HASH"), ")"),
    about = "Keep local branches in sync with remotes"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Show status (default when no command given)
    Status {
        #[arg(short, long)]
        global: bool,
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    #[command(
        long_about = "Check whether a repository's tracking branches are verified in sync.\n\nExit codes:\n  0  verified clean: every branch is synced\n  1  one or more branches need attention (printed on stdout)\n  2  cannot verify the repository state (reason printed on stderr)"
    )]
    Check {
        /// Repository path (defaults to the current directory)
        path: Option<String>,
        /// Force a fresh fetch and sync cycle before checking
        #[arg(long)]
        sync: bool,
    },
    /// Show configuration
    Config,
    /// Enable syncing for a remote (or all remotes with --all)
    Enable {
        /// Remote name to enable
        remote: Option<String>,
        /// Enable all remotes / the whole repo
        #[arg(long)]
        all: bool,
    },
    /// Disable syncing for a remote (or all remotes with --all)
    Disable {
        /// Remote name to disable
        remote: Option<String>,
        /// Disable all remotes / the whole repo
        #[arg(long)]
        all: bool,
        /// Remove repo from config entirely
        #[arg(long)]
        purge: bool,
    },
    /// Trust a remote host (allows syncing with remotes on this host)
    Trust { host: String },
    /// Untrust a remote host
    Untrust { host: String },
    /// Show daemon log (filtered to current repo by default)
    #[clap(alias = "logs")]
    Log {
        /// Show logs for all repos
        #[arg(short, long)]
        global: bool,
        /// Follow log output (tail -f)
        #[arg(short, long)]
        follow: bool,
        /// Path to filter logs for (defaults to current directory)
        path: Option<String>,
    },
    /// Trigger immediate sync
    Sync {
        #[arg(long)]
        all: bool,
    },
    /// Register a repo (usually called by shell hooks)
    Register { path: Option<String> },
    /// Update gitsitter to the latest release
    #[clap(name = "self-update")]
    SelfUpdate,
    /// Install daemon and shell hooks
    Install {
        component: Option<String>,
        shell_name: Option<String>,
    },
    /// Uninstall daemon and shell hooks
    Uninstall { component: Option<String> },
    /// Internal: prompt hook for shell integration
    #[command(hide = true)]
    #[clap(name = "_prompt")]
    Prompt,
    /// Daemon control
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
}

#[derive(Subcommand)]
enum DaemonAction {
    Run,
    #[command(hide = true)]
    Service,
    Start,
    Stop,
    Restart,
    Status,
}

#[tokio::main]
async fn main() {
    let args = Cli::parse();
    let paths = Paths::resolve();

    let result = match args.command {
        None => cli::handle_status(&paths, false, false).await,
        Some(Commands::Status { global, json }) => cli::handle_status(&paths, global, json).await,
        Some(Commands::Check { path, sync }) => {
            std::process::exit(cli::handle_check(&paths, path.as_deref(), sync).await);
        }
        Some(Commands::Config) => cli::handle_config(&paths).await,
        Some(Commands::Enable { remote, all }) => cli::handle_enable(&paths, remote, all).await,
        Some(Commands::Disable { remote, all, purge }) => {
            cli::handle_disable(&paths, remote, all, purge).await
        }
        Some(Commands::Trust { host }) => cli::handle_trust(&paths, &host).await,
        Some(Commands::Untrust { host }) => cli::handle_untrust(&paths, &host).await,
        Some(Commands::Log {
            global,
            follow,
            path,
        }) => cli::handle_log(&paths, global, follow, path).await,
        Some(Commands::Sync { all }) => cli::handle_sync(&paths, all).await,
        Some(Commands::Register { path }) => cli::handle_register(&paths, path).await,
        Some(Commands::SelfUpdate) => gitsitter::self_update::self_update(&paths).await,
        Some(Commands::Install {
            component,
            shell_name,
        }) => cli::handle_install(component, shell_name).await,
        Some(Commands::Uninstall { component }) => cli::handle_uninstall(component).await,
        Some(Commands::Prompt) => cli::handle_prompt(&paths).await,
        Some(Commands::Daemon { action }) => match action {
            DaemonAction::Run => cli::handle_daemon_run(&paths).await,
            DaemonAction::Service => cli::handle_daemon_service().await,
            DaemonAction::Start => cli::handle_daemon_start(&paths).await,
            DaemonAction::Stop => cli::handle_daemon_stop(&paths).await,
            DaemonAction::Restart => cli::handle_daemon_restart(&paths).await,
            DaemonAction::Status => cli::handle_daemon_status(&paths).await,
        },
    };

    if let Err(e) = result {
        eprintln!("error: {:#}", e);
        std::process::exit(1);
    }
}
