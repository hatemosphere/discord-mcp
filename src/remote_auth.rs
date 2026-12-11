//! QR login through Discord's Remote Auth Gateway, the same flow the desktop
//! and web login pages use: we hand Discord an RSA public key, prove we hold the
//! private half, get a fingerprint to show as `https://discord.com/ra/{fp}`,
//! and once the user confirms on their phone, trade the ticket for a token
//! encrypted to our key. <https://docs.discord.food/remote-authentication/desktop>

use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use rsa::{Oaep, RsaPrivateKey, pkcs8::EncodePublicKey, rand_core::OsRng};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wreq::ws::message::Message;

use crate::discord::Discord;

const GATEWAY: &str = "wss://remote-auth-gateway.discord.gg/?v=2";

#[derive(Debug, Clone)]
pub(crate) enum Step {
    /// The URL to encode as a QR code.
    Code(String),
    /// Someone scanned the code and is being asked to confirm on their phone.
    Scanned(String),
}

/// Runs one QR login session to completion and returns the token.
/// The gateway closes the session after ~2.5 minutes without a scan.
pub(crate) async fn login(discord: &Discord, mut on_step: impl FnMut(Step)) -> Result<String> {
    let key = tokio::task::spawn_blocking(|| RsaPrivateKey::new(&mut OsRng, 2048)).await??;
    let public_key = key.to_public_key().to_public_key_der()?;

    let mut ws = discord
        .websocket(GATEWAY)
        .await
        .context("could not reach Discord's remote auth gateway")?;

    let mut heartbeat = tokio::time::interval(Duration::from_secs(40));
    heartbeat.tick().await;
    let mut fingerprint = String::new();

    loop {
        let msg = tokio::select! {
            _ = heartbeat.tick() => {
                ws.send(text(&json!({"op": "heartbeat"}))).await?;
                continue;
            }
            msg = ws.recv() => msg,
        };
        let msg = match msg {
            Some(Ok(Message::Text(t))) => t.as_str().to_owned(),
            Some(Ok(Message::Close(frame))) => match frame.map(|f| u16::from(f.code)) {
                Some(4003) | None => bail!("the QR code expired before it was scanned"),
                Some(code) => bail!("remote auth gateway closed the session (code {code})"),
            },
            Some(Ok(_)) => continue,
            Some(Err(e)) => return Err(e).context("remote auth gateway connection failed"),
            None => bail!("remote auth gateway closed the connection"),
        };
        let msg: Value = serde_json::from_str(&msg)?;
        match msg["op"].as_str().unwrap_or_default() {
            "hello" => {
                if let Some(ms) = msg["heartbeat_interval"].as_u64() {
                    let every = Duration::from_millis(ms.max(1000));
                    heartbeat =
                        tokio::time::interval_at(tokio::time::Instant::now() + every, every);
                }
                let init = json!({"op": "init", "encoded_public_key": STANDARD.encode(public_key.as_bytes())});
                ws.send(text(&init)).await?;
            }
            "nonce_proof" => {
                let nonce = decrypt(&key, &msg["encrypted_nonce"])?;
                let proof = json!({"op": "nonce_proof", "nonce": URL_SAFE_NO_PAD.encode(nonce)});
                ws.send(text(&proof)).await?;
            }
            "pending_remote_init" => {
                fingerprint = msg["fingerprint"]
                    .as_str()
                    .context("remote auth gateway sent no fingerprint")?
                    .to_owned();
                // The QR code must point at our key, or someone else's
                // session would get the login.
                if fingerprint != URL_SAFE_NO_PAD.encode(Sha256::digest(public_key.as_bytes())) {
                    bail!("remote auth gateway sent a fingerprint for another key; try again");
                }
                on_step(Step::Code(format!("https://discord.com/ra/{fingerprint}")));
            }
            "pending_ticket" => {
                // id:discriminator:avatar:username
                let payload = decrypt(&key, &msg["encrypted_user_payload"])?;
                let payload = String::from_utf8_lossy(&payload);
                let name = payload
                    .splitn(4, ':')
                    .nth(3)
                    .unwrap_or("someone")
                    .to_owned();
                on_step(Step::Scanned(name));
            }
            "pending_login" => {
                let ticket = msg["ticket"]
                    .as_str()
                    .context("remote auth gateway sent no ticket")?;
                // The gateway's job is done; the ticket exchange is over REST.
                drop(ws.close(1000u16, "").await);
                let encrypted = discord
                    .exchange_remote_auth_ticket(&fingerprint, ticket)
                    .await?;
                let token = String::from_utf8(decrypt(&key, &Value::String(encrypted))?)?;
                return crate::token::clean(&token);
            }
            "cancel" => bail!("login was cancelled on the phone"),
            _ => {}
        }
    }
}

fn text(payload: &Value) -> Message {
    Message::text(payload.to_string())
}

fn decrypt(key: &RsaPrivateKey, b64: &Value) -> Result<Vec<u8>> {
    let data = STANDARD.decode(b64.as_str().context("missing encrypted field")?)?;
    key.decrypt(Oaep::new::<Sha256>(), &data)
        .context("could not decrypt remote auth payload")
}
