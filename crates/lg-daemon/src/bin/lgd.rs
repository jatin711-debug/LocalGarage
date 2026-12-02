//! The daemon binary.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{mint, mint_replication, TokenStore};
use lg_daemon::{serve, AppState, DaemonConfig};

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "lg_daemon=info,lg_core=info".into()),
        )
        .init();

    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("lgd: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    let root: PathBuf = args.next().unwrap_or_default().into();

    if root.as_os_str().is_empty() {
        eprintln!("usage:");
        eprintln!("  lgd init  <data-dir>");
        eprintln!("  lgd serve <data-dir> [bind-addr]");
        eprintln!("  lgd token <data-dir> <label>");
        return Err("a data directory is required".into());
    }

    match command.as_str() {
        "init" => {
            let node_id = init(&root)?;
            println!("initialized {} as node {node_id}", root.display());
            Ok(())
        }
        "token" => {
            let label = args.next().ok_or("a token label is required")?;
            let replication = args.next().as_deref() == Some("--replication");
            let (mut engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default())?;
            let minted = if replication {
                mint_replication(&mut engine, &label)?
            } else {
                mint(&mut engine, &label)?
            };
            println!("label:  {}", minted.label);
            println!("token:  {}", minted.secret);
            println!("\nThis is the only time the token is shown. Only its hash is stored.");
            Ok(())
        }
        "serve" => {
            let bind: SocketAddr = args
                .next()
                .unwrap_or_else(|| "127.0.0.1:7700".to_string())
                .parse()?;

            let (engine, recovery) =
                Engine::open(&root, PlatformDurability, EngineConfig::default())?;
            if recovery.was_dirty() {
                tracing::warn!(
                    records_applied = recovery.records_applied,
                    sessions_swept = recovery.sessions_swept,
                    staging_swept = recovery.staging_swept,
                    truncated = recovery.journal.truncation.is_some(),
                    index_rebuilt = recovery.index_rebuilt,
                    "recovered from an unclean shutdown"
                );
            }

            let tokens = TokenStore::load(&engine)?;
            if tokens.is_empty() {
                return Err(
                    "no tokens configured; run `lgd token <data-dir> <label>` first".into(),
                );
            }
            tracing::info!(tokens = tokens.len(), "authentication enabled");

            let config = DaemonConfig {
                bind,
                backup_root: root.join("backups"),
                ..DaemonConfig::default()
            };
            let state = AppState::new(engine, tokens, config);
            state.set_recovery(&recovery);

            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(serve(state))?;
            Ok(())
        }
        other => Err(format!("unknown command {other:?}").into()),
    }
}
