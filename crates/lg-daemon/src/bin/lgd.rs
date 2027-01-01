//! The daemon binary.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use lg_core::durability::{probe_filesystem, PlatformDurability};
use lg_core::engine::{init_with_options, Engine, EngineConfig, InitOptions};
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
        eprintln!("  lgd init  <data-dir> [--allow-unsafe-filesystem]");
        eprintln!("  lgd serve <data-dir> [bind-addr] [--allow-insecure-cookies]");
        eprintln!("  lgd token <data-dir> <label>");
        return Err("a data directory is required".into());
    }

    match command.as_str() {
        "init" => {
            let allow_unsafe_filesystem = match args.next().as_deref() {
                None => false,
                Some("--allow-unsafe-filesystem") => true,
                Some(other) => return Err(format!("unknown init option: {other}").into()),
            };
            let node_id = init_with_options(
                &root,
                &PlatformDurability,
                InitOptions {
                    allow_unsafe_filesystem,
                },
            )?;
            for warning in probe_filesystem(&root).warnings() {
                eprintln!("warning: {warning}");
            }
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
            let mut bind = None::<SocketAddr>;
            let mut allow_insecure_cookies = false;
            for arg in args {
                match arg.as_str() {
                    "--allow-insecure-cookies" => allow_insecure_cookies = true,
                    addr if bind.is_none() => bind = Some(addr.parse()?),
                    other => return Err(format!("unknown serve option: {other}").into()),
                }
            }

            let (mut engine, recovery) =
                Engine::open(&root, PlatformDurability, EngineConfig::default())?;
            // This binary takes no key, so it must not serve an encrypted
            // vault: it would store new files in the clear.
            engine.unlock(None)?;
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
            let set_aside = engine.journal_set_aside()?;
            if !set_aside.is_empty() {
                tracing::warn!(
                    files = ?set_aside,
                    "journal history was set aside and may hold acknowledged writes; garbage collection is off until these files are moved out of the data directory"
                );
            }
            // An existing data directory keeps working wherever it is, but
            // its limitations are said on every start.
            for warning in probe_filesystem(&root).warnings() {
                tracing::warn!("{warning}");
            }

            let tokens = TokenStore::load(&engine)?;
            if tokens.is_empty() {
                return Err(
                    "no tokens configured; run `lgd token <data-dir> <label>` first".into(),
                );
            }
            tracing::info!(tokens = tokens.len(), "authentication enabled");

            let config = DaemonConfig {
                bind: bind.unwrap_or_else(|| ([127, 0, 0, 1], 7700).into()),
                allow_insecure_cookies,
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
