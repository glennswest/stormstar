//! StormStar — Lightweight RPM content management.

use clap::Parser;

use stormstar::config::Config;

#[derive(Parser)]
#[command(name = "stormstar", version, about = "Lightweight RPM and APT content management")]
struct Cli {
    /// Path to configuration file
    #[arg(short, long, default_value = "/etc/stormstar/stormstar.toml")]
    config: String,

    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Start the StormStar server
    Serve,

    /// Repository management
    Repo {
        #[command(subcommand)]
        action: stormstar::cli::RepoAction,
    },

    /// Content view management
    Cv {
        #[command(subcommand)]
        action: stormstar::cli::CvAction,
    },

    /// Lifecycle environment management
    Env {
        #[command(subcommand)]
        action: stormstar::cli::EnvAction,
    },

    /// Host management
    Host {
        #[command(subcommand)]
        action: stormstar::cli::HostAction,
    },

    /// Activation key management
    Key {
        #[command(subcommand)]
        action: stormstar::cli::KeyAction,
    },

    /// Errata management
    Errata {
        #[command(subcommand)]
        action: stormstar::cli::ErrataAction,
    },

    /// Channels of our own packages: upload, promote, export
    Channel(stormstar::cli_channel::ChannelArgs),

    /// Make an API token: prints it once, and the configuration that admits it
    Token {
        /// Who holds it; recorded with each upload and promotion
        #[arg(long)]
        name: String,
        /// What it may do
        #[arg(long, value_enum, required = true, value_delimiter = ',')]
        can: Vec<stormstar::config::Right>,
        /// Channels it is good for (default: all)
        #[arg(long, value_delimiter = ',')]
        channels: Vec<String>,
        /// Source repositories its uploads may name, e.g. owner/name or owner/name* (default: any)
        #[arg(long, value_delimiter = ',')]
        source_repos: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // Load config (use defaults if file doesn't exist for serve)
    let config = if std::path::Path::new(&cli.config).exists() {
        Config::from_file(&cli.config)?
    } else {
        match &cli.command {
            Command::Serve => {
                tracing::info!("No config file found, using defaults");
                Config::default()
            }
            _ => Config::default(),
        }
    };

    match cli.command {
        Command::Serve => {
            // Init logging
            let filter = config.log_level.as_deref().unwrap_or("info");
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .init();

            tracing::info!("StormStar v{} starting", env!("CARGO_PKG_VERSION"));
            stormstar::server::serve(config, shutdown_signal()).await?;

            tracing::info!("Shutdown complete");
        }
        Command::Repo { action } => stormstar::cli::handle_repo(&config, action).await?,
        Command::Cv { action } => stormstar::cli::handle_cv(&config, action).await?,
        Command::Env { action } => stormstar::cli::handle_env(&config, action).await?,
        Command::Host { action } => stormstar::cli::handle_host(&config, action).await?,
        Command::Key { action } => stormstar::cli::handle_key(&config, action).await?,
        Command::Errata { action } => stormstar::cli::handle_errata(&config, action).await?,
        Command::Channel(args) => stormstar::cli_channel::handle(&config, args).await?,
        Command::Token { name, can, channels, source_repos } => {
            stormstar::cli_channel::token(name, can, channels, source_repos)?
        }
    }

    Ok(())
}

async fn shutdown_signal() {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("failed to listen for SIGTERM");
    tokio::select! {
        r = tokio::signal::ctrl_c() => r.expect("failed to listen for Ctrl+C"),
        _ = terminate.recv() => {}
    }
    tracing::info!("Shutting down...");
}
