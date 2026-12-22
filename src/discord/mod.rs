//! Discord REST client for a user account. Every request looks like the web
//! app's (see [`crate::browser`]); responses become [`model`] types.

mod model;

use std::{fmt::Write, time::Duration};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::sync::{OnceCell, watch};
use wreq::{
    Method, StatusCode,
    header::{HeaderMap, HeaderValue, RETRY_AFTER},
};

pub(crate) use self::model::{Channel, Dm, Guild, Message, Post, SearchResult, Thread, User};
use crate::{
    browser::{self, Identity},
    json::ValueExt,
    live::Live,
    snowflake, token,
};

const API: &str = "https://discord.com/api/v9";
const APP_REFERER: &str = "https://discord.com/channels/@me";
const LOGIN_REFERER: &str = "https://discord.com/login";
/// Longest rate-limit wait worth sitting through inside a tool call.
const MAX_RETRY_WAIT_SECS: f64 = 15.0;
const MAX_ATTEMPTS: u32 = 4;
/// Threads per page, as the web app loads them.
pub(crate) const THREADS_PER_PAGE: usize = 25;
/// JSON error code for sending a message where messages can't go.
const NOT_A_TEXT_CHANNEL: u64 = 50008;
/// Channel types that only hold posts (threads), not messages.
const FORUM: u64 = 15;
const MEDIA: u64 = 16;
/// Channel flag: a post needs at least one tag.
const REQUIRE_TAG: u64 = 1 << 4;
/// The web app's fallback when a forum sets no default.
const DEFAULT_AUTO_ARCHIVE_MINUTES: u64 = 4320;
/// Server errors Discord says to retry with a backoff.
const RETRIED_SERVER_ERRORS: [u16; 7] = [502, 503, 504, 507, 522, 523, 524];

#[derive(Debug, thiserror::Error)]
pub(crate) enum AuthError {
    #[error("not logged in to Discord")]
    NotLoggedIn,
    /// Expired, revoked, or invalidated by a password change.
    #[error("Discord rejected the token")]
    Rejected,
}

/// A request Discord refused, with its JSON error code if it gave one.
#[derive(Debug, thiserror::Error)]
#[error("{text}")]
pub(crate) struct ApiError {
    code: Option<u64>,
    text: String,
}

/// Whether `error` means the user has to log in (again).
pub(crate) fn is_auth_error(error: &anyhow::Error) -> bool {
    error.is::<AuthError>()
}

/// Query string parameters; `None` values are left out.
#[derive(Default)]
pub(crate) struct Query(Vec<(&'static str, String)>);

impl Query {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[must_use]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "lets callers pass literals and owned strings alike"
    )]
    pub(crate) fn set(mut self, key: &'static str, value: impl ToString) -> Self {
        self.0.push((key, value.to_string()));
        self
    }

    #[must_use]
    pub(crate) fn set_opt(self, key: &'static str, value: Option<impl ToString>) -> Self {
        match value {
            Some(value) => self.set(key, value),
            None => self,
        }
    }
}

pub(crate) struct Discord {
    http: wreq::Client,
    token: watch::Sender<Option<String>>,
    /// Whether the gateway should be connected: set by any API call,
    /// cleared by `discord_disconnect`.
    online: watch::Sender<bool>,
    identity: OnceCell<Identity>,
    pub live: Live,
}

impl Discord {
    pub(crate) fn new(token: Option<String>) -> Result<Self> {
        Ok(Self {
            http: browser::client()?,
            token: watch::Sender::new(token),
            online: watch::Sender::new(false),
            identity: OnceCell::new(),
            live: Live::new(),
        })
    }

    // ---- session state ----

    pub(crate) fn set_token(&self, token: Option<String>) {
        self.token.send_replace(token);
    }

    pub(crate) fn has_token(&self) -> bool {
        self.token.borrow().is_some()
    }

    pub(crate) fn subscribe_token(&self) -> watch::Receiver<Option<String>> {
        self.token.subscribe()
    }

    /// Drops a token Discord rejected, unless it was already replaced, so the
    /// next tool call asks the user to log in again.
    pub(crate) fn forget_token(&self, rejected: &str) {
        let forgot = self.token.send_if_modified(|current| {
            let is_rejected = current.as_deref() == Some(rejected);
            if is_rejected {
                *current = None;
            }
            is_rejected
        });
        // A DISCORD_TOKEN override says nothing about the stored login.
        if forgot
            && std::env::var_os(token::ENV_VAR).is_none()
            && let Err(e) = token::delete()
        {
            tracing::warn!("{e:#}");
        }
    }

    pub(crate) fn set_online(&self, online: bool) {
        self.online
            .send_if_modified(|current| std::mem::replace(current, online) != online);
    }

    pub(crate) fn subscribe_online(&self) -> watch::Receiver<bool> {
        self.online.subscribe()
    }

    // ---- transport ----

    /// The first request loads discord.com/login like a browser tab would, to
    /// learn the current client build number and pick up cookies.
    async fn identity(&self) -> &Identity {
        self.identity
            .get_or_init(|| async { Identity::new(browser::fetch_build_number(&self.http).await) })
            .await
    }

    pub(crate) async fn gateway_properties(&self) -> &Value {
        self.identity().await.gateway_properties()
    }

    pub(crate) async fn time_spent_session(&self) -> &Value {
        self.identity().await.time_spent_session()
    }

    /// Opens a websocket the way Chrome does from the web app.
    pub(crate) async fn websocket(&self, url: &str) -> Result<wreq::ws::WebSocket> {
        self.identity().await;
        let (headers, order) = browser::websocket_headers();
        let response = self
            .http
            .websocket(url)
            .default_headers(false)
            .headers(headers)
            .orig_headers(order)
            .send()
            .await?;
        // We offer permessage-deflate like Chrome does, but can't decode it.
        if response.headers().contains_key("sec-websocket-extensions") {
            bail!("{url} accepted permessage-deflate, which this client can't decode");
        }
        Ok(response.into_websocket().await?)
    }

    /// An authenticated API call. Marks the session as in use, which keeps
    /// the gateway connected.
    async fn call(
        &self,
        method: Method,
        path: &str,
        query: &Query,
        body: Option<&Value>,
    ) -> Result<Value> {
        let token = self.token.borrow().clone().ok_or(AuthError::NotLoggedIn)?;
        self.set_online(true);
        let headers = self.identity().await.api_headers(Some(&token), APP_REFERER);
        let result = self.send(method, path, query, body, headers).await;
        if matches!(
            result.as_ref().map_err(|e| e.downcast_ref()),
            Err(Some(AuthError::Rejected))
        ) {
            self.forget_token(&token);
        }
        result
    }

    /// Sends a request, retrying rate limits (429), resources still being
    /// prepared such as a search index (202), and transient server errors.
    async fn send(
        &self,
        method: Method,
        path: &str,
        query: &Query,
        body: Option<&Value>,
        headers: HeaderMap,
    ) -> Result<Value> {
        let mut not_ready = 0;
        let mut server_errors = 0;
        for _ in 0..MAX_ATTEMPTS {
            let mut params = query.0.clone();
            if not_ready > 0 {
                params.push(("attempts", not_ready.to_string()));
            }
            let mut request = self
                .http
                .request(method.clone(), format!("{API}{path}"))
                .default_headers(false)
                .headers(headers.clone())
                .query(&params);
            if let Some(body) = body {
                request = request.json(body);
            }
            let response = request.send().await?;
            let status = response.status();
            let retry_after_header = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok()?.parse::<f64>().ok());
            let bytes = response.bytes().await?;
            let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);

            let wait = match status {
                StatusCode::UNAUTHORIZED => return Err(AuthError::Rejected.into()),
                // Error codes 11xxxx: not available yet, retry_after 0 or
                // missing means about 5s.
                StatusCode::ACCEPTED
                    if value["code"]
                        .as_u64()
                        .is_some_and(|c| (110_000..120_000).contains(&c)) =>
                {
                    not_ready += 1;
                    value["retry_after"]
                        .as_f64()
                        .filter(|&s| s > 0.0)
                        .unwrap_or(5.0)
                }
                status if status.is_success() => return Ok(value),
                // Cloudflare's 429s are HTML with only the header; without
                // either, retrying is unwelcome.
                StatusCode::TOO_MANY_REQUESTS => {
                    match value["retry_after"].as_f64().or(retry_after_header) {
                        Some(wait) => wait,
                        None => bail!("Discord blocked requests to {path} (HTTP 429)"),
                    }
                }
                status if RETRIED_SERVER_ERRORS.contains(&status.as_u16()) => {
                    server_errors += 1;
                    f64::from(1 + 2 * server_errors)
                }
                status => return Err(api_error(status, path, &value, &bytes).into()),
            };
            if wait > MAX_RETRY_WAIT_SECS {
                bail!("Discord asks to wait {wait:.0}s before retrying {path}");
            }
            tokio::time::sleep(Duration::from_secs_f64(wait.max(0.5))).await;
        }
        bail!("Discord didn't complete {path} after {MAX_ATTEMPTS} tries; try again later")
    }

    // ---- login ----

    pub(crate) async fn exchange_remote_auth_ticket(
        &self,
        fingerprint: &str,
        ticket: &str,
    ) -> Result<String> {
        let mut headers = self.identity().await.api_headers(None, LOGIN_REFERER);
        headers.insert("x-fingerprint", HeaderValue::from_str(fingerprint)?);
        let body = json!({ "ticket": ticket });
        let response = self
            .send(
                Method::POST,
                "/users/@me/remote-auth/login",
                &Query::new(),
                Some(&body),
                headers,
            )
            .await?;
        response["encrypted_token"]
            .opt_string()
            .context("Discord returned no token for the login ticket")
    }

    /// Checks a token without storing it.
    pub(crate) async fn whoami_with(&self, token: &str) -> Result<User> {
        let headers = self.identity().await.api_headers(Some(token), APP_REFERER);
        let user = self
            .send(Method::GET, "/users/@me", &Query::new(), None, headers)
            .await?;
        Ok(User::from(&user))
    }

    // ---- reading ----

    pub(crate) async fn whoami(&self) -> Result<User> {
        let user = self.get("/users/@me", &Query::new()).await?;
        Ok(User::from(&user))
    }

    pub(crate) async fn guilds(&self) -> Result<Vec<Guild>> {
        let guilds = self.get("/users/@me/guilds", &Query::new()).await?;
        Ok(guilds.items().map(Guild::from).collect())
    }

    /// See [`model::sidebar_order`].
    pub(crate) async fn channels(
        &self,
        guild_id: &str,
        query: Option<&str>,
    ) -> Result<Vec<Channel>> {
        let channels = self
            .get(&format!("/guilds/{guild_id}/channels"), &Query::new())
            .await?;
        Ok(model::sidebar_order(
            channels.as_array().map_or_default(Vec::as_slice),
            query,
        ))
    }

    /// DMs and group DMs, most recently active first.
    pub(crate) async fn dms(&self, limit: usize) -> Result<Vec<Dm>> {
        let channels = self.get("/users/@me/channels", &Query::new()).await?;
        let mut channels: Vec<&Value> = channels.items().collect();
        channels.sort_by_key(|c| std::cmp::Reverse(c["last_message_id"].snowflake()));
        Ok(channels.into_iter().take(limit).map(Dm::from).collect())
    }

    /// Messages oldest first (Discord returns newest first).
    pub(crate) async fn messages(&self, channel_id: &str, query: &Query) -> Result<Vec<Message>> {
        let messages = self
            .get(&format!("/channels/{channel_id}/messages"), query)
            .await?;
        Ok(messages.items().rev().map(Message::from).collect())
    }

    /// Searches a guild, or a single DM/channel when `guild_id` is `None`.
    pub(crate) async fn search(
        &self,
        guild_id: Option<&str>,
        channel_id: Option<&str>,
        query: &Query,
    ) -> Result<SearchResult> {
        let path = match (guild_id, channel_id) {
            (Some(guild), _) => format!("/guilds/{guild}/messages/search"),
            (None, Some(channel)) => format!("/channels/{channel}/messages/search"),
            (None, None) => bail!("search needs guild_id or channel_id"),
        };
        let result = self.get(&path, query).await?;
        // Each hit is an array whose first element is the matching message.
        let messages = result["messages"]
            .items()
            .map(|hit| hit.get(0).unwrap_or(hit))
            .map(Message::from)
            .collect();
        Ok(SearchResult {
            total_results: result["total_results"].as_u64().unwrap_or(0),
            messages,
        })
    }

    /// The guild of a channel, or `None` for a DM.
    pub(crate) async fn guild_of(&self, channel_id: &str) -> Result<Option<String>> {
        if let Some(guild_id) = self.live.guild_of(channel_id) {
            return Ok(Some(guild_id));
        }
        let channel = self
            .get(&format!("/channels/{channel_id}"), &Query::new())
            .await?;
        Ok(channel["guild_id"].opt_string())
    }

    pub(crate) async fn pins(&self, channel_id: &str) -> Result<Vec<Message>> {
        let pins = self
            .get(
                &format!("/channels/{channel_id}/messages/pins"),
                &Query::new().set("limit", 50),
            )
            .await?;
        Ok(pins["items"]
            .items()
            .map(|pin| Message::from(&pin["message"]))
            .collect())
    }

    /// Messages that mentioned the user in the last 7 days, newest first.
    pub(crate) async fn recent_mentions(&self, query: &Query) -> Result<Vec<Message>> {
        let messages = self.get("/users/@me/mentions", query).await?;
        Ok(messages.items().map(Message::from).collect())
    }

    /// Threads or forum posts of a channel.
    /// Active threads of a server channel from the gateway, which has them
    /// as soon as they're created, with forum posts' first messages. Needs
    /// the gateway connected.
    pub(crate) async fn active_threads(&self, channel_id: &str) -> Result<Vec<Thread>> {
        let guild_id = self
            .guild_of(channel_id)
            .await?
            .context("only server channels have threads")?;
        self.live
            .sync_threads(&guild_id, Duration::from_secs(10))
            .await?;
        let mut threads = self.live.active_threads(channel_id);
        threads.truncate(THREADS_PER_PAGE);
        let mut first_messages = Vec::new();
        if self.live.is_thread_only(channel_id) {
            // The web app asks for 10 posts at a time.
            for batch in threads.chunks(10) {
                let ids: Vec<&str> = batch.iter().filter_map(|t| t["id"].as_str()).collect();
                let posts = self
                    .call(
                        Method::POST,
                        &format!("/channels/{channel_id}/post-data"),
                        &Query::new(),
                        Some(&json!({ "thread_ids": ids })),
                    )
                    .await?;
                let posts = posts["threads"].as_object().into_iter().flatten();
                first_messages.extend(posts.map(|(_, post)| post["first_message"].clone()));
            }
        }
        let first_messages = Value::Array(first_messages);
        Ok(threads
            .iter()
            .map(|thread| Thread::new(thread, &first_messages))
            .collect())
    }

    pub(crate) async fn threads(&self, channel_id: &str, query: &Query) -> Result<Vec<Thread>> {
        let result = self
            .get(&format!("/channels/{channel_id}/threads/search"), query)
            .await?;
        Ok(result["threads"]
            .items()
            .map(|thread| Thread::new(thread, &result["first_messages"]))
            .collect())
    }

    async fn get(&self, path: &str, query: &Query) -> Result<Value> {
        self.call(Method::GET, path, query, None).await
    }

    // ---- writing ----

    pub(crate) async fn send_message(
        &self,
        channel_id: &str,
        content: &str,
        reply_to: Option<&str>,
        files: &[String],
    ) -> Result<Message> {
        let mut body = json!({
            "content": content, "nonce": snowflake::now().to_string(), "tts": false, "flags": 0,
        });
        if let Some(message_id) = reply_to {
            body["message_reference"] =
                json!({ "message_id": message_id, "channel_id": channel_id });
        }
        if !files.is_empty() {
            body["attachments"] = Value::Array(self.upload(channel_id, files).await?);
        }
        let message = self
            .call(
                Method::POST,
                &format!("/channels/{channel_id}/messages"),
                &Query::new(),
                Some(&body),
            )
            .await
            .map_err(|e| {
                let code = e.downcast_ref::<ApiError>().and_then(|e| e.code);
                if code == Some(NOT_A_TEXT_CHANNEL) {
                    e.context("this channel takes no messages; in a forum or media channel, start a post with discord_create_post")
                } else {
                    e
                }
            })?;
        let message = Message::from(&message);
        self.live.follow(channel_id, &message.id);
        if let Some(guild_id) = self.live.guild_of(channel_id) {
            self.live.subscribe(&guild_id);
        }
        Ok(message)
    }

    /// Starts a post in a forum or media channel as the web app's composer
    /// does: a thread whose first message is the post.
    pub(crate) async fn create_post(
        &self,
        channel_id: &str,
        title: &str,
        content: &str,
        tags: &[String],
        files: &[String],
    ) -> Result<Post> {
        let channel = self
            .get(&format!("/channels/{channel_id}"), &Query::new())
            .await?;
        let name = channel["name"].string();
        if !matches!(channel["type"].as_u64(), Some(FORUM | MEDIA)) {
            bail!("#{name} is not a forum or media channel; use discord_send_message there");
        }
        let available = &channel["available_tags"];
        let tag_list = || {
            let names: Vec<_> = available.items().map(|t| t["name"].string()).collect();
            if names.is_empty() {
                "it has no tags".to_owned()
            } else {
                format!("its tags: {}", names.join(", "))
            }
        };
        let mut applied = Vec::with_capacity(tags.len());
        for tag in tags {
            let wanted = tag.to_lowercase();
            let found = available.items().find(|t| {
                t["id"].as_str() == Some(tag) || t["name"].string().to_lowercase() == wanted
            });
            match found {
                Some(found) => applied.push(found),
                None => bail!("#{name} has no tag {tag:?}; {}", tag_list()),
            }
        }
        if applied.is_empty() && channel["flags"].as_u64().unwrap_or(0) & REQUIRE_TAG != 0 {
            bail!("#{name} requires at least one tag; {}", tag_list());
        }

        let mut message = json!({ "content": content });
        if !files.is_empty() {
            message["attachments"] = Value::Array(self.upload(channel_id, files).await?);
        }
        let body = json!({
            "name": title,
            "auto_archive_duration": channel["default_auto_archive_duration"]
                .as_u64()
                .unwrap_or(DEFAULT_AUTO_ARCHIVE_MINUTES),
            "applied_tags": applied.iter().map(|t| &t["id"]).collect::<Vec<_>>(),
            "message": message,
        });
        let thread = self
            .call(
                Method::POST,
                &format!("/channels/{channel_id}/threads"),
                &Query::new().set("use_nested_fields", true),
                Some(&body),
            )
            .await?;
        self.live.follow_post(&thread["id"].string());
        if let Some(guild_id) = channel["guild_id"].as_str() {
            self.live.subscribe(guild_id);
        }
        Ok(Post {
            id: thread["id"].string(),
            title: thread["name"].string(),
            tags: applied.iter().map(|t| t["name"].string()).collect(),
            message: Message::from(&thread["message"]),
        })
    }

    /// Uploads files like the web app: get upload URLs from Discord, PUT each
    /// file to cloud storage, and return the references a message sends.
    async fn upload(&self, channel_id: &str, paths: &[String]) -> Result<Vec<Value>> {
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            let bytes = tokio::fs::read(path)
                .await
                .with_context(|| format!("could not read {path}"))?;
            let name = std::path::Path::new(path)
                .file_name()
                .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
            files.push((name, bytes));
        }
        let headers = self.identity().await.upload_headers();
        let mut attachments = Vec::with_capacity(files.len());
        for (i, (name, bytes)) in files.into_iter().enumerate() {
            // The web app asks for one upload URL per file.
            let request = json!({ "id": (i + 1).to_string(), "filename": name, "file_size": bytes.len(), "is_clip": false });
            let slots = self
                .call(
                    Method::POST,
                    &format!("/channels/{channel_id}/attachments"),
                    &Query::new(),
                    Some(&json!({ "files": [request] })),
                )
                .await?;
            let slot = &slots["attachments"][0];
            let url = slot["upload_url"]
                .as_str()
                .context("Discord gave no upload URL")?;
            self.http
                .put(url)
                .default_headers(false)
                .headers(headers.clone())
                .body(bytes)
                .send()
                .await?
                .error_for_status()
                .with_context(|| format!("uploading {name} failed"))?;
            attachments.push(json!({
                "id": i.to_string(), "filename": name, "uploaded_filename": slot["upload_filename"],
            }));
        }
        Ok(attachments)
    }

    pub(crate) async fn edit_message(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
    ) -> Result<Message> {
        let message = self
            .call(
                Method::PATCH,
                &format!("/channels/{channel_id}/messages/{message_id}"),
                &Query::new(),
                Some(&json!({ "content": content })),
            )
            .await?;
        Ok(Message::from(&message))
    }

    pub(crate) async fn delete_message(&self, channel_id: &str, message_id: &str) -> Result<()> {
        self.call(
            Method::DELETE,
            &format!("/channels/{channel_id}/messages/{message_id}"),
            &Query::new(),
            None,
        )
        .await?;
        Ok(())
    }

    /// `emoji` is a Unicode emoji or a custom one as `name:id` (`<:name:id>`
    /// is accepted too).
    pub(crate) async fn add_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<()> {
        let emoji = emoji.trim_start_matches(['<', ':']).trim_end_matches('>');
        let path = format!(
            "/channels/{channel_id}/messages/{message_id}/reactions/{}/@me",
            percent_encode(emoji)
        );
        let query = Query::new().set("location", "Message").set("type", 0);
        self.call(Method::PUT, &path, &query, None).await?;
        Ok(())
    }
}

/// Describes a failed request: Discord's message and error code, plus the
/// per-field reasons of a form error.
fn api_error(status: StatusCode, path: &str, value: &Value, body: &[u8]) -> ApiError {
    let code = value["code"].as_u64();
    if let Some(reason) = value["captcha_key"].get(0).and_then(Value::as_str) {
        let text = format!(
            "Discord wants a captcha for {path} ({reason}), which this server can't solve; do it in the official client"
        );
        return ApiError { code, text };
    }
    let mut text = format!("Discord API {} on {path}: ", status.as_u16());
    match value["message"].as_str() {
        Some(message) => text.push_str(message),
        None => text.extend(String::from_utf8_lossy(body).chars().take(300)),
    }
    if let Some(code) = code {
        write!(text, " (code {code})").expect("writing to a String can't fail");
    }
    let mut fields = Vec::new();
    field_errors(&value["errors"], "", &mut fields);
    if !fields.is_empty() {
        text.push_str(": ");
        text.push_str(&fields.join("; "));
    }
    ApiError { code, text }
}

/// Flattens `{"content": {"_errors": [{"message": ...}]}}` into
/// `content: ...`.
fn field_errors(errors: &Value, path: &str, out: &mut Vec<String>) {
    let Some(map) = errors.as_object() else {
        return;
    };
    for (key, value) in map {
        if key == "_errors" {
            for error in value.items() {
                out.push(format!("{path}: {}", error["message"].string()));
            }
        } else if path.is_empty() {
            field_errors(value, key, out);
        } else {
            field_errors(value, &format!("{path}.{key}"), out);
        }
    }
}

/// Percent-encodes a path segment, keeping `:` for `name:id` emoji.
fn percent_encode(segment: &str) -> String {
    segment
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b':' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_form_errors() {
        let body = json!({
            "code": 50035,
            "message": "Invalid Form Body",
            "errors": {
                "content": {"_errors": [{"code": "BASE_TYPE_MAX_LENGTH", "message": "Too long."}]},
                "message_reference": {"message_id": {"_errors": [{"message": "Unknown message"}]}},
            },
        });
        assert_eq!(
            api_error(StatusCode::BAD_REQUEST, "/x", &body, b"").to_string(),
            "Discord API 400 on /x: Invalid Form Body (code 50035): content: Too long.; message_reference.message_id: Unknown message"
        );
        assert!(
            api_error(
                StatusCode::BAD_REQUEST,
                "/x",
                &json!({"captcha_key": ["captcha-required"]}),
                b""
            )
            .to_string()
            .contains("captcha-required"),
            "captcha reason missing"
        );
    }
}
