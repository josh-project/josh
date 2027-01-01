use anyhow::Context;
use clap::Parser;

#[derive(Parser)]
#[command(about = "Josh Commit Queue")]
struct Cli {
    /// Path to the data directory (git repository). Defaults to current directory.
    #[arg(long, global = true)]
    data_dir: Option<std::path::PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(clap::Subcommand)]
enum Commands {
    /// Initialize metarepo
    Init,
    /// Start HTTP server
    Serve(ServeArgs),
    #[command(flatten)]
    Action(ActionCommands),
}

#[derive(clap::Subcommand)]
enum ActionCommands {
    /// Fetch remotes, collect and record state of conditions
    Fetch,
    /// Single step through the queue, updating the state
    Step,
    /// Push updated metarepo state to remotes
    Push,
}

#[derive(clap::Parser)]
struct ServeArgs {
    /// Port to listen on
    #[arg(long, default_value = "8080")]
    port: u16,
    /// WebSocket URL of the webhook relay server
    #[arg(long)]
    webhook_relay: Option<String>,
    /// Auth token for the webhook relay
    #[arg(long, env = "JOSH_CQ_WEBHOOK_TOKEN", hide_env_values = true)]
    webhook_relay_token: Option<String>,
}

fn open_repo(
    data_dir: Option<&std::path::Path>,
) -> anyhow::Result<(
    std::path::PathBuf,
    std::sync::Arc<josh_core::cache::CacheStack>,
    josh_core::cache::Transaction,
)> {
    let repo = match data_dir {
        Some(dir) => gix::open(dir).context("Failed to open git repository")?,
        None => gix::discover_with_environment_overrides(".").context("Not in a git repository")?,
    };
    let repo_path = repo.workdir().unwrap_or_else(|| repo.git_dir()).to_owned();
    let cache = std::sync::Arc::new(
        josh_core::cache::CacheStack::new()
            .with_backend(josh_core::cache::SledCacheBackend::new(repo.common_dir())),
    );

    let transaction = josh_core::cache::TransactionContext::new(&repo_path, cache.clone())
        .open()
        .context("Failed TransactionContext::open")?;

    Ok((repo_path, cache, transaction))
}

async fn run_serve(args: ServeArgs) -> anyhow::Result<()> {
    let event_tx = josh_cq::cq::spawn_serve_task();
    let app = josh_cq::cq::make_router(event_tx);

    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], args.port));
    println!("Listening on {}", addr);

    let _webhook_client = match (args.webhook_relay, args.webhook_relay_token) {
        (Some(ws_url), Some(auth_token)) => {
            let config = josh_test_webhook_client::WebhookClientConfig {
                ws_url,
                auth_token,
                webhook_url: format!("http://{}/v1/webhook", addr),
            };
            println!("Forwarding webhooks from {}", config.ws_url);
            Some(josh_test_webhook_client::connect(&config).await?)
        }
        (None, None) => None,
        _ => {
            return Err(anyhow::anyhow!(
                "--webhook-relay and --webhook-relay-token must be provided together"
            ));
        }
    };

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _flush_guard = josh_core::memodb::FlushGuard::new();

    let cli = Cli::parse();

    match cli.command {
        Commands::Init => {
            let (_repo_path, _cache, transaction) = open_repo(cli.data_dir.as_deref())?;
            const MASTER: &str = "refs/heads/master";

            anyhow::ensure!(transaction.repo().is_bare(), "Metarepo must be bare");
            if transaction.resolve_ref(MASTER)?.is_some() {
                anyhow::bail!("Metarepo master already exists");
            }

            let signature = josh_core::git::user_signature(&transaction)?;
            let commit = josh_core::objects::write_commit(
                transaction.odb(),
                josh_core::filter::tree::empty_id(),
                &[],
                &signature,
                &signature,
                "Initialize metarepo",
            )?;
            transaction.update_ref(
                MASTER,
                josh_core::cache::Expected::Absent,
                commit,
                "josh-cq init",
            )?;
            transaction.flush_mem_odb()?;
            println!("Initialized metarepo");
        }
        Commands::Serve(args) => run_serve(args).await?,
        Commands::Action(action) => {
            let (_repo_path, _cache, _transaction) = open_repo(cli.data_dir.as_deref())?;

            match action {
                ActionCommands::Fetch => {
                    todo!()
                }
                ActionCommands::Step => {
                    todo!()
                }
                ActionCommands::Push => {
                    todo!()
                }
            }
        }
    }

    Ok(())
}
