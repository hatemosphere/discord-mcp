//! Makes traffic look like Discord's web app in Chrome on Windows: Chrome's
//! TLS and HTTP/2 handshake (`BoringSSL` via wreq), the web app's headers in
//! Chrome's order, and the `X-Super-Properties` the app sends, with the live
//! client build number read from discord.com the way the app gets it.

use std::{
    fmt::Write,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use rsa::rand_core::{OsRng, RngCore};
use serde_json::{Value, json};
use wreq::header::{HeaderMap, HeaderName, HeaderValue, OrigHeaderMap};
use wreq_util::{Emulation, Platform, Profile};

const PROFILE: Profile = Profile::Chrome154;
// These must match PROFILE on Windows; wreq-util sends the same values on
// page loads.
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 Safari/537.36";
const SEC_CH_UA: &str = r#""Chromium";v="154", "Google Chrome";v="154", "Not A(Brand";v="99""#;
const BROWSER_VERSION: &str = "154.0.0.0";
const LOCALE: &str = "en-US";
const ACCEPT_LANGUAGE: &str = "en-US,en;q=0.9";
const ACCEPT_ENCODING: &str = "gzip, deflate, br, zstd";
/// Used only if discord.com can't be read; refresh now and then.
const FALLBACK_BUILD_NUMBER: u64 = 667_580;

/// Header order of a `fetch()` from the web app in Chrome (HTTP/2).
const API_HEADER_ORDER: [&str; 22] = [
    "content-length",
    "sec-ch-ua-platform",
    "authorization",
    "x-debug-options",
    "sec-ch-ua",
    "x-discord-timezone",
    "x-super-properties",
    "x-discord-locale",
    "x-fingerprint",
    "sec-ch-ua-mobile",
    "user-agent",
    "content-type",
    "accept",
    "origin",
    "sec-fetch-site",
    "sec-fetch-mode",
    "sec-fetch-dest",
    "referer",
    "accept-encoding",
    "accept-language",
    "cookie",
    "priority",
];

/// Headers every web app API request carries.
const API_HEADERS: [(&str, &str); 13] = [
    ("sec-ch-ua-platform", r#""Windows""#),
    ("x-debug-options", "bugReporterEnabled"),
    ("sec-ch-ua", SEC_CH_UA),
    ("x-discord-locale", LOCALE),
    ("sec-ch-ua-mobile", "?0"),
    ("user-agent", USER_AGENT),
    ("accept", "*/*"),
    ("origin", "https://discord.com"),
    ("sec-fetch-site", "same-origin"),
    ("sec-fetch-mode", "cors"),
    ("sec-fetch-dest", "empty"),
    ("accept-encoding", ACCEPT_ENCODING),
    ("accept-language", ACCEPT_LANGUAGE),
];

/// Chrome's WebSocket handshake headers; wreq adds Host, Connection, Upgrade
/// and the Sec-WebSocket key and version.
const WEBSOCKET_HEADERS: [(&str, &str); 7] = [
    ("pragma", "no-cache"),
    ("cache-control", "no-cache"),
    ("user-agent", USER_AGENT),
    ("origin", "https://discord.com"),
    ("accept-encoding", ACCEPT_ENCODING),
    ("accept-language", ACCEPT_LANGUAGE),
    // Chrome always offers it; Discord declines (checked on connect).
    (
        "sec-websocket-extensions",
        "permessage-deflate; client_max_window_bits",
    ),
];

/// HTTP/1.1 handshake headers in Chrome's order and Title-Case, which the
/// remote auth gateway requires (it rejects a lowercase `origin`).
const WEBSOCKET_HEADER_ORDER: [&str; 13] = [
    "Host",
    "Connection",
    "Pragma",
    "Cache-Control",
    "User-Agent",
    "Upgrade",
    "Origin",
    "Sec-WebSocket-Version",
    "Accept-Encoding",
    "Accept-Language",
    "Cookie",
    "Sec-WebSocket-Key",
    "Sec-WebSocket-Extensions",
];

pub(crate) fn client() -> Result<wreq::Client> {
    let emulation = Emulation::builder()
        .profile(PROFILE)
        .platform(Platform::Windows)
        .build();
    Ok(wreq::Client::builder()
        .emulation(emulation)
        .orig_headers(header_order(&API_HEADER_ORDER))
        .cookie_store(true)
        .timeout(Duration::from_secs(30))
        .build()?)
}

/// Loads the login page as a browser tab would, which also collects
/// Cloudflare's cookies, and reads the build number the web app reports.
pub(crate) async fn fetch_build_number(http: &wreq::Client) -> u64 {
    let page = async {
        let html = http
            .get("https://discord.com/login")
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        anyhow::Ok(parse_build_number(&html))
    };
    match tokio::time::timeout(Duration::from_secs(10), page).await {
        Ok(Ok(Some(build_number))) => build_number,
        other => {
            tracing::warn!(
                ?other,
                "could not read Discord's build number, using {FALLBACK_BUILD_NUMBER}"
            );
            FALLBACK_BUILD_NUMBER
        }
    }
}

fn parse_build_number(html: &str) -> Option<u64> {
    let key = r#""BUILD_NUMBER":"#;
    let (_, rest) = html.split_once(key)?;
    let digits = rest
        .trim_start()
        .trim_start_matches('"')
        .split(|c: char| !c.is_ascii_digit())
        .next()?;
    digits.parse().ok().filter(|&n| n > 0)
}

pub(crate) fn websocket_headers() -> (HeaderMap, OrigHeaderMap) {
    (
        static_headers(&WEBSOCKET_HEADERS),
        header_order(&WEBSOCKET_HEADER_ORDER),
    )
}

/// What this process presents as: one launch of the web app.
pub(crate) struct Identity {
    super_properties: HeaderValue,
    gateway_properties: Value,
    time_spent_session: Value,
    timezone: Option<HeaderValue>,
}

impl Identity {
    pub(crate) fn new(build_number: u64) -> Self {
        // Key order matches the web app (serde_json's preserve_order).
        let common = json!({
            "os": "Windows",
            "browser": "Chrome",
            "device": "",
            "system_locale": LOCALE,
            "has_client_mods": false,
            "browser_user_agent": USER_AGENT,
            "browser_version": BROWSER_VERSION,
            "os_version": "10",
            "referrer": "",
            "referring_domain": "",
            "referrer_current": "",
            "referring_domain_current": "",
            "release_channel": "stable",
            "client_build_number": build_number,
            "client_event_source": null,
            "client_launch_id": uuid_v4(),
        });
        let heartbeat_session_id = uuid_v4();
        let time_spent_session = json!({
            "initialization_timestamp": unix_ms(),
            "session_id": heartbeat_session_id,
            "client_launch_id": common["client_launch_id"],
        });
        let mut super_properties = common.clone();
        super_properties["launch_signature"] = json!(launch_signature());
        super_properties["client_heartbeat_session_id"] = json!(heartbeat_session_id);
        super_properties["client_app_state"] = json!("focused");
        let mut gateway_properties = common;
        gateway_properties["is_fast_connect"] = json!(true);
        Self {
            time_spent_session,
            super_properties: HeaderValue::from_str(&STANDARD.encode(super_properties.to_string()))
                .expect("base64 is a valid header value"),
            gateway_properties,
            timezone: local_timezone().and_then(|tz| HeaderValue::from_str(&tz).ok()),
        }
    }

    /// The `properties` of a gateway IDENTIFY.
    pub(crate) const fn gateway_properties(&self) -> &Value {
        &self.gateway_properties
    }

    /// The gateway's Update Time Spent Session ID payload: the analytics
    /// heartbeat session this launch reports in `X-Super-Properties`.
    pub(crate) const fn time_spent_session(&self) -> &Value {
        &self.time_spent_session
    }

    /// Headers of an API request from the web app at `referer`.
    pub(crate) fn api_headers(&self, token: Option<&str>, referer: &'static str) -> HeaderMap {
        let mut headers = static_headers(&API_HEADERS);
        headers.insert("x-super-properties", self.super_properties.clone());
        headers.insert("referer", HeaderValue::from_static(referer));
        headers.insert("priority", HeaderValue::from_static("u=1, i"));
        if let Some(timezone) = &self.timezone {
            headers.insert("x-discord-timezone", timezone.clone());
        }
        if let Some(token) = token.and_then(|t| HeaderValue::from_str(t).ok()) {
            headers.insert("authorization", token);
        }
        headers
    }

    /// Headers of the web app's PUT of a file to Discord's cloud storage.
    pub(crate) fn upload_headers(&self) -> HeaderMap {
        let mut headers = self.api_headers(None, "https://discord.com/channels/@me");
        for discord_only in [
            "x-debug-options",
            "x-discord-timezone",
            "x-super-properties",
            "x-discord-locale",
        ] {
            headers.remove(discord_only);
        }
        headers.insert(
            "content-type",
            HeaderValue::from_static("application/octet-stream"),
        );
        headers.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        headers
    }
}

fn static_headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
    pairs
        .iter()
        .map(|&(name, value)| {
            (
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            )
        })
        .collect()
}

fn header_order(names: &[&'static str]) -> OrigHeaderMap {
    let mut order = OrigHeaderMap::new();
    for &name in names {
        order.insert(name);
    }
    order
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn uuid_v4() -> String {
    format_uuid(random_uuid_v4_bytes())
}

/// A `UUIDv4` with the bits Discord uses to flag modified clients cleared.
/// <https://docs.discord.food/reference#launch-signature>
fn launch_signature() -> String {
    const MASK: [u8; 16] = [
        0b1111_1111,
        0b0111_1111,
        0b1110_1111,
        0b1110_1111,
        0b1111_0111,
        0b1110_1111,
        0b1111_0111,
        0b1111_1111,
        0b1101_1111,
        0b0111_1110,
        0b1111_1111,
        0b1011_1111,
        0b1111_1110,
        0b1111_1111,
        0b1111_0111,
        0b1111_1111,
    ];
    let mut bytes = random_uuid_v4_bytes();
    for (byte, mask) in bytes.iter_mut().zip(MASK) {
        *byte &= mask;
    }
    format_uuid(bytes)
}

fn random_uuid_v4_bytes() -> [u8; 16] {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    bytes
}

fn format_uuid(bytes: [u8; 16]) -> String {
    let mut uuid = String::with_capacity(36);
    for (i, b) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            uuid.push('-');
        }
        write!(uuid, "{b:02x}").expect("writing to a String can't fail");
    }
    uuid
}

/// The IANA zone name, as the browser's Intl API reports it.
fn local_timezone() -> Option<String> {
    if let Ok(tz) = std::env::var("TZ")
        && tz.contains('/')
    {
        return Some(tz.trim_start_matches(':').to_owned());
    }
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let target = target.to_string_lossy();
    let (_, zone) = target.split_once("zoneinfo/")?;
    Some(zone.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_build_number_from_page() {
        assert_eq!(
            parse_build_number(r#"window.GLOBAL_ENV = {"BUILD_NUMBER":"667580","X":1}"#),
            Some(667_580)
        );
        assert_eq!(parse_build_number(r#"{"BUILD_NUMBER": "12"}"#), Some(12));
        assert_eq!(parse_build_number("<html></html>"), None);
    }
}
