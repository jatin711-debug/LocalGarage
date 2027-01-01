//! LocalGarage command-line interface.

use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Args, Parser, Subcommand};
use lg_core::durability::PlatformDurability;
use lg_core::engine::{Engine, EngineConfig};
use lg_daemon::auth::TokenStore;
use lg_daemon::tls::{ensure_node_certificate, TlsConfig};
use lg_daemon::{serve, AppState, DaemonConfig};
use lg_sdk::Client;

mod tokens;
mod versions;

use tokens::TokenCommands;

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

#[derive(Args)]
struct ServeArgs {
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
    /// Allow browser session cookies over plain HTTP on a trusted LAN.
    #[arg(long, conflicts_with = "tls")]
    allow_insecure_cookies: bool,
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
    /// Receive history pushed by a synchronous-replication primary. The
    /// node becomes a read-only replica; the primary authenticates with a
    /// credential from `lg token mint --replication-push`.
    #[arg(long, conflicts_with_all = ["follow", "sync_replication_to"])]
    accept_sync_replication: bool,
    /// Passphrase for zero-knowledge at-rest ChaCha20-Poly1305 encryption.
    #[arg(long)]
    passphrase: Option<String>,
    /// Path to 32-byte binary or 64-char hex key file for at-rest encryption.
    #[arg(long)]
    key_file: Option<PathBuf>,
    /// Root directory for verified backup bundles (default: <PATH>/backups).
    #[arg(long)]
    backup_root: Option<PathBuf>,
    /// Hours between two background integrity scrubs (0 turns them off).
    #[arg(long, default_value_t = lg_daemon::scrub::DEFAULT_INTERVAL.as_secs() / 3600)]
    scrub_interval_hours: u64,
    /// How fast the background scrub may read, in MB/s (0 removes the limit).
    #[arg(long, default_value_t = lg_daemon::scrub::DEFAULT_BYTES_PER_SECOND / 1_000_000)]
    scrub_rate: u64,
    /// Optional external HTTP embedder URL (or LG_EMBEDDER_URL), e.g. http://127.0.0.1:11434 or http://127.0.0.1:8080/v1/embeddings.
    #[arg(long)]
    embedder_url: Option<String>,
    /// Model name sent to the external HTTP embedder (or LG_EMBEDDER_MODEL).
    #[arg(long)]
    embedder_model: Option<String>,
    /// Matryoshka embedding dimension (128, 256, 512, or 768; or LG_EMBEDDER_DIM).
    #[arg(long)]
    embedder_dim: Option<u32>,
    /// Optional bearer API key for the external HTTP embedder (or LG_EMBEDDER_API_KEY).
    #[arg(long)]
    embedder_api_key: Option<String>,
    /// Explicitly allow persisting plaintext-derived embeddings in index.db on encrypted vaults.
    #[arg(long)]
    embedder_allow_encrypted: bool,
    /// Optional external HTTP face server URL (or LG_FACES_URL), e.g. http://127.0.0.1:8081/v1/faces.
    #[arg(long)]
    faces_url: Option<String>,
    /// Model name sent to the face server and stored with its results (or LG_FACES_MODEL).
    #[arg(long)]
    faces_model: Option<String>,
    /// Lowest similarity (0 to 1) at which a face counts as a named person (or LG_FACES_MATCH_THRESHOLD).
    /// Depends on the model; the default suits SFace.
    #[arg(long)]
    faces_match_threshold: Option<f32>,
    /// Optional bearer API key for the face server (or LG_FACES_API_KEY).
    #[arg(long)]
    faces_api_key: Option<String>,
    /// Explicitly allow persisting biometric face data in index.db on encrypted vaults.
    #[arg(long)]
    faces_allow_encrypted: bool,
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
        /// Initialize on FAT32 or exFAT anyway. They have no atomic
        /// rename-over-existing and no hard links, so a crash while a file is
        /// replaced can lose it. Network filesystems are refused regardless.
        #[arg(long)]
        allow_unsafe_filesystem: bool,
    },
    /// Start the LocalGarage storage daemon.
    Serve(Box<ServeArgs>),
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
    Restore {
        bundle: PathBuf,
        target: PathBuf,
        /// Restore even if the bundle lacks payloads some files need. Those
        /// files are named, and fail to read until they are uploaded again.
        #[arg(long)]
        allow_damaged: bool,
    },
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
        /// If acknowledged history in the journal is damaged or missing, keep
        /// only the history before the damage and set the rest aside as
        /// `*.orphan`. This discards acknowledged writes; use it only when no
        /// backup can restore the journal. Without it, a rebuild that would
        /// lose acknowledged writes is refused.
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
    /// Report, or with --apply reclaim, unreferenced chunks past their grace
    /// period. Without --apply nothing is removed.
    Gc {
        /// Path to the data directory.
        path: PathBuf,
        /// Remove what the preview reports. Without it, `gc` only previews.
        #[arg(long)]
        apply: bool,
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
        /// Local file to upload, or - to read standard input.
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
        /// Download this older version, as numbered by `lg versions list`.
        #[arg(long = "object-version", value_name = "NUMBER")]
        object_version: Option<u64>,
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
    /// List, restore or remove earlier versions of an overwritten object.
    Versions {
        #[command(subcommand)]
        cmd: versions::VersionCommands,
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
    /// Query node metrics with an administrator token.
    Metrics {
        /// Endpoint URL (e.g. http://127.0.0.1:7700 or https://127.0.0.1:7700).
        endpoint: String,
        /// Administrator bearer token. Prefer LG_TOKEN, which other users
        /// of this machine cannot see.
        #[arg(long)]
        token: Option<String>,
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
        token: Option<String>,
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
enum BackupCommands {
    /// Start an administrator-authorized online backup job.
    Start {
        endpoint: String,
        name: String,
        /// Back up even if some files can no longer be read in full. Without
        /// this the job fails and names them.
        #[arg(long)]
        allow_damaged: bool,
        /// Administrator bearer token. Prefer LG_TOKEN, which other users
        /// of this machine cannot see.
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        insecure: bool,
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
    /// Read the status of a backup job.
    Status {
        endpoint: String,
        job_id: String,
        /// Administrator bearer token. Prefer LG_TOKEN, which other users
        /// of this machine cannot see.
        #[arg(long)]
        token: Option<String>,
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
    /// Stop a Magic Drop link from accepting files. What was received stays.
    Revoke {
        /// Remote node endpoint URL.
        endpoint: String,
        /// The link's token id, as shown by `lg drop list`.
        id: String,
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

fn main() -> ExitCode {
    let cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "lg=info,lg_daemon=info,lg_core=info".into()),
        )
        .init();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: failed to start async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };

    let result = runtime.block_on(run(cli));
    // A backup being copied, or a read from a terminal, is not worth waiting
    // for: whatever has to survive is durable already.
    runtime.shutdown_timeout(std::time::Duration::from_secs(10));
    if let Err(e) = result {
        eprintln!("error: {e}");
        if let Some(lg_core::Error::DataDirLocked { .. }) = e.downcast_ref() {
            eprintln!(
                "The node is running. Stop it first, or use a command that talks to it: \
                 `lg token` and `lg drop` take its URL, and the dashboard manages accounts."
            );
        }
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The vault key from, in order, a passphrase, a key file, or the environment.
fn load_master_key(
    passphrase: Option<String>,
    key_file: Option<PathBuf>,
    salt: Option<&[u8]>,
) -> Result<Option<lg_core::crypto::MasterKey>, Box<dyn std::error::Error>> {
    use lg_core::crypto::MasterKey;

    // 64 hex digits are the key itself; any other text is a passphrase.
    let from_text = |text: &str| -> lg_core::Result<MasterKey> {
        let text = text.trim();
        if text.len() == 64 {
            MasterKey::from_hex(text)
        } else {
            MasterKey::from_passphrase(text, salt)
        }
    };
    if let Some(passphrase) = passphrase.or_else(|| std::env::var("LG_PASSPHRASE").ok()) {
        return Ok(Some(MasterKey::from_passphrase(&passphrase, salt)?));
    }
    if let Some(path) = key_file.or_else(|| std::env::var("LG_KEY_FILE").ok().map(PathBuf::from)) {
        let content = std::fs::read(&path)
            .map_err(|e| format!("Failed to read key file {}: {e}", path.display()))?;
        if let Ok(text) = std::str::from_utf8(&content) {
            return Ok(Some(from_text(text)?));
        }
        let raw: [u8; 32] = content.try_into().map_err(|content: Vec<u8>| {
            format!(
                "Key file {} must hold 64 hex digits, a passphrase, or exactly 32 raw bytes (got {} bytes)",
                path.display(),
                content.len()
            )
        })?;
        return Ok(Some(MasterKey::from_raw(raw)));
    }
    match std::env::var("LG_ENCRYPTION_KEY") {
        Ok(text) => Ok(Some(from_text(&text)?)),
        Err(_) => Ok(None),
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
            allow_unsafe_filesystem,
        } => {
            let username =
                admin_username.ok_or("--admin-username is required for a fresh v0.7 vault")?;
            if !admin_password_stdin {
                return Err(
                    "--admin-password-stdin is required for the initial administrator".into(),
                );
            }
            let password = read_stdin_password()?;
            // Before anything is created: a vault without an administrator is of
            // no use, and the next attempt would find it in the way.
            lg_daemon::auth::check_new_account(&username, &password)?;
            let node_id = init(
                &path,
                lg_core::engine::InitOptions {
                    allow_unsafe_filesystem,
                },
            )?;
            let (mut engine, _) = Engine::open(&path, PlatformDurability, EngineConfig::default())?;
            let account =
                lg_daemon::auth::create_account(&mut engine, &username, &password, "admin", None)?;
            println!("Administrator account created: {}", account.username);
            println!("Initialized data directory at: {}", path.display());
            println!("Node Identity: {node_id}");
            Ok(())
        }
        Commands::Serve(serve_args) => {
            let ServeArgs {
                path,
                bind,
                allow_anonymous,
                tls,
                allow_insecure_cookies,
                auto_remote,
                follow,
                follow_token,
                follow_insecure,
                follow_ca_cert,
                sync_replication_to,
                sync_token,
                sync_insecure,
                sync_ca_cert,
                accept_sync_replication,
                passphrase,
                key_file,
                backup_root,
                scrub_interval_hours,
                scrub_rate,
                embedder_url,
                embedder_model,
                embedder_dim,
                embedder_api_key,
                embedder_allow_encrypted,
                faces_url,
                faces_model,
                faces_match_threshold,
                faces_api_key,
                faces_allow_encrypted,
            } = *serve_args;
            let salt = lg_core::engine::Layout::new(&path).load_salt()?;
            let master_key = load_master_key(passphrase, key_file, salt.as_deref())?;
            if master_key.is_some() && salt.is_none() {
                tracing::warn!(
                    "Vault has no unique SALT file (legacy format); falling back to default global salt"
                );
            }

            let (mut engine, recovery) =
                Engine::open(&path, PlatformDurability, EngineConfig::default())?;
            // Before anything is served: a wrong or missing key must stop the
            // start, not surface as files nobody can read later.
            let replica = (follow.is_some() || accept_sync_replication)
                && !lg_daemon::replication::promoted_here(&engine);
            let crypto = master_key.clone().map(lg_core::crypto::CryptoSuite::new);
            if replica {
                engine.unlock_replica(crypto)?;
            } else {
                engine.unlock(crypto)?;
            }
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
            for warning in lg_core::durability::probe_filesystem(&path).warnings() {
                tracing::warn!("{warning}");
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
            } else if accept_sync_replication {
                "Follower (Sync Replication Receiver)"
            } else if sync_follower_config.is_some() {
                "Primary (Sync Replication Active)"
            } else {
                "Primary"
            };

            let is_enc = master_key.is_some();
            let backup_root = backup_root.unwrap_or_else(|| path.join("backups"));
            let embedder_url = embedder_url.or_else(|| std::env::var("LG_EMBEDDER_URL").ok());
            let embedder_model = embedder_model
                .or_else(|| std::env::var("LG_EMBEDDER_MODEL").ok())
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| lg_daemon::search::DEFAULT_EMBEDDER_MODEL.to_string());
            let embedder_dim = embedder_dim
                .or_else(|| {
                    std::env::var("LG_EMBEDDER_DIM")
                        .ok()
                        .and_then(|v| v.trim().parse::<u32>().ok())
                })
                .unwrap_or(lg_daemon::search::DEFAULT_EMBEDDER_DIM);
            let embedder_api_key = embedder_api_key
                .or_else(|| std::env::var("LG_EMBEDDER_API_KEY").ok())
                .filter(|v| !v.trim().is_empty());
            let embedder = embedder_url.and_then(|url| {
                let trimmed = url.trim().to_string();
                if trimmed.is_empty() {
                    return None;
                }
                Some(lg_daemon::search::EmbedderConfig {
                    url: trimmed,
                    model: embedder_model,
                    dim: embedder_dim,
                    api_key: embedder_api_key,
                    allow_encrypted: embedder_allow_encrypted,
                    timeout: std::time::Duration::from_secs(30),
                })
            });
            let env_or = |flag: Option<String>, var: &str| {
                flag.or_else(|| std::env::var(var).ok())
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            };
            let faces = env_or(faces_url, "LG_FACES_URL").map(|url| {
                let mut config = lg_daemon::faces::FaceConfig::new(url);
                if let Some(model) = env_or(faces_model, "LG_FACES_MODEL") {
                    config.model = model;
                }
                config.api_key = env_or(faces_api_key, "LG_FACES_API_KEY");
                config.allow_encrypted = faces_allow_encrypted;
                config
            });
            let faces = match (faces, env_or(None, "LG_FACES_MATCH_THRESHOLD")) {
                (Some(mut config), from_env) => {
                    let threshold = match (faces_match_threshold, from_env) {
                        (Some(value), _) => value,
                        (None, Some(text)) => text
                            .parse()
                            .map_err(|_| "LG_FACES_MATCH_THRESHOLD must be a number")?,
                        (None, None) => config.match_threshold,
                    };
                    if !(threshold > 0.0 && threshold <= 1.0) {
                        return Err("the face match threshold must be above 0 and at most 1".into());
                    }
                    config.match_threshold = threshold;
                    Some(config)
                }
                (None, _) => None,
            };
            let config = DaemonConfig {
                bind,
                allow_anonymous,
                tls: tls_config,
                allow_insecure_cookies,
                follow: follow_config,
                sync_follower: sync_follower_config,
                accept_sync_replication,
                encryption_key: master_key,
                backup_root,
                scrub_interval: (scrub_interval_hours > 0)
                    .then(|| Duration::from_secs(scrub_interval_hours.saturating_mul(3600))),
                scrub_bytes_per_second: (scrub_rate > 0)
                    .then(|| scrub_rate.saturating_mul(1_000_000)),
                embedder,
                faces,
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
            if state.search().is_active() {
                println!(
                    "🔎 Semantic Search: ACTIVE (model={}, dim={})",
                    state.search().model().unwrap_or_default(),
                    state.search().dim().unwrap_or_default()
                );
            } else if state.search().encrypted_blocked() {
                println!(
                    "🔎 Semantic Search: PAUSED on encrypted vault (pass --embedder-allow-encrypted to opt in)"
                );
            }
            if let Some(model) = state.faces().model() {
                println!("🙂 Face Scanning: ACTIVE (model={model})");
            } else if state.faces().encrypted_blocked() {
                println!(
                    "🙂 Face Scanning: PAUSED on encrypted vault (pass --faces-allow-encrypted to opt in)"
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
            engine.set_config(
                lg_daemon::replication::PROMOTED_NODE_KEY,
                &node_id.to_string(),
            )?;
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
        Commands::Token { cmd } => tokens::run(cmd).await,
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
                DropCommands::Revoke {
                    endpoint,
                    id,
                    token,
                    insecure,
                    ca_cert,
                } => {
                    let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
                    if !client.revoke_drop_token(&id).await? {
                        return Err(format!("no such Magic Drop link: {id}").into());
                    }
                    println!("Magic Drop link revoked: {id}");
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
                allow_damaged,
                token,
                insecure,
                ca_cert,
            } => {
                let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
                let job = client.start_backup_with(&name, allow_damaged).await?;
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
                let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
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
        Commands::Restore {
            bundle,
            target,
            allow_damaged,
        } => {
            let on_damage = if allow_damaged {
                lg_core::backup::OnDamage::Accept
            } else {
                lg_core::backup::OnDamage::Refuse
            };
            let (manifest, damage) =
                lg_core::backup::restore_with(&bundle, &target, PlatformDurability, on_damage)?;
            let (mut engine, _) =
                Engine::open(&target, PlatformDurability, EngineConfig::default())?;
            let mut scrub = engine.scrub()?;
            // Losses named and accepted above are not news.
            scrub.missing.retain(|hash| {
                let hash = hash.to_hex();
                !damage.missing.contains(&hash) && !damage.damaged.contains(&hash)
            });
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
            if !damage.is_empty() {
                println!("WARNING: restored without {damage}");
                for name in &damage.objects {
                    println!("  unreadable: {name}");
                }
            }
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
            let snapshot = lg_daemon::diagnostics::collect_fresh(&state)?;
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
                println!(
                    "Payloads:             {} corrupt, {} missing, {} stray",
                    snapshot.corrupt_payloads, snapshot.missing_payloads, snapshot.stray_payloads
                );
                println!(
                    "Damaged journal:      {} segments",
                    snapshot.damaged_journal_segments
                );
                println!("Durability:           {}", snapshot.durability);
                println!(
                    "Filesystem:           {} ({})",
                    snapshot.filesystem_type, snapshot.filesystem_class
                );
                for warning in &snapshot.filesystem_warnings {
                    println!("  warning: {warning}");
                }
            }
            // Scripts and monitoring rely on the exit status, not the text.
            if snapshot.status != "healthy" {
                return Err("diagnostics found problems; see the report above".into());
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
                    "WARNING: salvaging the journal. History after any damage is set aside \
                     (kept as *.orphan) and acknowledged writes in it will be lost."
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
                for path in &recovery.journal.set_aside {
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
            println!(
                "Journal:       {} closed segments",
                report.journal_segments_checked
            );
            if report.is_clean() {
                println!("Integrity: 100% HEALTHY (0 corrupt blobs)");
                Ok(())
            } else {
                println!("Integrity: CORRUPTION DETECTED!");
                println!("Corrupt blobs ({}):", report.corrupt.len());
                for hash in &report.corrupt {
                    println!("  - {}", hash.to_hex());
                }
                if !report.packed_corrupt.is_empty() {
                    println!("Corrupt packed blobs: {}", report.packed_corrupt.len());
                }
                if !report.journal_damage.is_empty() {
                    println!(
                        "Damaged journal segments ({}), copy the whole data directory elsewhere \
                         before doing anything else:",
                        report.journal_damage.len()
                    );
                    for path in &report.journal_damage {
                        println!("  - {}", path.display());
                    }
                }
                if !report.strays.is_empty() {
                    println!("Stray payloads: {}", report.strays.len());
                }
                if !report.missing.is_empty() {
                    println!(
                        "Missing referenced chunks ({}), objects using them are known-lost:",
                        report.missing.len()
                    );
                    for hash in &report.missing {
                        println!("  - {}", hash.to_hex());
                    }
                }
                if !report.inline_corrupt.is_empty() {
                    println!(
                        "Damaged inline bodies in index.db: {} (run `lg rebuild-index` to restore them from the journal)",
                        report.inline_corrupt.len()
                    );
                }
                // Scripts and monitoring rely on the exit status, not the text.
                Err("integrity scrub found problems; see the report above".into())
            }
        }
        Commands::Gc { path, apply } => {
            let (mut engine, _) = Engine::open(&path, PlatformDurability, EngineConfig::default())?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            if apply {
                // What is past its 30 days goes first, as in the daemon.
                while engine.purge_expired_with_lsn(now)?.is_some() {}
                let stats = engine.collect_garbage(now)?;
                println!("Garbage collection completed.");
                println!("Chunks claimed:        {}", stats.chunks_claimed);
                println!("Blobs removed:         {}", stats.blobs_removed);
                println!("Packed blobs removed:  {}", stats.packed_blobs_removed);
                println!("Held by uploads:       {}", stats.chunks_pinned);
            } else {
                let stats = engine.preview_garbage(now)?;
                println!("Garbage collection preview (nothing was removed).");
                println!("Chunks to claim:       {}", stats.chunks_claimed);
                println!("Blobs to remove:       {}", stats.blobs_removed);
                println!("Packed blobs to remove: {}", stats.packed_blobs_removed);
                println!("Held by uploads:       {}", stats.chunks_pinned);
                println!("Run `lg gc {} --apply` to collect.", path.display());
            }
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
            let mount = lg_sdk::webdav::serve_webdav(
                vfs.clone(),
                "127.0.0.1:0".parse().unwrap(),
                read_only,
            )
            .await
            .map_err(|e| format!("Failed to bind WebDAV loopback server: {e}"))?;

            let dav_addr = mount.addr;
            let mode_str = if read_only { "Read-Only" } else { "Read-Write" };

            #[cfg(windows)]
            if let Some(drive_letter) = windows_mount::drive_letter(&mount_path) {
                println!("Mapping native Windows Drive {drive_letter}...");
                let drive = drive_letter.clone();
                let password = mount.password.clone();
                match tokio::task::spawn_blocking(move || {
                    windows_mount::connect(&drive, dav_addr, &password)
                })
                .await?
                {
                    Ok(_guard) => {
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
                    Err(error) => {
                        println!("Could not map drive {drive_letter}: {error}");
                        println!("WebDAV username: {}", lg_sdk::webdav::MOUNT_USER);
                        println!("WebDAV password for this mount: {}", mount.password);
                        println!("   You can still access the mounted WebDAV share at: http://{dav_addr}/");
                        println!("   Or map manually in Windows Explorer: Map Network Drive -> http://{dav_addr}/\n");
                        println!("Ready! Press Ctrl+C to stop.");
                        tokio::signal::ctrl_c().await?;
                    }
                }
                return Ok(());
            }
            {
                println!(
                    "\n========================================================================"
                );
                println!("🌐 LOCALGARAGE WEBDAV MOUNT ACTIVE");
                println!(
                    "------------------------------------------------------------------------"
                );
                println!("Remote Endpoint:   {endpoint}");
                println!("WebDAV URL:        http://{dav_addr}/");
                println!("WebDAV username:   {}", lg_sdk::webdav::MOUNT_USER);
                println!("WebDAV password for this mount: {}", mount.password);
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
            let from_stdin = file == std::path::Path::new("-");
            let known = if from_stdin {
                None
            } else {
                // A pipe and the files under /proc say that they are empty.
                let source = tokio::fs::File::open(&file).await?;
                let metadata = source.metadata().await?;
                if metadata.is_file() && metadata.len() > 0 {
                    Some((source, metadata.len()))
                } else {
                    let (meta, local) = put_unsized(&client, &name, source).await?;
                    return report_upload(&meta, &local, &file);
                }
            };
            let Some((source, len)) = known else {
                let (meta, local) = put_unsized(&client, &name, tokio::io::stdin()).await?;
                return report_upload(&meta, &local, &file);
            };
            let pb = byte_progress_bar(len);
            pb.set_message("Uploading...");
            // Stream the file with its length declared (bounded-quota
            // accounts require it); the bar advances as the transport takes
            // each chunk, not before the request starts.
            let (digest_tx, digest_rx) = tokio::sync::oneshot::channel();
            let body = file_upload_stream(UploadSource {
                file: tokio::io::AsyncReadExt::take(source, len),
                hasher: lg_core::Blake3Hasher::new(),
                sent: 0,
                len,
                progress: pb.clone(),
                digest: Some(digest_tx),
            });
            let meta = match client.put_stream_sized(&name, body, len, None).await {
                Ok(meta) => meta,
                Err(error) => {
                    pb.abandon_with_message("Upload failed");
                    return Err(error.into());
                }
            };
            pb.finish_with_message("Upload complete!");
            // The digest is missing only when there was nothing to read.
            let local = digest_rx.await;
            let local = local.unwrap_or_else(|_| meta.content_hash.clone());
            report_upload(&meta, &local, &file)
        }
        Commands::Get {
            endpoint,
            name,
            out,
            object_version,
            token,
            insecure,
            ca_cert,
        } => {
            let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
            let mut download = match object_version {
                Some(version) => client.get_version_stream(&name, version).await?,
                None => client.get_object_stream(&name).await?,
            };
            let pb = match download.content_length() {
                Some(len) => byte_progress_bar(len),
                None => {
                    let pb = indicatif::ProgressBar::new_spinner();
                    if let Ok(style) = indicatif::ProgressStyle::default_spinner()
                        .template("{spinner:.green} [{elapsed_precise}] {bytes} {msg}")
                    {
                        pb.set_style(style);
                    }
                    pb
                }
            };
            pb.set_message(format!("Downloading {name}"));
            let progress = pb.clone();
            match download_to_path(&mut download, &out, move |n| progress.inc(n)).await {
                Ok(written) => {
                    pb.finish_with_message(format!("Downloaded {written} bytes"));
                    println!("✅ Downloaded {written} bytes to {}", out.display());
                    Ok(())
                }
                Err(error) => {
                    pb.abandon_with_message("Download failed");
                    Err(error)
                }
            }
        }
        Commands::Versions { cmd } => versions::run(cmd).await,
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
            use std::io::Write as _;
            let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
            let stdout = std::io::stdout();
            let mut out = std::io::BufWriter::with_capacity(64 * 1024, stdout.lock());
            writeln!(out, "Objects:")?;
            let total = print_listing(&client, &prefix, None, &mut out).await?;
            writeln!(out, "({total} total)")?;
            out.flush()?;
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
            token,
            insecure,
            ca_cert,
        } => {
            let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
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
            let client = create_client(&endpoint, token, insecure, ca_cert.as_ref())?;
            let audit = client.audit(after, limit).await?;
            println!("{audit}");
            Ok(())
        }
    }
}

/// Print every object name under `prefix`, following the listing cursor to
/// the end. Pages are written as they arrive so a large namespace is never
/// held in memory. Returns the number of names printed.
async fn print_listing(
    client: &Client,
    prefix: &str,
    page_size: Option<usize>,
    out: &mut impl std::io::Write,
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut total = 0usize;
    let mut after: Option<String> = None;
    loop {
        let page = client.list(prefix, after.as_deref(), page_size).await?;
        total += page.names.len();
        for name in &page.names {
            writeln!(out, "  - {name}")?;
        }
        match page.next_after {
            Some(next) if after.as_deref() == Some(next.as_str()) => {
                return Err("the server repeated a listing cursor".into());
            }
            Some(next) => after = Some(next),
            None => break,
        }
    }
    Ok(total)
}

fn byte_progress_bar(len: u64) -> indicatif::ProgressBar {
    let pb = indicatif::ProgressBar::new(len);
    if let Ok(style) = indicatif::ProgressStyle::default_bar().template(
        "{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta}) {msg}",
    ) {
        pb.set_style(style.progress_chars("#>-"));
    }
    pb
}

/// Read size for streamed uploads. Each read is one blocking file operation,
/// so it is kept large.
const UPLOAD_READ_CHUNK: usize = 1024 * 1024;

/// Chunks of [`put_unsized`] on their way at the same time.
const UNSIZED_IN_FLIGHT: usize = 3;

/// Upload everything `source` gives until it ends, without knowing beforehand
/// how much that is. Returns the BLAKE3 digest of what was read as well.
///
/// Accounts with a quota have to declare the length of an upload, so anything
/// that is not over after one chunk goes through an upload session, whose
/// chunks each have a length.
async fn put_unsized(
    client: &lg_sdk::Client,
    name: &str,
    mut source: impl tokio::io::AsyncRead + Unpin,
) -> Result<(lg_sdk::ObjectMeta, String), Box<dyn std::error::Error>> {
    use tokio::io::AsyncReadExt as _;

    let mut hasher = lg_core::Blake3Hasher::new();
    let mut next = async || -> std::io::Result<lg_sdk::Bytes> {
        let mut chunk = Vec::with_capacity(64 * 1024);
        let limit = lg_sdk::SESSION_CHUNK_MAX as u64;
        (&mut source).take(limit).read_to_end(&mut chunk).await?;
        hasher.update(&chunk);
        Ok(chunk.into())
    };

    let first = next().await?;
    if first.len() < lg_sdk::SESSION_CHUNK_MAX {
        let meta = client.put(name, first).await?;
        return Ok((meta, hasher.finish().to_hex()));
    }
    let session = client.create_upload_session(name).await?;
    let staged = async {
        let mut sending = tokio::task::JoinSet::new();
        let (mut seq, mut chunk) = (0u32, first);
        while !chunk.is_empty() {
            if sending.len() == UNSIZED_IN_FLIGHT {
                sending.join_next().await.transpose()?.transpose()?;
            }
            let (client, session) = (client.clone(), session.clone());
            sending.spawn(async move { client.stage_chunk(&session, seq, chunk).await });
            seq += 1;
            chunk = next().await?;
        }
        while let Some(sent) = sending.join_next().await {
            sent??;
        }
        Ok::<_, Box<dyn std::error::Error>>(client.commit_upload_session(&session).await?)
    };
    match staged.await {
        Ok(meta) => Ok((meta, hasher.finish().to_hex())),
        Err(error) => {
            // Nobody knows the session, so nobody could go on with it.
            let _ = client.abort_upload_session(&session).await;
            Err(error)
        }
    }
}

/// Say what was uploaded, once it is certain to be what was read.
fn report_upload(
    meta: &lg_sdk::ObjectMeta,
    local: &str,
    file: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    if !local.eq_ignore_ascii_case(&meta.content_hash) {
        return Err(format!(
            "version {} of '{}' was committed with hash {}, but the bytes read from {} hash to {local}",
            meta.version,
            meta.name,
            meta.content_hash,
            file.display()
        )
        .into());
    }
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

/// State for [`file_upload_stream`].
struct UploadSource {
    /// The file, limited to the length declared in Content-Length.
    file: tokio::io::Take<tokio::fs::File>,
    hasher: lg_core::Blake3Hasher,
    sent: u64,
    len: u64,
    progress: indicatif::ProgressBar,
    /// Receives the BLAKE3 hex digest of everything read, as soon as exactly
    /// `len` bytes have been handed out. (The transport stops polling a
    /// body once its Content-Length is satisfied, so the stream's own end
    /// may never be observed.) Not sent for an empty file.
    digest: Option<tokio::sync::oneshot::Sender<String>>,
}

/// Stream a file as an upload body. A dedicated blocking reader thread reads
/// 1 MiB chunks and computes BLAKE3 off the async runtime while pipelining
/// into the HTTP transport. A file that shrinks below the declared length ends
/// the stream with an error, so the daemon never commits a short object.
fn file_upload_stream(
    source: UploadSource,
) -> impl futures_util::Stream<Item = std::io::Result<lg_sdk::Bytes>> + Send + 'static {
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<lg_sdk::Bytes>>(2);
    tokio::spawn(async move {
        let UploadSource {
            file,
            mut hasher,
            mut sent,
            len,
            progress,
            mut digest,
        } = source;
        if sent >= len {
            return;
        }
        let std_file = file.into_inner().into_std().await;
        let _ = tokio::task::spawn_blocking(move || {
            use std::io::Read as _;
            let mut reader = std_file.take(len.saturating_sub(sent));
            while sent < len {
                let remaining = len.saturating_sub(sent);
                let target =
                    UPLOAD_READ_CHUNK.min(usize::try_from(remaining).unwrap_or(UPLOAD_READ_CHUNK));
                let mut buf = Vec::with_capacity(target);
                let mut filled = 0usize;
                while filled < target {
                    let prev_len = buf.len();
                    let next_len = target;
                    buf.resize(next_len, 0);
                    match reader.read(&mut buf[prev_len..]) {
                        Ok(0) => {
                            buf.truncate(prev_len);
                            break;
                        }
                        Ok(n) => {
                            filled += n;
                            buf.truncate(prev_len + n);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                            buf.truncate(prev_len);
                        }
                        Err(e) => {
                            let _ = tx.blocking_send(Err(e));
                            return;
                        }
                    }
                }
                if filled == 0 {
                    let _ = tx.blocking_send(Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        format!("file shrank during upload: read {sent} of {len} bytes"),
                    )));
                    return;
                }
                hasher.update(&buf);
                sent += filled as u64;
                progress.inc(filled as u64);
                if sent == len {
                    if let Some(digest_tx) = digest.take() {
                        let _ = digest_tx.send(hasher.finish().to_hex());
                    }
                }
                if tx.blocking_send(Ok(lg_sdk::Bytes::from(buf))).is_err() {
                    return;
                }
            }
        })
        .await;
    });

    futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

/// Hidden sibling path used while a download is in progress.
fn partial_path(out: &std::path::Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let file_name = out
        .file_name()
        .ok_or_else(|| format!("{} does not name a file", out.display()))?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let partial = format!(
        ".{}.lg-partial-{}-{nonce:08x}",
        file_name.to_string_lossy(),
        std::process::id()
    );
    Ok(match out.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(partial),
        _ => PathBuf::from(partial),
    })
}

/// Stream a download to `out` without ever exposing a partial file there.
///
/// Bytes go to a hidden sibling file. Only once the body has ended with
/// exactly the advertised length, its BLAKE3 digest matches the object's
/// content hash (when the server reports one), and the file is flushed and
/// synced is it renamed over `out`. On any failure the temporary file is
/// removed and `out` is left as it was.
async fn download_to_path(
    download: &mut lg_sdk::ObjectDownload,
    out: &std::path::Path,
    on_bytes: impl FnMut(u64),
) -> Result<u64, Box<dyn std::error::Error>> {
    let temp = partial_path(out)?;
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .await?;
    let outcome = match write_verified(download, file, on_bytes).await {
        Ok(written) => tokio::fs::rename(&temp, out)
            .await
            .map(|()| written)
            .map_err(Into::into),
        Err(error) => Err(error),
    };
    if outcome.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    outcome
}

async fn write_verified(
    download: &mut lg_sdk::ObjectDownload,
    file: tokio::fs::File,
    mut on_bytes: impl FnMut(u64),
) -> Result<u64, Box<dyn std::error::Error>> {
    let std_file = file.into_std().await;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<lg_sdk::Bytes>(4);
    let writer_task = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
        use std::io::Write as _;
        // One blocking write per MiB rather than one per network chunk, and
        // BLAKE3 hashing runs off the async worker thread.
        let mut writer = std::io::BufWriter::with_capacity(1024 * 1024, std_file);
        let mut hasher = lg_core::Blake3Hasher::new();
        while let Some(chunk) = rx.blocking_recv() {
            hasher.update(&chunk);
            writer.write_all(&chunk)?;
        }
        writer.flush()?;
        let file = writer.into_inner().map_err(|e| e.into_error())?;
        file.sync_all()?;
        // Close the handle before the caller renames: Windows refuses to rename
        // an open file.
        drop(file);
        Ok(hasher.finish().to_hex())
    });

    while let Some(chunk) = download.chunk().await? {
        let len = chunk.len() as u64;
        if tx.send(chunk).await.is_err() {
            break;
        }
        on_bytes(len);
    }
    drop(tx);

    let actual = writer_task
        .await
        .map_err(|e| std::io::Error::other(format!("download writer task failed: {e}")))??;

    let expected = download
        .content_hash()
        .filter(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
    if let Some(expected) = expected {
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(format!(
                "downloaded bytes hash to {actual}, but the object's content hash is {expected}"
            )
            .into());
        }
    }
    Ok(download.received())
}

fn init(
    path: &std::path::Path,
    options: lg_core::engine::InitOptions,
) -> Result<lg_core::NodeId, Box<dyn std::error::Error>> {
    let node_id = lg_core::engine::init_with_options(
        path,
        &lg_core::durability::PlatformDurability,
        options,
    )?;
    // Init refuses what it must; anything it accepted with a limitation is
    // said once here.
    for warning in lg_core::durability::probe_filesystem(path).warnings() {
        eprintln!("warning: {warning}");
    }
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

#[cfg(windows)]
mod windows_mount;

#[cfg(test)]
mod tests {
    use super::*;
    use lg_daemon::auth::{create_account, mint_user_token};
    use std::path::Path;

    struct Node {
        _tmp: tempfile::TempDir,
        endpoint: String,
        admin: String,
        bounded: String,
    }

    async fn spawn_node() -> Node {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        lg_core::engine::init(&root).unwrap();
        let config = EngineConfig {
            free_bytes_floor: 0,
            free_fraction_floor: 0.0,
            ..EngineConfig::default()
        };
        let (mut engine, _) = Engine::open(&root, PlatformDurability, config).unwrap();
        let admin = lg_daemon::auth::mint(&mut engine, "primary")
            .unwrap()
            .secret;
        let account = create_account(
            &mut engine,
            "quota",
            "quota-password-123",
            "member",
            Some(1 << 24),
        )
        .unwrap();
        let scopes = vec!["objects:read".to_string(), "objects:write".to_string()];
        let bounded = mint_user_token(&mut engine, &account, "quota", scopes)
            .unwrap()
            .secret;
        let tokens = TokenStore::load(&engine).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = AppState::new(
            engine,
            tokens,
            DaemonConfig {
                bind: addr,
                scrub_interval: None,
                gc_interval: None,
                session_sweep_interval: None,
                ..DaemonConfig::default()
            },
        );
        tokio::spawn(async move {
            let _ = axum_serve(listener, state).await;
        });
        Node {
            _tmp: tmp,
            endpoint: format!("http://{addr}"),
            admin,
            bounded,
        }
    }

    async fn axum_serve(listener: tokio::net::TcpListener, state: AppState) -> std::io::Result<()> {
        axum::serve(listener, lg_daemon::router(state)).await
    }

    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires the Windows WebClient redirector and a free drive letter"]
    async fn native_drive_reads_through_the_authenticated_bridge() {
        let node = spawn_node().await;
        let client = Client::with_token(&node.endpoint, &node.bounded).unwrap();
        client
            .put("probe.txt", b"mounted".as_slice())
            .await
            .unwrap();
        let vfs = std::sync::Arc::new(lg_sdk::VirtualFileSystem::new(client));
        let mount = lg_sdk::webdav::serve_webdav(vfs, ([127, 0, 0, 1], 0).into(), false)
            .await
            .unwrap();
        tokio::task::spawn_blocking(move || {
            let letter = ('D'..='Z')
                .rev()
                .map(|c| format!("{c}:"))
                .find(|drive| !Path::new(&format!("{drive}\\")).exists())
                .unwrap();
            let _guard = windows_mount::connect(&letter, mount.addr, &mount.password).unwrap();
            assert_eq!(
                std::fs::read(format!("{letter}\\probe.txt")).unwrap(),
                b"mounted"
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn put_streams_a_file_with_its_length_to_a_bounded_account() {
        let node = spawn_node().await;
        let client = Client::with_token(&node.endpoint, &node.bounded).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload.bin");
        let payload: Vec<u8> = (0..(UPLOAD_READ_CHUNK as u32 * 2 + 17))
            .map(|i| (i % 241) as u8)
            .collect();
        std::fs::write(&path, &payload).unwrap();

        let file = tokio::fs::File::open(&path).await.unwrap();
        let len = file.metadata().await.unwrap().len();
        let progress = indicatif::ProgressBar::hidden();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let body = file_upload_stream(UploadSource {
            file: tokio::io::AsyncReadExt::take(file, len),
            hasher: lg_core::Blake3Hasher::new(),
            sent: 0,
            len,
            progress: progress.clone(),
            digest: Some(tx),
        });
        let meta = client
            .put_stream_sized("cli/upload #1.bin", body, len, None)
            .await
            .unwrap();
        assert_eq!(meta.size, payload.len() as u64);
        assert_eq!(progress.position(), payload.len() as u64);
        assert_eq!(rx.await.unwrap(), meta.content_hash);
        assert_eq!(client.get("cli/upload #1.bin").await.unwrap(), payload);
    }

    #[tokio::test]
    async fn get_streams_through_a_temp_file_and_verifies_the_hash() {
        let node = spawn_node().await;
        let client = Client::with_token(&node.endpoint, &node.admin).unwrap();
        let payload: Vec<u8> = (0..700_000u32).map(|i| (i % 239) as u8).collect();
        client.put("cli/get.bin", payload.clone()).await.unwrap();

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("get.bin");
        std::fs::write(&out, b"previous contents").unwrap();
        let mut download = client.get_object_stream("cli/get.bin").await.unwrap();
        let mut seen = 0;
        let written = download_to_path(&mut download, &out, |n| seen += n)
            .await
            .unwrap();
        assert_eq!(written, payload.len() as u64);
        assert_eq!(seen, payload.len() as u64);
        assert_eq!(std::fs::read(&out).unwrap(), payload);
        assert_eq!(dir_entries(dir.path()), vec!["get.bin"]);
    }

    /// Serve one canned HTTP response per connection.
    async fn spawn_raw_server(response: &'static [u8]) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0u8; 4096];
                let _ = socket.read(&mut request).await;
                let _ = socket.write_all(response).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn failed_downloads_never_touch_the_destination() {
        let truncated = spawn_raw_server(
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabcd",
        )
        .await;
        let wrong_hash = spawn_raw_server(
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nETag: \"0000000000000000000000000000000000000000000000000000000000000000\"\r\nConnection: close\r\n\r\nabcd",
        )
        .await;

        for endpoint in [truncated, wrong_hash] {
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("keep.txt");
            std::fs::write(&out, b"original").unwrap();
            let client = Client::new(&endpoint).unwrap();
            let mut download = client.get_object_stream("any").await.unwrap();
            let result = download_to_path(&mut download, &out, |_| {}).await;
            assert!(result.is_err(), "{endpoint} should fail");
            assert_eq!(std::fs::read(&out).unwrap(), b"original");
            assert_eq!(
                dir_entries(dir.path()),
                vec!["keep.txt"],
                "temp file removed"
            );
        }
    }

    #[tokio::test]
    async fn list_follows_the_cursor_past_the_first_page() {
        let node = spawn_node().await;
        let client = Client::with_token(&node.endpoint, &node.admin).unwrap();
        for index in 0..5 {
            client
                .put(&format!("listing/item #{index}"), &b"x"[..])
                .await
                .unwrap();
        }
        let mut out = Vec::new();
        let total = print_listing(&client, "listing/", Some(2), &mut out)
            .await
            .unwrap();
        assert_eq!(total, 5);
        let text = String::from_utf8(out).unwrap();
        for index in 0..5 {
            assert!(
                text.contains(&format!("  - listing/item #{index}\n")),
                "{text}"
            );
        }
    }

    fn find_blob(dir: &Path) -> Option<PathBuf> {
        for entry in std::fs::read_dir(dir).ok()? {
            let path = entry.ok()?.path();
            if path.is_dir() {
                if let Some(found) = find_blob(&path) {
                    return Some(found);
                }
            } else if path.file_name().is_some_and(|name| name.len() == 64) {
                return Some(path);
            }
        }
        None
    }

    #[tokio::test]
    async fn scrub_exits_with_an_error_when_corruption_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        lg_core::engine::init(&root).unwrap();
        {
            let (mut engine, _) =
                Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
            let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 233) as u8).collect();
            engine
                .put("scrub/target.bin", std::io::Cursor::new(payload))
                .unwrap();
        }
        let scrub = || Cli::try_parse_from(["lg", "scrub", root.to_str().unwrap()]).unwrap();
        assert!(run(scrub()).await.is_ok(), "clean store scrubs cleanly");

        let blob = find_blob(&root.join("blobs")).expect("a loose blob");
        std::fs::write(&blob, b"not the original bytes").unwrap();
        assert!(
            run(scrub()).await.is_err(),
            "corruption must fail the command"
        );
    }
}
