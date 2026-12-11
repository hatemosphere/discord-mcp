//! The Discord token lives in the OS credential store (macOS Keychain, Windows
//! Credential Manager, Secret Service on Linux). `DISCORD_TOKEN` overrides it,
//! for CI or hosts without a keyring.

use anyhow::{Context, Result, bail};
use keyring::{Entry, Error};

/// Overrides the stored token when set.
pub(crate) const ENV_VAR: &str = "DISCORD_TOKEN";
const SERVICE: &str = "discord-mcp";
const ACCOUNT: &str = "token";

fn entry() -> Result<Entry> {
    Entry::new(SERVICE, ACCOUNT).context("could not open the OS credential store")
}

pub(crate) fn load() -> Result<Option<String>> {
    if let Ok(token) = std::env::var(ENV_VAR)
        && !token.trim().is_empty()
    {
        return clean(&token).map(Some);
    }
    match entry()?.get_password() {
        Ok(token) => Ok(Some(token)),
        Err(Error::NoEntry) => Ok(None),
        Err(e) => Err(e).context("could not read the token from the OS credential store"),
    }
}

pub(crate) fn store(token: &str) -> Result<()> {
    entry()?
        .set_password(token)
        .context("could not save the token to the OS credential store")
}

pub(crate) fn delete() -> Result<()> {
    match entry()?.delete_credential() {
        Ok(()) | Err(Error::NoEntry) => Ok(()),
        Err(e) => Err(e).context("could not remove the token from the OS credential store"),
    }
}

/// Accepts a token as copied from browser devtools, with or without quotes.
pub(crate) fn clean(token: &str) -> Result<String> {
    let token = token.trim().trim_matches(['"', '\'']).trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        bail!("that doesn't look like a Discord token");
    }
    Ok(token.to_owned())
}
