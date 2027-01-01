//! `lg token`: credentials, on a stopped node's data directory or on a running
//! node through its API.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use lg_core::durability::PlatformDurability;
use lg_core::engine::{Engine, EngineConfig};
use lg_daemon::auth::{self, TokenInfo, TokenKind, TokenStore};
use lg_sdk::Client;

type Outcome<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub enum TokenCommands {
    /// Mint a new bearer token. Its secret is shown once; the node keeps only
    /// its hash.
    Mint {
        /// URL of a running node, or the data directory of a stopped one.
        target: String,
        /// Human-readable label for this token.
        label: String,
        /// Act for this account only, instead of for the whole node.
        #[arg(long, conflicts_with_all = ["replication", "replication_push"])]
        user: Option<String>,
        /// Mint a credential accepted only by replication control-plane routes.
        #[arg(long)]
        replication: bool,
        /// Mint a credential a synchronous-replication primary uses to push
        /// history into this node (started with --accept-sync-replication).
        #[arg(long, conflicts_with = "replication")]
        replication_push: bool,
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// List tokens, without their secrets.
    List {
        /// URL of a running node, or the data directory of a stopped one.
        target: String,
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// Revoke a token. On a running node it stops working at once.
    Revoke {
        /// URL of a running node, or the data directory of a stopped one.
        target: String,
        /// The token's label, or its id as shown by `lg token list`.
        token_name: String,
        #[command(flatten)]
        remote: RemoteArgs,
    },
}

/// How to reach and authenticate to a running node.
#[derive(Args)]
pub struct RemoteArgs {
    /// Administrator bearer token. Prefer LG_TOKEN, which other users of this
    /// machine cannot see.
    #[arg(long)]
    token: Option<String>,
    /// Sign in as this administrator instead of using a token.
    #[arg(long, requires = "admin_password_stdin", conflicts_with = "token")]
    admin_username: Option<String>,
    /// Read that administrator's password from stdin.
    #[arg(long, requires = "admin_username")]
    admin_password_stdin: bool,
    /// Trust self-signed TLS certificates without validation, and send the
    /// administrator's password without encryption if the address is http://.
    #[arg(long)]
    insecure: bool,
    /// Path to custom CA certificate PEM file.
    #[arg(long)]
    ca_cert: Option<PathBuf>,
}

/// A node whose credentials can be changed.
enum Node {
    Running {
        client: Client,
        signed_in: bool,
    },
    /// Holding the engine holds the data directory's lock.
    Stopped(Box<lg_daemon::DaemonEngine>),
}

impl Node {
    async fn open(target: &str, remote: RemoteArgs) -> Outcome<Self> {
        if !target.contains("://") {
            let (engine, _) = Engine::open(
                Path::new(target),
                PlatformDurability,
                EngineConfig::default(),
            )?;
            return Ok(Node::Stopped(Box::new(engine)));
        }
        let client = crate::create_client(
            target,
            remote.token,
            remote.insecure,
            remote.ca_cert.as_ref(),
        )?;
        // A token can be revoked. A password is often used elsewhere too.
        if remote.admin_username.is_some() && client.is_exposed() && !remote.insecure {
            return Err(format!(
                "{} is reached without encryption, so others in the network could read the \
                 administrator's password. Use an https:// address, or run this on the node \
                 itself. In a network you trust, --insecure sends it anyway",
                client.endpoint()
            )
            .into());
        }
        Ok(match remote.admin_username {
            Some(username) => Node::Running {
                client: client
                    .sign_in(&username, &crate::read_stdin_password()?)
                    .await?,
                signed_in: true,
            },
            None => Node::Running {
                client,
                signed_in: false,
            },
        })
    }

    async fn tokens(&self) -> Outcome<Vec<TokenInfo>> {
        Ok(match self {
            Node::Running { client, .. } => client
                .list_tokens()
                .await?
                .into_iter()
                .map(from_sdk)
                .collect(),
            Node::Stopped(engine) => TokenStore::load(engine)?.token_infos(),
        })
    }

    async fn close(self) {
        if let Node::Running {
            client,
            signed_in: true,
        } = self
        {
            // It expires by itself; failing to end it early is not worth
            // failing a command that did its work.
            let _ = client.sign_out().await;
        }
    }
}

fn to_sdk(kind: TokenKind) -> lg_sdk::TokenKind {
    match kind {
        TokenKind::Account => lg_sdk::TokenKind::Account,
        TokenKind::Node => lg_sdk::TokenKind::Node,
        TokenKind::Replication => lg_sdk::TokenKind::Replication,
        TokenKind::ReplicationPush => lg_sdk::TokenKind::ReplicationPush,
    }
}

fn from_sdk(info: lg_sdk::TokenInfo) -> TokenInfo {
    TokenInfo {
        id: info.id,
        kind: match info.kind {
            lg_sdk::TokenKind::Account => TokenKind::Account,
            lg_sdk::TokenKind::Node => TokenKind::Node,
            lg_sdk::TokenKind::Replication => TokenKind::Replication,
            lg_sdk::TokenKind::ReplicationPush => TokenKind::ReplicationPush,
        },
        label: info.label,
        username: info.username,
        scopes: info.scopes,
        enabled: info.enabled,
    }
}

pub async fn run(command: TokenCommands) -> Outcome {
    match command {
        TokenCommands::Mint {
            target,
            label,
            user,
            replication,
            replication_push,
            remote,
        } => {
            let kind = match (&user, replication, replication_push) {
                (Some(_), _, _) => TokenKind::Account,
                (None, true, _) => TokenKind::Replication,
                (None, _, true) => TokenKind::ReplicationPush,
                (None, false, false) => TokenKind::Node,
            };
            let mut node = Node::open(&target, remote).await?;
            let minted: Outcome<(TokenInfo, String)> = match &mut node {
                Node::Running { client, .. } => client
                    .mint_token(to_sdk(kind), &label, user.as_deref())
                    .await
                    .map(|minted| (from_sdk(minted.info), minted.token))
                    .map_err(Into::into),
                Node::Stopped(engine) => {
                    auth::mint_token(engine, kind, &label, user.as_deref(), None)
                        .map_err(Into::into)
                }
            };
            node.close().await;
            let (info, secret): (TokenInfo, String) =
                minted.map_err(|error: Box<dyn std::error::Error>| error)?;
            println!("Token minted successfully!");
            println!("Label:  {}", info.label);
            println!("Id:     {}", info.id);
            println!("Token:  {secret}");
            println!(
                "\nStore this token securely; only its cryptographic hash is saved in the journal."
            );
            Ok(())
        }
        TokenCommands::List { target, remote } => {
            let node = Node::open(&target, remote).await?;
            let tokens = node.tokens().await;
            node.close().await;
            let (active, revoked): (Vec<_>, Vec<_>) =
                tokens?.into_iter().partition(|token| token.enabled);
            println!("Active tokens ({}):", active.len());
            for token in &active {
                let holder = match token.kind {
                    TokenKind::Account => token.username.as_deref().unwrap_or("?"),
                    TokenKind::Node => "(node administrator)",
                    TokenKind::Replication => "(replication)",
                    TokenKind::ReplicationPush => "(replication push)",
                };
                println!("  {:<24}  {:<22}  {}", token.label, holder, token.id);
            }
            if !revoked.is_empty() {
                println!("Revoked or disabled: {}", revoked.len());
            }
            Ok(())
        }
        TokenCommands::Revoke {
            target,
            token_name,
            remote,
        } => {
            let mut node = Node::open(&target, remote).await?;
            let result = revoke(&mut node, &token_name).await;
            node.close().await;
            println!("Token revoked: {}", result?);
            Ok(())
        }
    }
}

async fn revoke(node: &mut Node, name: &str) -> Outcome<String> {
    let tokens = node.tokens().await?;
    let token = auth::find_token(&tokens, name)?;
    match node {
        Node::Running { client, .. } => {
            if !client.revoke_token(&token.id).await? {
                return Err(format!("token not found: {name}").into());
            }
        }
        Node::Stopped(engine) => auth::revoke_token(engine, &token.id, None)?,
    }
    Ok(token.id.clone())
}
