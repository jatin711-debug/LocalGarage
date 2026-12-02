//! LocalGarage command-line interface.

use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand};
use lg_core::durability::PlatformDurability;
use lg_core::engine::{Engine, EngineConfig};
use lg_daemon::auth::{mint, mint_replication, TokenStore};
use lg_daemon::tls::{ensure_node_certificate, TlsConfig};
use lg_daemon::{serve, AppState, DaemonConfig};
use lg_sdk::Client;

#[derive(Parser)]
#[command(
    name = "lg",
    about = "LocalGarage: single-binary durable storage endpoint for the LAN",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize a new LocalGarage data directory.
    Init {
        /// Path to the data directory to create.
        path: PathBuf,
        /// Username for the initial administrator account.
        #[arg(long)]
        admin_username: Option<String>,
        /// Read the initial administrator password from stdin.
        #[arg(long)]
        admin_password_stdin: bool,
    },
    /// Start the LocalGarage storage daemon.
    Serve {
        /// Path to the data directory.
        path: PathBuf,
        /// Address to bind HTTP server to.
        #[arg(long, default_value = "127.0.0.1:7700")]
        bind: SocketAddr,
        /// Allow anonymous requests without bearer tokens (tests / initial setup).
        #[arg(long)]
        allow_anonymous: bool,
        /// Enable TLS / HTTPS serving with local self-signed certificate.
        #[arg(long)]
        tls: bool,
        /// Inspect UPnP/STUN connectivity and print a safe LAN connection URI.
        #[arg(long)]
        auto_remote: bool,
        /// Primary endpoint URL to replicate from (Follower mode).
        #[arg(long)]
        follow: Option<String>,
        /// Bearer authentication token for replication from primary.
        #[arg(long)]
        follow_token: Option<String>,
        /// Trust primary TLS certificate without CA validation.
        #[arg(long)]
        follow_insecure: bool,
        /// Path to primary CA certificate PEM.
        #[arg(long)]
        follow_ca_cert: Option<PathBuf>,
        /// Follower endpoint URL for zero-RPO synchronous 2-node replication.
        #[arg(long)]
        sync_replication_to: Option<String>,
        /// Bearer authentication token for synchronous follower.
        #[arg(long)]
        sync_token: Option<String>,
        /// Trust synchronous follower TLS certificate without CA validation.
        #[arg(long)]
        sync_insecure: bool,
        /// Path to synchronous follower CA certificate PEM.
        #[arg(long)]
        sync_ca_cert: Option<PathBuf>,
        /// Passphrase for zero-knowledge at-rest ChaCha20-Poly1305 encryption.
        #[arg(long)]
        passphrase: Option<String>,
        /// Path to 32-byte binary or 64-char hex key file for at-rest encryption.
        #[arg(long)]
        key_file: Option<PathBuf>,
        /// Skip directory mutual exclusion locking (for exotic filesystems or sandbox debugging).
        #[arg(long)]
        skip_lock: bool,
        /// Root directory for verified backup bundles (default: <PATH>/backups).
        #[arg(long)]
        backup_root: Option<PathBuf>,
    },
    /// Discover LocalGarage storage nodes on the local area network.
    Discover {
        /// Timeout in seconds to listen for node discovery beacons (default: 2s).
        #[arg(long, default_value = "2")]
        timeout: u64,
    },
    /// Promote a follower node to an independent primary.
    Promote {
        /// Path to the data directory.
        path: PathBuf,
    },
    /// Generate OS background service configurations (systemd / launchd / Windows).
    Service {
        #[command(subcommand)]
        cmd: ServiceCommands,
    },
    /// Manage authentication bearer tokens.
    Token {
        #[command(subcommand)]
        cmd: TokenCommands,
    },
    /// Manage local user accounts.
    User {
        #[command(subcommand)]
        cmd: UserCommands,
    },
    /// Manage TLS certificates and fingerprints.
    Tls {
        #[command(subcommand)]
        cmd: TlsCommands,
    },
    /// Manage WAN Peer-to-Peer (P2P) replication tickets and sync sessions.
    P2p {
        #[command(subcommand)]
        cmd: P2pCommands,
    },
    /// Manage ephemeral "Magic Drop" links for mobile and web file uploads.
    Drop {
        #[command(subcommand)]
        cmd: DropCommands,
    },
    /// Create and inspect verified daemon-assisted backups.
    Backup {
        #[command(subcommand)]
        cmd: BackupCommands,
    },
    /// Verify a completed backup bundle without opening a vault.
    VerifyBackup { bundle: PathBuf },
    /// Restore a verified backup into a new or empty directory.
    Restore { bundle: PathBuf, target: PathBuf },
    /// Inspect local data directory status, LSN, and health.
    Status {
        /// Path to the data directory.
        path: PathBuf,
    },
    /// Run the sanitized local diagnostics snapshot.
    Doctor {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Rebuild the materialized index.db from scratch by replaying the journal from LSN 0.
    RebuildIndex {
        /// Path to the data directory.
        path: PathBuf,
        /// If an older, closed journal segment is damaged, keep only the
        /// history before the damage and set every later segment aside.
        /// This discards acknowledged writes; use it only when no backup or
        /// replica can restore the journal.
        #[arg(long)]
        salvage_journal: bool,
    },
    /// Copy live records forward and reclaim completed old journal segments.
    Compact {
        /// Path to the data directory.
        path: PathBuf,
        /// Compact segments older than this many seconds (default: 86400 = 24h).
        #[arg(long, default_value = "86400")]
        older_than_secs: u64,
    },
    /// Run an immediate background integrity scrub on local blobs.
    Scrub {
        /// Path to the data directory.
        path: PathBuf,
    },
    /// Run garbage collection to reclaim unreferenced tombstoned chunks.
    Gc {
        /// Path to the data directory.
        path: PathBuf,
    },
    /// Pack loose small blobs into append-only .pack files to reclaim filesystem inodes.
    Pack {
        /// Path to the data directory.
        path: PathBuf,
        /// Maximum individual blob size in bytes to include in packs (default: 262144 = 256 KiB).
        #[arg(long, default_value = "262144")]
        max_size: u64,
    },
    /// Mount a remote LocalGarage endpoint as a virtual filesystem.
    Mount {
        /// Endpoint URL (e.g. http://127.0.0.1:7700 or https://127.0.0.1:7700).
        endpoint: String,
        /// Local mount directory path or drive letter (e.g. ./mnt or Z:).
        mount_path: PathBuf,
        /// Bearer authentication token.
        #[arg(long)]
        token: Option<String>,
        /// Mount in read-only mode.
        #[arg(long)]
        read_only: bool,
        /// Trust self-signed TLS certificates without validation.
        #[arg(long)]
        insecure: bool,
        /// Path to custom CA certificate PEM file.
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
    /// Upload a file to a LocalGarage node.
    Put {
        /// Endpoint URL (e.g. http://127.0.0.1:7700 or https://127.0.0.1:7700).
        endpoint: String,
        /// Object name on the node (e.g. models/llama.bin).
        name: String,
        /// Local file to upload.
        file: PathBuf,
        /// Bearer authentication token.
        #[arg(long)]
        token: Option<String>,
        /// Trust self-signed TLS certificates without validation.
        #[arg(long)]
        insecure: bool,
        /// Path to custom CA certificate PEM file.
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
    /// Download an object from a LocalGarage node.
    Get {
        /// Endpoint URL (e.g. http://127.0.0.1:7700 or https://127.0.0.1:7700).
        endpoint: String,
        /// Object name on the node.
        name: String,
        /// Destination local file path.
        out: PathBuf,
        /// Bearer authentication token.
        #[arg(long)]
        token: Option<String>,
        /// Trust self-signed TLS certificates without validation.
        #[arg(long)]
        insecure: bool,
        /// Path to custom CA certificate PEM file.
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
    /// Delete an object from a LocalGarage node.
    Delete {
        /// Endpoint URL (e.g. http://127.0.0.1:7700 or https://127.0.0.1:7700).
        endpoint: String,
        /// Object name on the node.
        name: String,
        /// Bearer authentication token.
        #[arg(long)]
        token: Option<String>,
        /// Trust self-signed TLS certificates without validation.
        #[arg(long)]
        insecure: bool,
        /// Path to custom CA certificate PEM file.
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
    /// List objects stored on a LocalGarage node.
    #[command(alias = "ls")]
    List {
        /// Endpoint URL (e.g. http://127.0.0.1:7700 or https://127.0.0.1:7700).
        endpoint: String,
        /// Prefix filter.
        #[arg(long, default_value = "")]
        prefix: String,
        /// Bearer authentication token.
        #[arg(long)]
        token: Option<String>,
        /// Trust self-signed TLS certificates without validation.
        #[arg(long)]
        insecure: bool,
        /// Path to custom CA certificate PEM file.
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
    /// Query a user's media library with server-side filters.
    Library {
        endpoint: String,
        #[arg(long, default_value = "all")]
        kind: String,
        #[arg(long)]
        search: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        insecure: bool,
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
    /// Query node health.
    Health {
        /// Endpoint URL (e.g. http://127.0.0.1:7700 or https://127.0.0.1:7700).
        endpoint: String,
        /// Trust self-signed TLS certificates without validation.
        #[arg(long)]
        insecure: bool,
        /// Path to custom CA certificate PEM file.
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
    /// Query node metrics.
    Metrics {
        /// Endpoint URL (e.g. http://127.0.0.1:7700 or https://127.0.0.1:7700).
        endpoint: String,
        /// Trust self-signed TLS certificates without validation.
        #[arg(long)]
        insecure: bool,
        /// Path to custom CA certificate PEM file.
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
    /// Read the redacted administrator audit stream.
    Audit {
        endpoint: String,
        #[arg(long)]
        after: Option<u64>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        token: String,
        #[arg(long)]
        insecure: bool,
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ServiceCommands {
    /// Generate a service unit configuration.
    Generate {
        /// Path to the data directory.
        path: PathBuf,
        /// Address to bind HTTP server to.
        #[arg(long, default_value = "127.0.0.1:7700")]
        bind: SocketAddr,
        /// Enable TLS in the service definition.
        #[arg(long)]
        tls: bool,
        /// Target service manager: systemd, launchd, or windows.
        #[arg(long, default_value = "systemd")]
        target: String,
    },
}

#[derive(Subcommand)]
enum TokenCommands {
    /// Mint a new bearer token and persist its hash in the journal.
    Mint {
        /// Path to the data directory.
        path: PathBuf,
        /// Human-readable label for this token.
        label: String,
        /// Skip directory mutual exclusion locking.
        #[arg(long)]
        skip_lock: bool,
        /// Mint a credential accepted only by replication control-plane routes.
        #[arg(long)]
        replication: bool,
    },
    /// List active token labels.
    List {
        /// Path to the data directory.
        path: PathBuf,
        /// Skip directory mutual exclusion locking.
        #[arg(long)]
        skip_lock: bool,
    },
    /// Revoke a token by its operator-visible label.
    Revoke { path: PathBuf, label: String },
}

#[derive(Subcommand)]
enum BackupCommands {
    /// Start an administrator-authorized online backup job.
    Start {
        endpoint: String,
        name: String,
        #[arg(long)]
        token: String,
        #[arg(long)]
        insecure: bool,
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
    /// Read the status of a backup job.
    Status {
        endpoint: String,
        job_id: String,
        #[arg(long)]
        token: String,
        #[arg(long)]
        insecure: bool,
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum UserCommands {
    /// Create an enabled local account.
    Create {
        path: PathBuf,
        username: String,
        #[arg(long)]
        password_stdin: bool,
        #[arg(long, default_value = "member")]
        role: String,
        #[arg(long)]
        quota: Option<u64>,
    },
    /// List local accounts.
    List { path: PathBuf },
    /// Disable an account without deleting its journal history.
    Disable { path: PathBuf, username: String },
    /// Re-enable a disabled account.
    Enable { path: PathBuf, username: String },
    /// Tombstone an account while preserving its journal ownership history.
    Delete { path: PathBuf, username: String },
    /// Replace an account password, reading the new value from stdin.
    ResetPassword {
        path: PathBuf,
        username: String,
        #[arg(long)]
        password_stdin: bool,
    },
    /// Mint an API token scoped to one account.
    Token {
        path: PathBuf,
        username: String,
        label: String,
    },
}

#[derive(Subcommand)]
enum TlsCommands {
    /// Display or generate the SHA-256 certificate fingerprint of the node.
    Fingerprint {
        /// Path to the data directory.
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum P2pCommands {
    /// Generate a portable WAN P2P ticket for this node.
    Ticket {
        /// Path to the data directory.
        path: PathBuf,
        /// Public endpoint URL or IP:port (defaults to auto-discovering STUN public IP).
        #[arg(long)]
        endpoint: Option<String>,
        /// Optional authentication token.
        #[arg(long)]
        token: Option<String>,
    },
    /// Replicate and synchronize directly from a peer using an lg-ticket:// string.
    Sync {
        /// Path to the data directory.
        path: PathBuf,
        /// Peer connection ticket (lg-ticket://...).
        ticket: String,
    },
}

#[derive(Subcommand)]
enum DropCommands {
    /// Create an expiring "Magic Drop" upload link to share with mobile & web users.
    Create {
        /// Remote node endpoint URL (e.g. http://127.0.0.1:7700).
        #[arg(default_value = "http://127.0.0.1:7700")]
        endpoint: String,
        /// Human-readable album/drop title (e.g. "Vacation Photos").
        #[arg(long, default_value = "Magic Drop")]
        label: String,
        /// Target folder prefix inside the vault (e.g. "drops/vacation/").
        #[arg(long, default_value = "drops/")]
        prefix: String,
        /// Expiration time in hours (default: 24h).
        #[arg(long, default_value = "24")]
        expires_hours: u64,
        /// Optional maximum upload quota in gigabytes (e.g. 5.0).
        #[arg(long)]
        max_gb: Option<f64>,
        /// Bearer authentication token for the node.
        #[arg(long)]
        token: Option<String>,
        /// Trust self-signed TLS certificates without validation.
        #[arg(long)]
        insecure: bool,
        /// Path to custom CA certificate PEM file.
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
    /// List active Magic Drop upload links.
    List {
        /// Remote node endpoint URL.
        #[arg(default_value = "http://127.0.0.1:7700")]
        endpoint: String,
        /// Bearer authentication token for the node.
        #[arg(long)]
        token: Option<String>,
        /// Trust self-signed TLS certificates without validation.
        #[arg(long)]
        insecure: bool,
        /// Path to custom CA certificate PEM file.
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "lg=info,lg_daemon=info,lg_core=info".into()),
        )
        .init();

    let cli = Cli::parse();
    if let Err(e) = run(cli).await {
        eprintln!("error: {e}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn create_client(
    endpoint: &str,
    token: Option<String>,
    insecure: bool,
    ca_cert: Option<&PathBuf>,
) -> Result<Client, Box<dyn std::error::Error>> {
    let token = token.or_else(|| std::env::var("LG_TOKEN").ok());
    if let Some(ca) = ca_cert {
        let pem = std::fs::read(ca)?;
        let parsed = lg_sdk::parse_connection_uri(endpoint)?;
        if parsed.fingerprint.is_some() {
            return Err(
                "--ca-cert cannot be combined with an lg:// certificate fingerprint; use the pinned URI alone or a plain HTTPS URL with --ca-cert"
                    .into(),
            );
        }
        let final_token = token.or(parsed.token);
        Ok(Client::with_root_certificate(
            parsed.endpoint,
            final_token,
            &pem,
        )?)
    } else {
        Ok(Client::from_uri(endpoint, token, insecure)?)
    }
}

async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Commands::Init {
            path,
            admin_username,
            admin_password_stdin,
        } => {
            let username =
                admin_username.ok_or("--admin-username is required for a fresh v0.7 vault")?;
            if !admin_password_stdin {
                return Err(
                    "--admin-password-stdin is required for the initial administrator".into(),
                );
            }
            let password = read_stdin_password()?;
            let node_id = init(&path)?;
            let (mut engine, _) = Engine::open(&path, PlatformDurability, EngineConfig::default())?;
            let account =
                lg_daemon::auth::create_account(&mut engine, &username, &password, "admin", None)?;
            println!("Administrator account created: {}", account.username);
            println!("Initialized data directory at: {}", path.display());
            println!("Node Identity: {node_id}");
            Ok(())
        }
        Commands::Serve {
            path,
            bind,
            allow_anonymous,
            tls,
            auto_remote,
            follow,
            follow_token,
            follow_insecure,
            follow_ca_cert,
            sync_replication_to,
            sync_token,
            sync_insecure,
            sync_ca_cert,
            passphrase,
            key_file,
            skip_lock,
            backup_root,
        } => {
            if skip_lock {
                std::env::set_var("LG_SKIP_LOCK", "1");
            }
            let salt = lg_core::engine::Layout::new(&path)
                .load_salt()
                .ok()
                .flatten();
            if salt.is_none()
                && (passphrase.is_some()
                    || key_file.is_some()
                    || std::env::var("LG_PASSPHRASE").is_ok()
                    || std::env::var("LG_ENCRYPTION_KEY").is_ok())
            {
                tracing::warn!(
                    "Vault has no unique SALT file (legacy format); falling back to default global salt"
                );
            }

            let master_key =
                if let Some(p) = passphrase.or_else(|| std::env::var("LG_PASSPHRASE").ok()) {
                    Some(lg_core::crypto::MasterKey::from_passphrase(
                        &p,
                        salt.as_deref(),
                    )?)
                } else if let Some(kf) =
                    key_file.or_else(|| std::env::var("LG_KEY_FILE").ok().map(PathBuf::from))
                {
                    let content = std::fs::read_to_string(&kf)
                        .map_err(|e| format!("Failed to read key file {}: {e}", kf.display()))?;
                    let trimmed = content.trim();
                    if trimmed.len() == 64 {
                        Some(lg_core::crypto::MasterKey::from_hex(trimmed)?)
                    } else {
                        Some(lg_core::crypto::MasterKey::from_passphrase(
                            trimmed,
                            salt.as_deref(),
                        )?)
                    }
                } else if let Ok(env_key) = std::env::var("LG_ENCRYPTION_KEY") {
                    let trimmed = env_key.trim();
                    if trimmed.len() == 64 {
                        Some(lg_core::crypto::MasterKey::from_hex(trimmed)?)
                    } else {
                        Some(lg_core::crypto::MasterKey::from_passphrase(
                            trimmed,
                            salt.as_deref(),
                        )?)
                    }
                } else {
                    None
                };

            let (engine, recovery) =
                Engine::open(&path, PlatformDurability, EngineConfig::default())?;
            if recovery.was_dirty() {
                tracing::warn!(
                    records_applied = recovery.records_applied,
                    sessions_swept = recovery.sessions_swept,
                    staging_swept = recovery.staging_swept,
                    truncated = recovery.journal.truncation.is_some(),
                    "recovered from an unclean shutdown"
                );
            }

            let tokens = TokenStore::load(&engine)?;
            if tokens.is_empty() && !allow_anonymous {
                return Err(
                    "no tokens configured; run `lg token mint <PATH> <LABEL>` or use `--allow-anonymous`"
                        .into(),
                );
            }

            let mut tls_fp = None;
            let tls_config = if tls {
                let cert_path = path.join("tls").join("cert.pem");
                let key_path = path.join("tls").join("key.pem");
                let fp = lg_daemon::tls::ensure_node_certificate(
                    &engine.node_id().to_string(),
                    &cert_path,
                    &key_path,
                )?;
                println!("TLS Enabled (HTTPS)");
                println!("Certificate:  {}", cert_path.display());
                println!("Fingerprint:  SHA256:{fp}");
                tls_fp = Some(format!("SHA256:{fp}"));
                Some(TlsConfig::new(cert_path, key_path))
            } else {
                None
            };

            if auto_remote {
                println!("Inspecting remote connectivity (UPnP / STUN)...");
                let remote_info = lg_daemon::nat::setup_auto_remote(
                    bind.port(),
                    &engine.node_id().to_string(),
                    tls_fp.clone(),
                )
                .await;

                println!(
                    "\n========================================================================"
                );
                println!("🌐 REMOTE CONNECTIVITY DIAGNOSTICS");
                println!(
                    "------------------------------------------------------------------------"
                );
                if let Some(pub_ip) = remote_info.public_ip {
                    println!("Public WAN IP:     {pub_ip}");
                }
                println!(
                    "Router UPnP:       {}",
                    if remote_info.upnp_mapped {
                        "TCP port mapping verified"
                    } else {
                        "Not mapped; use a tunnel or configure forwarding explicitly"
                    }
                );
                if let Some(pub_url) = &remote_info.public_url {
                    println!("Direct Remote URL: {pub_url}");
                }
                println!("LAN Connection URI: {}", remote_info.magic_uri);
                println!(
                    "========================================================================\n"
                );
            }

            let follow_config = follow.map(|url| lg_daemon::replication::FollowConfig {
                primary_url: url,
                token: follow_token,
                insecure: follow_insecure,
                ca_cert: follow_ca_cert,
            });

            let sync_follower_config =
                sync_replication_to.map(|url| lg_daemon::replication::FollowConfig {
                    primary_url: url,
                    token: sync_token,
                    insecure: sync_insecure,
                    ca_cert: sync_ca_cert,
                });

            let role_str = if follow_config.is_some() {
                "Follower"
            } else if sync_follower_config.is_some() {
                "Primary (Sync Replication Active)"
            } else {
                "Primary"
            };

            let is_enc = master_key.is_some();
            let backup_root = backup_root.unwrap_or_else(|| path.join("backups"));
            let config = DaemonConfig {
                bind,
                allow_anonymous,
                tls: tls_config,
                follow: follow_config,
                sync_follower: sync_follower_config,
                encryption_key: master_key,
                backup_root,
                ..DaemonConfig::default()
            };
            let state = AppState::new(engine, tokens, config);
            state.set_recovery(&recovery);

            let proto = if tls { "https" } else { "http" };
            println!("LocalGarage [{role_str}] serving on {proto}://{bind}");
            println!("Data directory: {}", path.display());
            if is_enc {
                println!(
                    "🔐 Zero-Knowledge At-Rest Encryption: ACTIVE (ChaCha20-Poly1305 / Argon2id)"
                );
            }
            serve(state).await?;
            Ok(())
        }
        Commands::Discover { timeout } => {
            use std::time::Duration;
            println!("Scanning LAN for LocalGarage nodes (timeout: {timeout}s)...");
            let nodes =
                lg_daemon::discovery::discover_lan_nodes(Duration::from_secs(timeout)).await?;
            if nodes.is_empty() {
                println!("No LocalGarage nodes discovered on the local network.");
            } else {
                println!("\nFound {} LocalGarage node(s) on the LAN:\n", nodes.len());
                println!(
                    "{:<36}  {:<10}  {:<30}  {:<5}",
                    "NODE ID", "ROLE", "ENDPOINT", "TLS"
                );
                println!("{:-<36}  {:-<10}  {:-<30}  {:-<5}", "", "", "", "");
                for node in nodes {
                    println!(
                        "{:<36}  {:<10}  {:<30}  {:<5}",
                        node.node_id,
                        node.role,
                        node.endpoint,
                        if node.tls { "Yes" } else { "No" }
                    );
                }
                println!();
            }
            Ok(())
        }
        Commands::Promote { path } => {
            let (mut engine, _) = Engine::open(&path, PlatformDurability, EngineConfig::default())?;
            let node_id = engine.node_id();
            let next_lsn = engine.next_lsn();
            engine.set_config("replication.role", "primary")?;
            engine.set_config("replication.promoted_at_lsn", &next_lsn.to_string())?;
            engine.set_config("replication.follow_url", "")?;
            println!(
                "Node {node_id} at {} successfully verified and promoted to Primary.",
                path.display()
            );
            println!("Recorded durable promotion in journal at LSN {next_lsn}.");
            println!(
                "Start as primary with: lg serve {} --bind <ADDR>",
                path.display()
            );
            Ok(())
        }
        Commands::Service { cmd } => match cmd {
            ServiceCommands::Generate {
                path,
                bind,
                tls,
                target,
            } => {
                let abs_path = std::fs::canonicalize(&path).unwrap_or(path);
                let tls_flag = if tls { " --tls" } else { "" };

                match target.to_lowercase().as_str() {
                    "systemd" | "linux" => {
                        println!(
                            r#"# /etc/systemd/system/localgarage.service
[Unit]
Description=LocalGarage Storage Daemon
After=network.target

[Service]
Type=simple
ExecStart=/usr/local/bin/lg serve {} --bind {}{}
Restart=always
RestartSec=5s
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target"#,
                            abs_path.display(),
                            bind,
                            tls_flag
                        );
                    }
                    "launchd" | "macos" => {
                        let tls_xml = if tls {
                            "        <string>--tls</string>\n"
                        } else {
                            ""
                        };
                        println!(
                            r#"<!-- ~/Library/LaunchAgents/com.localgarage.daemon.plist -->
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.localgarage.daemon</string>
    <key>ProgramArguments</key>
    <array>
        <string>/usr/local/bin/lg</string>
        <string>serve</string>
        <string>{}</string>
        <string>--bind</string>
        <string>{}</string>
{}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
</dict>
</plist>"#,
                            abs_path.display(),
                            bind,
                            tls_xml
                        );
                    }
                    "windows" | "win" => {
                        println!(
                            r#"# Run in PowerShell as Administrator to install LocalGarage Service:
New-Service -Name "LocalGarage" `
            -BinaryPathName "C:\Program Files\LocalGarage\lg.exe serve {} --bind {}{}" `
            -DisplayName "LocalGarage Storage Service" `
            -StartupType Automatic

# Start service:
Start-Service -Name "LocalGarage""#,
                            abs_path.display(),
                            bind,
                            tls_flag
                        );
                    }
                    other => {
                        return Err(format!(
                            "unsupported service target '{other}'; must be 'systemd', 'launchd', or 'windows'"
                        )
                        .into());
                    }
                }
                Ok(())
            }
        },
        Commands::Token { cmd } => match cmd {
            TokenCommands::Mint {
                path,
                label,
                skip_lock,
                replication,
            } => {
                if skip_lock {
                    std::env::set_var("LG_SKIP_LOCK", "1");
                }
                let (mut engine, _) =
                    Engine::open(&path, PlatformDurability, EngineConfig::default())?;
                let minted = if replication {
                    mint_replication(&mut engine, &label)?
                } else {
                    mint(&mut engine, &label)?
                };
                println!("Token minted successfully!");
                println!("Label:  {}", minted.label);
                println!("Token:  {}", minted.secret);
                println!(
                    "\nStore this token securely; only its cryptographic hash is saved in the journal."
                );
                Ok(())
            }
            TokenCommands::List { path, skip_lock } => {
                if skip_lock {
                    std::env::set_var("LG_SKIP_LOCK", "1");
                }
                let (engine, _) = Engine::open(&path, PlatformDurability, EngineConfig::default())?;
                let tokens = TokenStore::load(&engine)?;
                println!("Active tokens ({}):", tokens.len());
                for label in tokens.labels() {
                    println!("  - {label}");
                }
                Ok(())
            }
            TokenCommands::Revoke { path, label } => {
                let (mut engine, _) =
                    Engine::open(&path, PlatformDurability, EngineConfig::default())?;
                lg_daemon::auth::revoke_token_by_label(&mut engine, &label, None)?;
                println!("Token revoked: {label}");
                Ok(())
            }
        },
        Commands::User { cmd } => match cmd {
            UserCommands::Create {
                path,
                username,
                password_stdin,
                role,
                quota,
            } => {
                if !password_stdin {
                    return Err("--password-stdin is required so passwords do not appear in process arguments".into());
                }
                let password = read_stdin_password()?;
                let (mut engine, _) =
                    Engine::open(&path, PlatformDurability, EngineConfig::default())?;
                let tokens = TokenStore::load(&engine)?;
                if tokens.account_by_username(&username).is_some() {
                    return Err(format!("account already exists: {username}").into());
                }
                let account = lg_daemon::auth::create_account(
                    &mut engine,
                    &username,
                    &password,
                    &role,
                    quota,
                )?;
                println!("Account created: {} ({})", account.username, account.role);
                Ok(())
            }
            UserCommands::List { path } => {
                let (engine, _) = Engine::open(&path, PlatformDurability, EngineConfig::default())?;
                let tokens = TokenStore::load(&engine)?;
                for account in tokens.accounts() {
                    let quota = account
                        .quota_bytes
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "unlimited".to_string());
                    println!(
                        "{}\t{}\t{}\tquota={}",
                        account.username,
                        account.id,
                        if account.enabled {
                            "enabled"
                        } else {
                            "disabled"
                        },
                        quota
                    );
                }
                Ok(())
            }
            UserCommands::Disable { path, username } => {
                set_account_enabled(&path, &username, false)?;
                println!("Disabled account: {username}");
                Ok(())
            }
            UserCommands::Enable { path, username } => {
                set_account_enabled(&path, &username, true)?;
                println!("Enabled account: {username}");
                Ok(())
            }
            UserCommands::Delete { path, username } => {
                delete_account(&path, &username)?;
                println!("Deleted account (journal tombstone): {username}");
                Ok(())
            }
            UserCommands::ResetPassword {
                path,
                username,
                password_stdin,
            } => {
                if !password_stdin {
                    return Err("--password-stdin is required so passwords do not appear in process arguments".into());
                }
                let password = read_stdin_password()?;
                let (mut engine, _) =
                    Engine::open(&path, PlatformDurability, EngineConfig::default())?;
                lg_daemon::auth::reset_account_password(&mut engine, &username, &password)?;
                println!("Reset password for account: {username}");
                Ok(())
            }
            UserCommands::Token {
                path,
                username,
                label,
            } => {
                let (mut engine, _) =
                    Engine::open(&path, PlatformDurability, EngineConfig::default())?;
                let tokens = TokenStore::load(&engine)?;
                let account = tokens
                    .account_by_username(&username)
                    .cloned()
                    .ok_or_else(|| format!("account not found: {username}"))?;
                let minted = lg_daemon::auth::mint_user_token(
                    &mut engine,
                    &account,
                    &label,
                    vec!["objects:read".to_string(), "objects:write".to_string()],
                )?;
                println!("Token: {}", minted.secret);
                Ok(())
            }
        },
        Commands::Tls { cmd } => match cmd {
            TlsCommands::Fingerprint { path } => {
                let cert_path = path.join("tls").join("cert.pem");
                let key_path = path.join("tls").join("key.pem");
                let (engine, _) = Engine::open(&path, PlatformDurability, EngineConfig::default())?;
                let fp =
                    ensure_node_certificate(&engine.node_id().to_string(), &cert_path, &key_path)?;
                println!("TLS Certificate Fingerprint: SHA256:{fp}");
                println!("Certificate Path:            {}", cert_path.display());
                Ok(())
            }
        },
        Commands::P2p { cmd } => match cmd {
            P2pCommands::Ticket {
                path,
                endpoint,
                token,
            } => {
                let (engine, _) = Engine::open(&path, PlatformDurability, EngineConfig::default())?;
                let node_id = engine.node_id().to_string();
                let mut endpoints = Vec::new();
                if let Some(ep) = endpoint {
                    endpoints.push(ep);
                } else if let Some((pub_ip, _)) =
                    lg_daemon::nat::resolve_public_ip(lg_daemon::nat::DEFAULT_STUN_SERVERS).await
                {
                    endpoints.push(format!("https://{pub_ip}:7700"));
                } else {
                    endpoints.push("https://127.0.0.1:7700".to_string());
                }

                if endpoints
                    .iter()
                    .any(|endpoint| !endpoint.starts_with("https://"))
                {
                    return Err("P2P tickets require HTTPS endpoints".into());
                }

                let cert_path = path.join("tls").join("cert.pem");
                let key_path = path.join("tls").join("key.pem");
                let tls_fp = ensure_node_certificate(&node_id, &cert_path, &key_path)
                    .map(|fp| format!("SHA256:{fp}"))?;
                let ticket =
                    lg_daemon::p2p::P2pTicket::new(node_id, endpoints, token, Some(tls_fp));
                let encoded = ticket.encode()?;
                println!("LocalGarage P2P Replication Ticket:");
                println!("{encoded}");
                Ok(())
            }
            P2pCommands::Sync {
                path,
                ticket: ticket_str,
            } => {
                let ticket = lg_daemon::p2p::P2pTicket::decode(&ticket_str)
                    .map_err(|e| format!("invalid ticket: {e}"))?;
                let (mut engine, _) =
                    Engine::open(&path, PlatformDurability, EngineConfig::default())?;
                println!(
                    "Starting P2P replication sync with peer {}...",
                    ticket.node_id
                );
                let stats = lg_daemon::p2p::run_p2p_sync(&mut engine, &ticket)
                    .await
                    .map_err(|e| format!("p2p sync failed: {e}"))?;
                println!("P2P Sync Completed!");
                println!("Records applied:   {}", stats.records_applied);
                println!("Blobs repaired:    {}", stats.blobs_repaired);
                println!("Bytes replicated:  {}", stats.bytes_replicated);
                Ok(())
            }
        },
        Commands::Drop { cmd } => {
            match cmd {
                DropCommands::Create {
                    endpoint,
                    label,
                    prefix,
                    expires_hours,
                    max_gb,
                    token,
                    insecure,
                    ca_cert,
                } => {
                    let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
                    let max_bytes = max_gb.map(|gb| (gb * 1_000_000_000.0) as u64);
                    let drop_token = client
                        .create_drop_token(&label, &prefix, expires_hours * 3600, max_bytes)
                        .await?;

                    let drop_url =
                        format!("{}/drop/{}", endpoint.trim_end_matches('/'), drop_token.id);

                    println!("\n========================================================================");
                    println!("✨ MAGIC DROP LINK CREATED");
                    println!(
                        "------------------------------------------------------------------------"
                    );
                    println!("Drop Token ID:     {}", drop_token.id);
                    println!("Label / Title:     {}", drop_token.label);
                    println!(
                        "Target Prefix:     {}",
                        if drop_token.prefix.is_empty() {
                            "Root"
                        } else {
                            &drop_token.prefix
                        }
                    );
                    println!("Expires In:        {} hour(s)", expires_hours);
                    if let Some(gb) = max_gb {
                        println!("Storage Quota:     {gb:.1} GB");
                    } else {
                        println!("Storage Quota:     Unlimited");
                    }
                    println!("\n🔗 Shareable Magic Link (Send to WhatsApp / SMS / Email):");
                    println!("   {drop_url}");
                    println!("\n📱 Recipients can open this link in any browser (iOS Safari / Android Chrome)");
                    println!("   and select photos/videos straight from their gallery!");
                    println!("========================================================================\n");
                    Ok(())
                }
                DropCommands::List {
                    endpoint,
                    token,
                    insecure,
                    ca_cert,
                } => {
                    let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
                    let drops = client.list_drop_tokens().await?;
                    if drops.is_empty() {
                        println!("No active Magic Drop links found on {endpoint}.");
                    } else {
                        println!("\nActive Magic Drop Links ({}):\n", drops.len());
                        println!(
                            "{:<20}  {:<20}  {:<20}  {:<12}  {:<15}",
                            "TOKEN ID", "LABEL", "PREFIX", "UPLOADED", "EXPIRES IN"
                        );
                        println!(
                            "{:-<20}  {:-<20}  {:-<20}  {:-<12}  {:-<15}",
                            "", "", "", "", ""
                        );
                        let now_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64;
                        for d in drops {
                            let expires_str = if d.expires_at_unix_ms <= now_ms {
                                "EXPIRED".to_string()
                            } else {
                                let left_secs = (d.expires_at_unix_ms - now_ms) / 1000;
                                let hrs = left_secs / 3600;
                                let mins = (left_secs % 3600) / 60;
                                format!("{hrs}h {mins}m")
                            };
                            let uploaded_mb = d.bytes_uploaded as f64 / 1_000_000.0;
                            println!(
                                "{:<20}  {:<20}  {:<20}  {:<12}  {:<15}",
                                d.id,
                                d.label,
                                if d.prefix.is_empty() {
                                    "Root"
                                } else {
                                    &d.prefix
                                },
                                format!("{uploaded_mb:.1} MB"),
                                expires_str
                            );
                        }
                        println!();
                    }
                    Ok(())
                }
            }
        }
        Commands::Backup { cmd } => match cmd {
            BackupCommands::Start {
                endpoint,
                name,
                token,
                insecure,
                ca_cert,
            } => {
                let client = create_client(&endpoint, Some(token), insecure, ca_cert.as_ref())?;
                let job = client.start_backup(&name).await?;
                println!(
                    "Backup job started: {}",
                    job["job_id"].as_str().unwrap_or("unknown")
                );
                Ok(())
            }
            BackupCommands::Status {
                endpoint,
                job_id,
                token,
                insecure,
                ca_cert,
            } => {
                let client = create_client(&endpoint, Some(token), insecure, ca_cert.as_ref())?;
                let job = client.backup_status(&job_id).await?;
                println!("{job}");
                Ok(())
            }
        },
        Commands::VerifyBackup { bundle } => {
            let manifest = lg_core::backup::verify_bundle(&bundle)?;
            println!("Backup verified");
            println!("Source node: {}", manifest.source_node_id);
            println!("Cutoff LSN: {}", manifest.cutoff_lsn);
            println!("Files:      {}", manifest.files.len());
            println!("Bytes:      {}", manifest.total_bytes);
            println!("Encrypted:  {}", manifest.encrypted);
            Ok(())
        }
        Commands::Restore { bundle, target } => {
            let manifest = lg_core::backup::restore(&bundle, &target, PlatformDurability)?;
            let (mut engine, _) =
                Engine::open(&target, PlatformDurability, EngineConfig::default())?;
            let scrub = engine.scrub()?;
            if !scrub.is_clean() {
                if let Ok(event) = lg_daemon::auth::security_event(
                    None,
                    None,
                    None,
                    "restore.failed",
                    "restored bundle failed verification scrub",
                ) {
                    let _ = engine.commit_security_event(event);
                }
                return Err("restore verification scrub reported corruption".into());
            }
            let event = lg_daemon::auth::security_event(
                None,
                None,
                None,
                "restore.completed",
                "verified restore completed",
            )?;
            engine.commit_security_event(event)?;
            println!("Restore verified into {}", target.display());
            println!("Source node: {}", manifest.source_node_id);
            println!("Cutoff LSN: {}", manifest.cutoff_lsn);
            Ok(())
        }
        Commands::Status { path } => {
            let (engine, recovery) =
                Engine::open(&path, PlatformDurability, EngineConfig::default())?;
            println!("LocalGarage Data Directory Status");
            println!("---------------------------------");
            println!("Node ID:             {}", engine.node_id());
            println!("Next LSN:            {}", engine.next_lsn());
            println!("Sessions in flight:  {}", engine.sessions()?.len());
            println!("DB Integrity:        {}", recovery.index_check);
            if recovery.was_dirty() {
                println!(
                    "Previous shutdown:   Unclean (replayed {} records)",
                    recovery.records_applied
                );
            } else {
                println!("Previous shutdown:   Clean");
            }
            Ok(())
        }
        Commands::Doctor { path, json } => {
            let (engine, _) = Engine::open(&path, PlatformDurability, EngineConfig::default())?;
            let tokens = TokenStore::load(&engine)?;
            let config = DaemonConfig {
                backup_root: path.join("backups"),
                ..DaemonConfig::default()
            };
            let state = AppState::new(engine, tokens, config);
            let snapshot = lg_daemon::diagnostics::collect(&state)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&snapshot)?);
            } else {
                println!("LocalGarage diagnostics: {}", snapshot.status);
                println!("Node:                 {}", snapshot.node_id);
                println!(
                    "Journal LSN:          {}..{} (next {})",
                    snapshot.journal_first_lsn,
                    snapshot.journal_last_lsn.unwrap_or(0),
                    snapshot.next_lsn
                );
                println!("SQLite cursor:        {:?}", snapshot.sqlite_cursor);
                println!("Index integrity:      {}", snapshot.index_integrity);
                println!(
                    "Objects / logical:    {} / {} bytes",
                    snapshot.live_objects, snapshot.logical_bytes
                );
                println!(
                    "Physical used/free:   {} / {} bytes",
                    snapshot.physical_used_bytes, snapshot.physical_available_bytes
                );
                println!("Payload corruption:   {}", snapshot.corrupt_payloads);
                println!("Durability:           {}", snapshot.durability);
            }
            Ok(())
        }
        Commands::RebuildIndex {
            path,
            salvage_journal,
        } => {
            println!(
                "Rebuilding index for {} from journal history...",
                path.display()
            );
            let mut config = EngineConfig::default();
            if salvage_journal {
                println!(
                    "WARNING: salvaging the journal. History after any damaged segment is set aside \
                     (renamed *.orphan) and acknowledged writes in it will be lost."
                );
                config.journal.replay_policy = lg_core::journal::ReplayPolicy::SalvagePrefix;
            }
            let (engine, recovery) = Engine::rebuild_index(&path, PlatformDurability, config)?;
            if let Some(truncation) = &recovery.journal.truncation {
                println!(
                    "Journal truncated:   {} at byte {} ({})",
                    truncation.path.display(),
                    truncation.offset,
                    truncation.reason
                );
                for path in &recovery.journal.superseded {
                    println!("Set aside:           {}", path.display());
                }
            }
            println!("Index rebuild complete!");
            println!("Replayed records:    {}", recovery.records_applied);
            println!("Next LSN:            {}", engine.next_lsn());
            println!("DB Integrity:        {}", recovery.index_check);
            Ok(())
        }
        Commands::Compact {
            path,
            older_than_secs,
        } => {
            let (mut engine, _) = Engine::open(&path, PlatformDurability, EngineConfig::default())?;
            println!("Running copy-forward compaction on {}...", path.display());
            let stats = engine.compact(older_than_secs * 1000)?;
            let packs_compacted = engine.compact_packs().unwrap_or(0);
            println!("Compaction completed!");
            println!("Segments examined:   {}", stats.segments_examined);
            println!("Segments compacted:  {}", stats.segments_compacted);
            println!("Records copied:      {}", stats.records_copied);
            println!("Bytes reclaimed:     {}", stats.bytes_reclaimed);
            if packs_compacted > 0 {
                println!("Packs compacted:     {}", packs_compacted);
            }
            Ok(())
        }
        Commands::Scrub { path } => {
            let (engine, _) = Engine::open(&path, PlatformDurability, EngineConfig::default())?;
            println!("Running integrity scrub on {}...", path.display());
            let report = engine.scrub()?;
            println!("Blobs checked: {}", report.blobs_checked);
            println!("Bytes checked: {}", report.bytes_checked);
            if report.is_clean() {
                println!("Integrity: 100% HEALTHY (0 corrupt blobs)");
            } else {
                println!("Integrity: CORRUPTION DETECTED!");
                println!("Corrupt blobs ({}):", report.corrupt.len());
                for hash in &report.corrupt {
                    println!("  - {}", hash.to_hex());
                }
            }
            Ok(())
        }
        Commands::Gc { path } => {
            let (mut engine, _) = Engine::open(&path, PlatformDurability, EngineConfig::default())?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let stats = engine.collect_garbage(now)?;
            println!("Garbage Collection completed.");
            println!("Chunks claimed:        {}", stats.chunks_claimed);
            println!("Blobs removed:         {}", stats.blobs_removed);
            println!("Packed blobs removed:  {}", stats.packed_blobs_removed);
            Ok(())
        }
        Commands::Pack { path, max_size } => {
            let (mut engine, _) = Engine::open(&path, PlatformDurability, EngineConfig::default())?;
            println!("Packing loose small blobs in {}...", path.display());
            let stats = engine.pack_small_blobs(max_size)?;
            println!("Packing completed!");
            println!("Blobs packed:   {}", stats.blobs_packed);
            println!("Packs created:  {}", stats.packs_created);
            println!("Bytes packed:   {}", stats.bytes_packed);
            Ok(())
        }
        Commands::Mount {
            endpoint,
            mount_path,
            token,
            read_only,
            insecure,
            ca_cert,
        } => {
            let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;

            // 1. Verify remote endpoint health
            let health = client.health().await.map_err(|e| {
                format!("Could not connect to LocalGarage endpoint at {endpoint}: {e}")
            })?;

            println!("Connected to LocalGarage node: {}", health.node_id);
            println!("Initializing Virtual Filesystem...");

            let vfs = std::sync::Arc::new(lg_sdk::VirtualFileSystem::new(client));
            vfs.refresh()
                .await
                .map_err(|e| format!("Failed to initialize VFS index: {e}"))?;

            // 2. Start embedded WebDAV loopback server
            let dav_addr = lg_sdk::webdav::serve_webdav(
                vfs.clone(),
                "127.0.0.1:0".parse().unwrap(),
                read_only,
            )
            .await
            .map_err(|e| format!("Failed to bind WebDAV loopback server: {e}"))?;

            let mount_str = mount_path.to_string_lossy().trim().to_string();
            let is_windows_drive = cfg!(windows)
                && mount_str.len() <= 3
                && mount_str
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
                && mount_str.contains(':');

            let mode_str = if read_only { "Read-Only" } else { "Read-Write" };

            if is_windows_drive {
                let drive_letter = format!("{}:", mount_str[0..1].to_uppercase());
                println!("Mapping native Windows Drive {drive_letter}...");

                // Clean up any stale mapping first
                let _ = std::process::Command::new("cmd")
                    .args(["/C", "net", "use", &drive_letter, "/delete", "/y"])
                    .output();

                let net_use_url = format!("http://{dav_addr}/");
                let output = std::process::Command::new("cmd")
                    .args([
                        "/C",
                        "net",
                        "use",
                        &drive_letter,
                        &net_use_url,
                        "/persistent:no",
                    ])
                    .output();

                match output {
                    Ok(out) if out.status.success() => {
                        let _guard = WindowsDriveGuard::new(drive_letter.clone());
                        println!("\n========================================================================");
                        println!("💽 NATIVE OS MOUNT ACTIVE: {drive_letter}\\");
                        println!("------------------------------------------------------------------------");
                        println!("Mounted Drive:     {drive_letter}");
                        println!("Remote Endpoint:   {endpoint}");
                        println!("VFS Loopback:      http://{dav_addr}/");
                        println!("Access Mode:       {mode_str}");
                        println!("Windows Explorer:  Available in 'This PC' -> {drive_letter}\\");
                        println!("========================================================================\n");

                        #[cfg(windows)]
                        {
                            let reg_check = std::process::Command::new("powershell")
                                .args([
                                    "-NoProfile",
                                    "-Command",
                                    "(Get-ItemProperty -Path 'HKLM:\\SYSTEM\\CurrentControlSet\\Services\\WebClient\\Parameters' -Name 'FileSizeLimitInBytes' -ErrorAction SilentlyContinue).FileSizeLimitInBytes",
                                ])
                                .output();
                            if let Ok(out) = reg_check {
                                let val_str =
                                    String::from_utf8_lossy(&out.stdout).trim().to_string();
                                if let Ok(val) = val_str.parse::<u64>() {
                                    if val <= 50_000_000 {
                                        println!("⚠️  NOTICE: Windows WebClient default 50MB file size limit is active.");
                                        println!("   To play/stream 4K videos larger than 50MB without error 0x800700df,");
                                        println!("   run once in Administrator PowerShell:");
                                        println!("   Set-ItemProperty -Path 'HKLM:\\SYSTEM\\CurrentControlSet\\Services\\WebClient\\Parameters' -Name 'FileSizeLimitInBytes' -Value 4294967295 -Type DWord; Restart-Service WebClient\n");
                                    }
                                }
                            }
                        }

                        println!("Ready! Press Ctrl+C to unmount and detach drive.");

                        tokio::signal::ctrl_c().await?;

                        println!("\nUnmounting Windows Drive {drive_letter}...");
                    }
                    _ => {
                        println!("⚠️ Could not automatically map drive letter via `net use`.");
                        println!("   You can still access the mounted WebDAV share at: http://{dav_addr}/");
                        println!("   Or map manually in Windows Explorer: Map Network Drive -> http://{dav_addr}/\n");
                        println!("Ready! Press Ctrl+C to stop.");
                        tokio::signal::ctrl_c().await?;
                    }
                }
            } else {
                println!(
                    "\n========================================================================"
                );
                println!("🌐 LOCALGARAGE WEBDAV MOUNT ACTIVE");
                println!(
                    "------------------------------------------------------------------------"
                );
                println!("Remote Endpoint:   {endpoint}");
                println!("WebDAV URL:        http://{dav_addr}/");
                println!("Target Mount:      {}", mount_path.display());
                println!("Access Mode:       {mode_str}");
                println!("\nPlatform Mount Instructions:");
                println!(
                    "  • macOS Finder:    Press Cmd+K in Finder -> Connect to http://{dav_addr}/"
                );
                println!(
                    "  • Linux:           sudo mount -t davfs http://{dav_addr}/ {}",
                    mount_path.display()
                );
                println!("  • Windows:         Map Network Drive -> http://{dav_addr}/");
                println!(
                    "========================================================================\n"
                );
                println!("Ready! Press Ctrl+C to stop WebDAV mount server.");
                tokio::signal::ctrl_c().await?;
                println!("\nStopped WebDAV mount server.");
            }

            Ok(())
        }
        Commands::Put {
            endpoint,
            name,
            file,
            token,
            insecure,
            ca_cert,
        } => {
            let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
            let data = tokio::fs::read(&file).await?;
            let pb = indicatif::ProgressBar::new(data.len() as u64);
            if let Ok(style) = indicatif::ProgressStyle::default_bar()
                .template("{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta}) {msg}")
            {
                pb.set_style(style.progress_chars("#>-"));
            }
            pb.set_message("Uploading chunks...");
            pb.inc(data.len() as u64);
            let meta = client.put(&name, data).await?;
            pb.finish_with_message("Upload complete!");
            println!("\n✅ Uploaded successfully!");
            println!("Object ID:     {}", meta.object_id);
            println!("Name:          {}", meta.name);
            println!("Version:       {}", meta.version);
            println!("Size (bytes):  {}", meta.size);
            println!("BLAKE3 Hash:   {}", meta.content_hash);
            println!("LSN:           {}", meta.lsn);
            if meta.deduplicated {
                println!("Deduplicated:  Yes");
            }
            Ok(())
        }
        Commands::Get {
            endpoint,
            name,
            out,
            token,
            insecure,
            ca_cert,
        } => {
            let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
            let pb = indicatif::ProgressBar::new_spinner();
            if let Ok(style) = indicatif::ProgressStyle::default_spinner()
                .template("{spinner:.green} [{elapsed_precise}] Downloading {msg}...")
            {
                pb.set_style(style);
            }
            pb.set_message(name.clone());
            let bytes = client.get(&name).await?;
            tokio::fs::write(&out, &bytes).await?;
            pb.finish_with_message(format!("Downloaded {} bytes", bytes.len()));
            println!("✅ Downloaded {} bytes to {}", bytes.len(), out.display());
            Ok(())
        }
        Commands::Delete {
            endpoint,
            name,
            token,
            insecure,
            ca_cert,
        } => {
            let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
            if client.delete(&name).await? {
                println!("Tombstoned object '{name}'");
            } else {
                println!("Object '{name}' was not found.");
            }
            Ok(())
        }
        Commands::List {
            endpoint,
            prefix,
            token,
            insecure,
            ca_cert,
        } => {
            let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
            let res = client.list(&prefix, None, None).await?;
            println!("Objects ({}):", res.names.len());
            for name in res.names {
                println!("  - {name}");
            }
            Ok(())
        }
        Commands::Health {
            endpoint,
            insecure,
            ca_cert,
        } => {
            let client = create_client(&endpoint, None, insecure, ca_cert.as_ref())?;
            let health = client.health().await?;
            println!("Node Status:         {}", health.status);
            println!("Node ID:             {}", health.node_id);
            println!("Uptime:              {} seconds", health.uptime_seconds);
            println!("Next LSN:            {}", health.next_lsn);
            println!("In-flight Uploads:   {}", health.uploads_in_flight);
            println!("Durability Policy:   {}", health.durability);
            Ok(())
        }
        Commands::Library {
            endpoint,
            kind,
            search,
            limit,
            token,
            insecure,
            ca_cert,
        } => {
            let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
            let query = lg_sdk::LibraryQuery {
                kind: (kind != "all").then_some(kind),
                search,
                limit: Some(limit.clamp(1, 10_000)),
                ..Default::default()
            };
            let response = client.list_filtered(&query).await?;
            for object in response.objects {
                println!("{:<10} {:>12} {}", object.kind, object.size, object.name);
            }
            if let Some(next) = response.next_after {
                println!("\nnext_after={next}");
            }
            Ok(())
        }
        Commands::Metrics {
            endpoint,
            insecure,
            ca_cert,
        } => {
            let client = create_client(&endpoint, None, insecure, ca_cert.as_ref())?;
            let metrics = client.metrics().await?;
            print!("{metrics}");
            Ok(())
        }
        Commands::Audit {
            endpoint,
            after,
            limit,
            token,
            insecure,
            ca_cert,
        } => {
            let client = create_client(&endpoint, Some(token), insecure, ca_cert.as_ref())?;
            let audit = client.audit(after, limit).await?;
            println!("{audit}");
            Ok(())
        }
    }
}

fn init(path: &std::path::Path) -> Result<lg_core::NodeId, Box<dyn std::error::Error>> {
    let node_id = lg_core::engine::init(path)?;
    Ok(node_id)
}

fn read_stdin_password() -> Result<String, Box<dyn std::error::Error>> {
    let mut password = String::new();
    std::io::stdin().read_to_string(&mut password)?;
    let password = password.trim_end_matches(['\r', '\n']).to_string();
    if password.is_empty() {
        return Err("password read from stdin was empty".into());
    }
    Ok(password)
}

fn set_account_enabled(
    path: &std::path::Path,
    username: &str,
    enabled: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (mut engine, _) = Engine::open(path, PlatformDurability, EngineConfig::default())?;
    let tokens = TokenStore::load(&engine)?;
    if !enabled {
        let target = tokens
            .account_by_username(username)
            .ok_or_else(|| format!("account not found: {username}"))?;
        let enabled_admins = tokens
            .accounts()
            .iter()
            .filter(|account| account.enabled && account.role == "admin")
            .count();
        if target.role == "admin" && target.enabled && enabled_admins <= 1 {
            return Err("the last enabled administrator cannot be disabled".into());
        }
    }
    let account = lg_daemon::auth::set_account_enabled(&mut engine, username, enabled)?;
    if !account.enabled {
        println!(
            "All user tokens and browser sessions for {} were revoked.",
            account.username
        );
    }
    Ok(())
}

fn delete_account(
    path: &std::path::Path,
    username: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let (mut engine, _) = Engine::open(path, PlatformDurability, EngineConfig::default())?;
    let tokens = TokenStore::load(&engine)?;
    let target = tokens
        .account_by_username(username)
        .ok_or_else(|| format!("account not found: {username}"))?;
    let enabled_admins = tokens
        .accounts()
        .iter()
        .filter(|account| account.enabled && account.role == "admin")
        .count();
    if target.role == "admin" && target.enabled && enabled_admins <= 1 {
        return Err("the last enabled administrator cannot be deleted".into());
    }
    let account = lg_daemon::auth::delete_account_with_actor(&mut engine, username, None)?;
    println!(
        "All user tokens and browser sessions for {} were revoked.",
        account.username
    );
    Ok(())
}

/// RAII Guard ensuring Windows drive letter is cleanly unmounted on normal exit, signal, or panic.
struct WindowsDriveGuard {
    drive_letter: String,
    active: bool,
}

impl WindowsDriveGuard {
    fn new(drive_letter: String) -> Self {
        Self {
            drive_letter,
            active: true,
        }
    }
}

impl Drop for WindowsDriveGuard {
    fn drop(&mut self) {
        if self.active && cfg!(windows) {
            let _ = std::process::Command::new("cmd")
                .args(["/C", "net", "use", &self.drive_letter, "/delete", "/y"])
                .output();
        }
    }
}
