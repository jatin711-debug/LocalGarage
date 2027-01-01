//! `lg versions`: what an object contained before it was overwritten.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, Subcommand};
use lg_sdk::Client;

#[derive(Subcommand)]
pub enum VersionCommands {
    /// List an object's current version and the ones it replaced.
    List {
        /// Endpoint URL (e.g. http://127.0.0.1:7700 or https://127.0.0.1:7700).
        endpoint: String,
        /// Object name on the node.
        name: String,
        #[command(flatten)]
        connection: Connection,
    },
    /// Make an older version current again. The one it replaces is kept, so
    /// this can be undone.
    Restore {
        /// Endpoint URL.
        endpoint: String,
        /// Object name on the node.
        name: String,
        /// Version number, as shown by `lg versions list`.
        number: u64,
        #[command(flatten)]
        connection: Connection,
    },
    /// Remove one older version for good, or all of them. The current version
    /// stays.
    Purge {
        /// Endpoint URL.
        endpoint: String,
        /// Object name on the node.
        name: String,
        /// Version number; without it, give --all.
        #[arg(required_unless_present = "all")]
        number: Option<u64>,
        /// Remove every older version of this object.
        #[arg(long, conflicts_with = "number")]
        all: bool,
        #[command(flatten)]
        connection: Connection,
    },
}

#[derive(Args)]
pub struct Connection {
    /// Bearer authentication token. Prefer LG_TOKEN, which other users of this
    /// machine cannot see.
    #[arg(long)]
    token: Option<String>,
    /// Trust self-signed TLS certificates without validation.
    #[arg(long)]
    insecure: bool,
    /// Path to custom CA certificate PEM file.
    #[arg(long)]
    ca_cert: Option<PathBuf>,
}

impl Connection {
    fn client(self, endpoint: &str) -> Result<Client, Box<dyn std::error::Error>> {
        crate::create_client(endpoint, self.token, self.insecure, self.ca_cert.as_ref())
    }
}

/// How long ago or ahead, rounded to the largest unit that fits.
fn span(ms: u64) -> String {
    const MINUTE: u64 = 60_000;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    let (unit, name) = match ms {
        0..=7_199_999 => (MINUTE, "min"),
        7_200_000..=172_799_999 => (HOUR, "h"),
        _ => (DAY, "days"),
    };
    format!("{} {name}", (ms + unit / 2) / unit)
}

pub async fn run(command: VersionCommands) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        VersionCommands::List {
            endpoint,
            name,
            connection,
        } => {
            let client = connection.client(&endpoint)?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let mut before = None;
            loop {
                let page = client.list_versions(&name, before, None).await?;
                if before.is_none() {
                    println!(
                        "{:>8}  {:>14}  {:<14}  {:<16}  CONTENT HASH",
                        "VERSION", "BYTES", "WRITTEN", "REMOVED IN"
                    );
                }
                for version in &page.versions {
                    let expires = match version.expires_at_unix_ms {
                        None => "current".to_string(),
                        Some(at) => span(at.saturating_sub(now)),
                    };
                    println!(
                        "{:>8}  {:>14}  {:<14}  {:<16}  {}",
                        version.version,
                        version.size,
                        format!(
                            "{} ago",
                            span(now.saturating_sub(version.created_at_unix_ms))
                        ),
                        expires,
                        version.content_hash
                    );
                }
                before = page.next_before;
                if before.is_none() {
                    return Ok(());
                }
            }
        }
        VersionCommands::Restore {
            endpoint,
            name,
            number,
            connection,
        } => {
            let client = connection.client(&endpoint)?;
            let restored = client.restore_version(&name, number).await?;
            println!(
                "Version {number} of '{name}' is current again, as version {}",
                restored.version
            );
            Ok(())
        }
        VersionCommands::Purge {
            endpoint,
            name,
            number,
            all: _,
            connection,
        } => {
            let client = connection.client(&endpoint)?;
            if !client.purge_versions(&name, number).await? {
                return Err("there was no such older version".into());
            }
            println!("Removed for good.");
            Ok(())
        }
    }
}
