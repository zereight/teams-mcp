//! teams-mcp: a local MCP server for Microsoft Teams, without a window.
//!
//! It signs in through a browser it starts with its own profile, keeps a local cache in step with
//! Teams, and serves that cache to agents over MCP on 127.0.0.1. Writing is off unless asked for,
//! and then each message is confirmed in a dialog (see `writer`).

mod extras;
mod host;
mod image_scale;
mod source;
mod sync;
mod writer;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use graph::Graph;
use mcp::{Access, AgentHub, AgentPolicy};
use session::{Session, SessionConfig};
use store::Store;
use teams_core::SyncEngine;

use crate::source::HeadlessSource;

type BoxedResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const DATA_DIR_NAME: &str = "teams-mcp";
const DATABASE_FILE: &str = "cache.sqlite3";
const DEFAULT_PORT: u16 = 40616;
const DEFAULT_BROWSER_PORT: u16 = 9344;
const SESSION_RETRY: Duration = Duration::from_secs(5);

#[derive(Parser)]
#[command(
    name = "teams-mcp",
    version,
    about = "Local MCP server for Microsoft Teams, without a window"
)]
struct Arguments {
    /// Where the cache and the access token live. Default: the user's data folder, `teams-mcp`.
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in if needed, sync, and serve MCP until stopped (the default).
    Serve(ServeArguments),
    /// List the installed browsers `--browser` can name.
    Browsers,
    /// Print the bearer token an MCP client sends.
    Token {
        /// Replace the token with a new one first.
        #[arg(long)]
        regenerate: bool,
    },
}

#[derive(clap::Args, Clone)]
struct ServeArguments {
    /// The loopback port MCP is served on.
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
    /// Chats agents may read: `all`, `none`, or conversation ids separated by commas.
    #[arg(long, default_value = "none")]
    chats: String,
    /// Channels agents may read: `all`, `none`, or conversation ids separated by commas.
    #[arg(long, default_value = "none")]
    channels: String,
    /// Let agents read the calendar and people's availability.
    #[arg(long)]
    calendar: bool,
    /// Let agents read meeting transcripts.
    #[arg(long)]
    transcripts: bool,
    /// Let agents write messages and reactions. Each one is shown in a dialog first, with Send
    /// and Discard (macOS).
    #[arg(long)]
    write: bool,
    /// Conversations where agents write without the dialog: ids separated by commas. Needs
    /// --write.
    #[arg(long, value_delimiter = ',', requires = "write")]
    write_direct: Vec<String>,
    /// The browser to sign in with: a name from `teams-mcp browsers` ("chrome", "zen") or a
    /// path. Default: an installed Chromium browser, else a Firefox-based one.
    #[arg(long)]
    browser: Option<String>,
    /// The loopback port a Firefox-based sign-in browser is driven over.
    #[arg(long, default_value_t = DEFAULT_BROWSER_PORT)]
    browser_port: u16,
}

impl Default for ServeArguments {
    fn default() -> Self {
        ServeArguments {
            port: DEFAULT_PORT,
            chats: "none".to_owned(),
            channels: "none".to_owned(),
            calendar: false,
            transcripts: false,
            write: false,
            write_direct: Vec::new(),
            browser: None,
            browser_port: DEFAULT_BROWSER_PORT,
        }
    }
}

fn access(value: &str) -> Access {
    match value.trim() {
        "all" => Access::All,
        "" | "none" => Access::None,
        list => Access::Selected(
            list.split(',')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect::<BTreeSet<_>>(),
        ),
    }
}

/// What agents may do. Review stays on: a draft is sent by the dialog's Send, or without it only
/// in a conversation named with --write-direct. Creating meetings stays off.
fn policy(arguments: &ServeArguments) -> AgentPolicy {
    AgentPolicy {
        enabled: true,
        port: arguments.port,
        chats: access(&arguments.chats),
        channels: access(&arguments.channels),
        write: arguments.write,
        review: true,
        calendar: arguments.calendar,
        transcripts: arguments.transcripts,
        meetings: false,
        ..AgentPolicy::default()
    }
}

fn open_store(data_dir: Option<PathBuf>) -> BoxedResult<Arc<Store>> {
    let folder = match data_dir {
        Some(folder) => folder,
        None => directories::BaseDirs::new()
            .ok_or("no data folder on this system")?
            .data_dir()
            .join(DATA_DIR_NAME),
    };
    std::fs::create_dir_all(&folder)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(Arc::new(Store::open(&folder.join(DATABASE_FILE))?))
}

async fn connect(transport: Arc<dyn session::Transport>) -> Session {
    let mut told = false;
    loop {
        match Session::with_transport(transport.clone(), SessionConfig::for_app()).await {
            Ok(session) => return session,
            Err(error) => {
                if !told {
                    eprintln!("teams-mcp: waiting for the Teams session ({error})");
                    told = true;
                }
                tokio::time::sleep(SESSION_RETRY).await;
            }
        }
    }
}

async fn serve(store: Arc<Store>, arguments: ServeArguments) -> BoxedResult<()> {
    session::ensure_crypto_provider();
    let policy = policy(&arguments);
    if policy.chats == Access::None && policy.channels == Access::None {
        eprintln!(
            "teams-mcp: no conversation is allowed yet; pass --chats and --channels (all, or ids)"
        );
    }
    // Drafts wait here until Teams is connected; then the writer shows or sends them.
    let (ui, mut ui_events) = tokio::sync::mpsc::unbounded_channel();
    let hub = AgentHub::new(store.clone(), policy, ui);
    let token = mcp::load_or_create_token(&store)?;
    let source = Arc::new(HeadlessSource::new(store.clone()));

    // MCP answers from the cache right away; the sign-in and the first sync follow.
    let server = mcp::start(hub.clone(), source.clone(), arguments.port, token).await?;
    eprintln!(
        "teams-mcp: serving http://{}/mcp (token: teams-mcp token)",
        server.addr
    );

    let config = host::config(&host::BrowserChoice {
        browser: arguments.browser.clone(),
        port: arguments.browser_port,
    })?;
    eprintln!("teams-mcp: sign-in browser profile {}", config.profile);
    let transport = host::start(config).await?;
    let session = connect(transport).await;
    let engine = Arc::new(SyncEngine::new(Graph::new(session), store.clone()));
    source.set_engine(engine.clone());
    eprintln!("teams-mcp: connected to Teams");

    if arguments.write {
        let direct: std::collections::BTreeSet<String> = arguments
            .write_direct
            .iter()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .collect();
        eprintln!(
            "teams-mcp: writing is on, {} conversation(s) without the dialog",
            direct.len()
        );
        tokio::spawn(writer::run(
            writer::Writer {
                hub: hub.clone(),
                engine: engine.clone(),
                store: store.clone(),
                direct: Arc::new(direct),
            },
            ui_events,
        ));
    } else {
        tokio::spawn(async move { while ui_events.recv().await.is_some() {} });
    }
    tokio::spawn(sync::announce_loop(
        engine.clone(),
        hub.clone(),
        store.clone(),
    ));
    tokio::spawn(sync::realtime_loop(engine.clone()));
    tokio::spawn(sync::sidebar_loop(engine));

    tokio::signal::ctrl_c().await?;
    eprintln!("teams-mcp: stopping");
    server.shutdown().await;
    Ok(())
}

#[tokio::main]
async fn main() {
    let arguments = Arguments::parse();
    let result = async {
        if matches!(arguments.command, Some(Command::Browsers)) {
            for (name, engine, path) in host::installed() {
                println!("{name}\t{engine}\t{}", path.display());
            }
            return Ok(());
        }
        let store = open_store(arguments.data_dir)?;
        match arguments.command {
            Some(Command::Token { regenerate }) => {
                let token = if regenerate {
                    mcp::regenerate_token(&store)?
                } else {
                    mcp::load_or_create_token(&store)?
                };
                println!("{token}");
                Ok(())
            }
            Some(Command::Browsers) => Ok(()),
            Some(Command::Serve(serve_arguments)) => serve(store, serve_arguments).await,
            None => serve(store, ServeArguments::default()).await,
        }
    }
    .await;
    if let Err(error) = result as BoxedResult<()> {
        eprintln!("teams-mcp: {error}");
        std::process::exit(1);
    }
}
