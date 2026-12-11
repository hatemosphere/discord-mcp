//! MCP server for a personal Discord account. See the README.

mod browser;
mod discord;
mod gateway;
mod json;
mod live;
mod login;
mod remote_auth;
mod server;
mod snowflake;
mod token;

use std::{
    io::{BufRead, IsTerminal},
    sync::Arc,
};

use anyhow::{Result, bail};
use rmcp::{ServiceExt, transport::stdio};
use tracing_subscriber::EnvFilter;

use crate::{discord::Discord, server::DiscordServer};

const USAGE: &str = "discord-mcp - MCP server for your Discord account

Usage:
  discord-mcp                 Run the MCP server on stdio
  discord-mcp login           Log in by scanning a QR code with the Discord mobile app
  discord-mcp login --token   Log in with a token read from stdin
  discord-mcp logout          Remove the stored token
  discord-mcp status          Show who is logged in

The token is kept in the OS keychain. DISCORD_TOKEN overrides it.
Logs go to stderr; set RUST_LOG (e.g. discord_mcp=info) for more.";

#[tokio::main]
#[expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "the CLI commands report to the terminal"
)]
async fn main() -> Result<()> {
    // stdout carries MCP JSON-RPC, so logs must go to stderr.
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let discord = Arc::new(Discord::new(token::load()?)?);

    match args.as_slice() {
        [] => {
            gateway::spawn(Arc::clone(&discord));
            DiscordServer::new(discord)
                .serve(stdio())
                .await?
                .waiting()
                .await?;
        }
        ["login"] => {
            let username = login::terminal(&discord).await?;
            println!("Logged in as {username}.");
        }
        ["login", "--token"] => {
            eprintln!("Paste the token and press Enter:");
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line)?;
            let username = login::finish(&discord, token::clean(&line)?).await?;
            println!("Logged in as {username}.");
        }
        ["logout"] => {
            token::delete()?;
            println!("Token removed.");
        }
        ["status"] => match discord.whoami().await {
            Ok(user) => println!("Logged in as {} (id {}).", user.username, user.id),
            Err(e) => println!("Not logged in: {e}"),
        },
        ["-h" | "--help" | "help"] => println!("{USAGE}"),
        _ => bail!("unknown arguments\n\n{USAGE}"),
    }
    Ok(())
}
