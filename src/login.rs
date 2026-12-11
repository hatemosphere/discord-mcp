//! Login flows: the terminal one (`discord-mcp login`) and the in-MCP one,
//! which serves the QR code on a loopback page so the MCP client can send the
//! user there via URL elicitation. The token never passes through the page or
//! the MCP client; it is decrypted here and goes straight to the keyring.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result};
use qrcode::{QrCode, render::svg, render::unicode};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::watch,
};

use crate::{discord::Discord, remote_auth, token};

/// Validates the token, persists it, and makes it live. Returns the username.
pub(crate) async fn finish(discord: &Discord, token: String) -> Result<String> {
    let user = discord
        .whoami_with(&token)
        .await
        .context("Discord rejected the new token")?;
    if let Err(e) = token::store(&token) {
        tracing::warn!("{e:#}; the login will only last until the server exits");
    }
    discord.set_token(Some(token));
    Ok(user.username)
}

#[expect(clippy::print_stderr, reason = "the CLI login prints its QR code")]
pub(crate) async fn terminal(discord: &Discord) -> Result<String> {
    let token = remote_auth::login(discord, |step| match step {
        remote_auth::Step::Code(link) => {
            let qr = QrCode::new(&link).expect("short URL fits in a QR code");
            let img = qr
                .render::<unicode::Dense1x2>()
                .dark_color(unicode::Dense1x2::Light)
                .light_color(unicode::Dense1x2::Dark)
                .build();
            eprintln!(
                "{img}\nScan with the Discord mobile app (Settings -> Scan QR Code).\nCode expires in ~2 minutes."
            );
        }
        remote_auth::Step::Scanned(name) => {
            eprintln!("Scanned by {name}. Confirm on your phone...");
        }
    })
    .await?;
    finish(discord, token).await
}

#[derive(Clone, Debug)]
pub(crate) enum Status {
    Starting,
    Code(String),
    Scanned(String),
    Done(String),
    Failed(String),
}

impl Status {
    pub(crate) const fn is_final(&self) -> bool {
        matches!(self, Self::Done(_) | Self::Failed(_))
    }
}

pub(crate) struct Session {
    pub url: String,
    status: watch::Receiver<Status>,
}

impl Session {
    pub(crate) async fn start(discord: Arc<Discord>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/", listener.local_addr()?);
        let (tx, rx) = watch::channel(Status::Starting);

        tokio::spawn(async move {
            let result = remote_auth::login(&discord, |step| {
                tx.send_replace(match step {
                    remote_auth::Step::Code(link) => Status::Code(link),
                    remote_auth::Step::Scanned(name) => Status::Scanned(name),
                });
            })
            .await;
            let status = match result {
                Ok(token) => match finish(&discord, token).await {
                    Ok(name) => Status::Done(name),
                    Err(e) => Status::Failed(format!("{e:#}")),
                },
                Err(e) => Status::Failed(format!("{e:#}")),
            };
            tx.send_replace(status);
        });
        tokio::spawn(serve_page(listener, rx.clone()));
        Ok(Self { url, status: rx })
    }

    pub(crate) fn status(&self) -> Status {
        self.status.borrow().clone()
    }

    /// Waits until the login succeeds or fails, or `timeout` passes.
    pub(crate) async fn wait(&self, timeout: Duration) -> Status {
        let mut rx = self.status.clone();
        // On timeout the caller gets the current status instead.
        drop(tokio::time::timeout(timeout, rx.wait_for(Status::is_final)).await);
        self.status()
    }
}

/// Serves the status page until the session ends, plus a minute so the
/// browser can show the outcome.
async fn serve_page(listener: TcpListener, status: watch::Receiver<Status>) {
    let mut done = status.clone();
    let shutdown = async {
        // An error means the login task is gone, which also ends the session.
        drop(done.wait_for(Status::is_final).await);
        tokio::time::sleep(Duration::from_secs(60)).await;
    };
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            () = &mut shutdown => return,
            conn = listener.accept() => {
                let Ok((mut sock, _)) = conn else { continue };
                let body = page(&status.borrow());
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    // A browser's GET; its content doesn't matter.
                    drop(sock.read(&mut buf).await);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    drop(sock.write_all(resp.as_bytes()).await);
                });
            }
        }
    }
}

fn page(status: &Status) -> String {
    let (body, refresh) = match status {
        Status::Starting => ("<p>Connecting to Discord...</p>".to_owned(), true),
        Status::Code(link) => {
            let svg = QrCode::new(link)
                .expect("short URL fits in a QR code")
                .render::<svg::Color<'_>>()
                .min_dimensions(280, 280)
                .build();
            (
                format!(
                    "{svg}<p>Open the Discord mobile app -> Settings -> <b>Scan QR Code</b>.</p><p class=dim>The code expires in about 2 minutes.</p>"
                ),
                true,
            )
        }
        Status::Scanned(name) => (
            format!(
                "<p>Scanned by <b>{}</b>. Confirm the login on your phone.</p>",
                html_escape(name)
            ),
            true,
        ),
        Status::Done(name) => (
            format!(
                "<p>Logged in as <b>{}</b>. You can close this tab.</p>",
                html_escape(name)
            ),
            false,
        ),
        Status::Failed(err) => (
            format!(
                "<p>Login failed: {}</p><p class=dim>Run discord_login again for a new code.</p>",
                html_escape(err)
            ),
            false,
        ),
    };
    let refresh = if refresh {
        r#"<meta http-equiv="refresh" content="2">"#
    } else {
        ""
    };
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">{refresh}<title>Discord MCP login</title>
<style>body{{font:16px system-ui,sans-serif;display:flex;flex-direction:column;align-items:center;justify-content:center;min-height:90vh;margin:0 16px;background:#fff;color:#111;text-align:center}}svg{{padding:8px;background:#fff}}.dim{{color:#666}}</style>
</head><body><h2>Sign in to Discord MCP</h2>{body}</body></html>"#
    )
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
