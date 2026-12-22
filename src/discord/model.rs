//! What tools return: Discord objects cut down to the fields a model needs,
//! with mentions, replies and forwards made readable.

use std::fmt::Write;

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use crate::json::ValueExt;

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct User {
    pub id: String,
    pub username: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

impl From<&Value> for User {
    fn from(v: &Value) -> Self {
        Self {
            id: v["id"].string(),
            username: v["username"].string(),
            display_name: v["global_name"].opt_string(),
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Guild {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub owner: bool,
}

impl From<&Value> for Guild {
    fn from(v: &Value) -> Self {
        Self {
            id: v["id"].string(),
            name: v["name"].string(),
            owner: v["owner"] == true,
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Channel {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
}

impl From<&Value> for Channel {
    fn from(v: &Value) -> Self {
        Self {
            id: v["id"].string(),
            name: v["name"].string(),
            kind: channel_kind(v["type"].as_u64().unwrap_or(0)),
            parent_id: v["parent_id"].opt_string(),
            topic: v["topic"]
                .as_str()
                .filter(|t| !t.is_empty())
                .map(|t| truncate(t, 150)),
        }
    }
}

const CATEGORY: u64 = 4;

/// Guild channels in the client's sidebar order: uncategorized channels, then
/// each category followed by its channels, text before voice. With `query`,
/// keeps channels whose name contains it and the categories around them.
pub(super) fn sidebar_order(channels: &[Value], query: Option<&str>) -> Vec<Channel> {
    let is_category = |c: &Value| c["type"] == CATEGORY;
    let sort_key = |c: &&Value| {
        let voice = matches!(c["type"].as_u64(), Some(2 | 13));
        (
            voice,
            c["position"].as_i64().unwrap_or(0),
            c["id"].snowflake(),
        )
    };

    let mut ordered: Vec<&Value> = channels
        .iter()
        .filter(|c| c["parent_id"].is_null() && !is_category(c))
        .collect();
    ordered.sort_by_key(sort_key);
    let mut categories: Vec<&Value> = channels.iter().filter(|c| is_category(c)).collect();
    categories.sort_by_key(|c| (c["position"].as_i64().unwrap_or(0), c["id"].snowflake()));
    for category in categories {
        ordered.push(category);
        let mut children: Vec<&Value> = channels
            .iter()
            .filter(|c| c["parent_id"] == category["id"])
            .collect();
        children.sort_by_key(sort_key);
        ordered.extend(children);
    }

    let query = query.map(str::to_lowercase);
    let matches = |c: &Value| {
        query
            .as_ref()
            .is_none_or(|q| c["name"].string().to_lowercase().contains(q))
    };
    let parent_matches = |c: &Value| {
        channels
            .iter()
            .any(|p| is_category(p) && p["id"] == c["parent_id"] && matches(p))
    };
    let has_matching_child = |c: &Value| {
        is_category(c)
            && channels
                .iter()
                .any(|child| child["parent_id"] == c["id"] && matches(child))
    };
    ordered
        .into_iter()
        .filter(|c| matches(c) || parent_matches(c) || has_matching_child(c))
        .map(Channel::from)
        .collect()
}

const fn channel_kind(channel_type: u64) -> &'static str {
    match channel_type {
        0 => "text",
        2 => "voice",
        4 => "category",
        5 => "announcement",
        10..=12 => "thread",
        13 => "stage",
        15 => "forum",
        16 => "media",
        _ => "other",
    }
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Dm {
    pub id: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub recipients: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_id: Option<String>,
}

impl From<&Value> for Dm {
    fn from(v: &Value) -> Self {
        Self {
            id: v["id"].string(),
            kind: if v["type"] == 3 { "group_dm" } else { "dm" },
            name: v["name"].opt_string().filter(|n| !n.is_empty()),
            recipients: v["recipients"]
                .items()
                .map(|u| u["username"].string())
                .collect(),
            last_message_id: v["last_message_id"].opt_string(),
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Message {
    pub id: String,
    pub channel_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guild_id: Option<String>,
    pub author: String,
    pub author_id: String,
    pub timestamp: String,
    /// Mentions are shown as @name and #channel.
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edited: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// "author: text" of the message this one replies to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_preview: Option<String>,
    /// The content was forwarded from another message.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub forwarded: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    /// Titles/descriptions of embeds (link previews, bot cards).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub embeds: Vec<String>,
    /// "emoji count" for each reaction.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<String>,
}

impl From<&Value> for Message {
    fn from(v: &Value) -> Self {
        let author = User::from(&v["author"]);
        // A forward carries its content in a snapshot of the original message.
        let snapshot = &v["message_snapshots"][0]["message"];
        let forwarded = snapshot.is_object();
        let body = if forwarded { snapshot } else { v };
        let referenced = &v["referenced_message"];
        Self {
            id: v["id"].string(),
            channel_id: v["channel_id"].string(),
            guild_id: v["guild_id"].opt_string(),
            author: match &author.display_name {
                Some(name) => format!("{name} (@{})", author.username),
                None => author.username.clone(),
            },
            author_id: author.id,
            timestamp: v["timestamp"].string(),
            content: readable_content(body),
            edited: v["edited_timestamp"].opt_string(),
            reply_to: v["message_reference"]["message_id"]
                .opt_string()
                .filter(|_| !forwarded),
            reply_preview: referenced.is_object().then(|| {
                let text = truncate(&readable_content(referenced), 200);
                format!("{}: {text}", referenced["author"]["username"].string())
            }),
            forwarded,
            pinned: v["pinned"] == true,
            attachments: body["attachments"]
                .items()
                .map(|a| a["url"].string())
                .collect(),
            embeds: body["embeds"].items().filter_map(embed_summary).collect(),
            reactions: v["reactions"]
                .items()
                .map(|r| {
                    let count = r["count"].as_u64().unwrap_or(0);
                    format!("{} {count}", r["emoji"]["name"].string())
                })
                .collect(),
        }
    }
}

/// Message text with user mentions as `@username` and stickers named.
fn readable_content(message: &Value) -> String {
    let mut text = message["content"].string();
    for user in message["mentions"].items() {
        let (id, name) = (user["id"].string(), user["username"].string());
        text = text
            .replace(&format!("<@{id}>"), &format!("@{name}"))
            .replace(&format!("<@!{id}>"), &format!("@{name}"));
    }
    for sticker in message["sticker_items"].items() {
        if !text.is_empty() {
            text.push(' ');
        }
        write!(text, "[sticker: {}]", sticker["name"].string())
            .expect("writing to a String can't fail");
    }
    text
}

fn embed_summary(embed: &Value) -> Option<String> {
    let parts: Vec<&str> = [&embed["title"], &embed["description"]]
        .into_iter()
        .filter_map(Value::as_str)
        .collect();
    (!parts.is_empty()).then(|| parts.join(": "))
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Post {
    /// The post's thread ID: read it, or reply in it with
    /// `discord_send_message`.
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub message: Message,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Thread {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    pub message_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_id: Option<String>,
    /// Start of the first message (forum posts).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_message: Option<String>,
}

impl Thread {
    /// `first_messages` comes with forum searches; a post's first message
    /// lives in the thread's own channel.
    pub(crate) fn new(thread: &Value, first_messages: &Value) -> Self {
        let id = thread["id"].string();
        let first_message = first_messages
            .items()
            .find(|m| m["channel_id"].as_str() == Some(&id))
            .map(|m| truncate(&readable_content(m), 300));
        Self {
            name: thread["name"].string(),
            archived: thread["thread_metadata"]["archived"] == true,
            message_count: thread["message_count"].as_u64().unwrap_or(0),
            last_message_id: thread["last_message_id"].opt_string(),
            first_message,
            id,
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct SearchResult {
    pub total_results: u64,
    pub messages: Vec<Message>,
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().nth(max_chars).is_none() {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max_chars).collect();
    cut.push_str("...");
    cut
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn messages_resolve_mentions_replies_and_forwards() {
        let reply = Message::from(&json!({
            "id": "3", "channel_id": "9", "author": {"id": "1", "username": "a"},
            "content": "hi <@2>", "mentions": [{"id": "2", "username": "bob"}],
            "referenced_message": {
                "author": {"username": "bob"}, "content": "yo <@1>",
                "mentions": [{"id": "1", "username": "a"}],
            },
            "message_reference": {"message_id": "2"},
        }));
        assert_eq!(reply.content, "hi @bob");
        assert_eq!(reply.reply_preview.as_deref(), Some("bob: yo @a"));

        let forward = Message::from(&json!({
            "id": "4", "channel_id": "9", "author": {"id": "1", "username": "a"}, "content": "",
            "message_reference": {"type": 1, "message_id": "77"},
            "message_snapshots": [{"message": {"content": "original", "attachments": [{"url": "u"}]}}],
        }));
        assert!(forward.forwarded && forward.reply_to.is_none());
        assert_eq!(forward.content, "original");
        assert_eq!(forward.attachments, ["u"]);
    }

    #[test]
    fn channels_follow_sidebar_order_and_filter() {
        let raw = json!([
            {"id": "5", "name": "voice-chat", "type": 2, "position": 0, "parent_id": "1"},
            {"id": "1", "name": "Projects", "type": 4, "position": 1},
            {"id": "3", "name": "alpha", "type": 0, "position": 1, "parent_id": "1"},
            {"id": "2", "name": "Welcome", "type": 4, "position": 0},
            {"id": "4", "name": "rules", "type": 0, "position": 0, "parent_id": "2"},
            {"id": "6", "name": "lobby", "type": 0, "position": 9},
        ]);
        let channels = raw.as_array().unwrap();
        let names = |q| -> Vec<String> {
            sidebar_order(channels, q)
                .into_iter()
                .map(|c| c.name)
                .collect()
        };
        assert_eq!(
            names(None),
            [
                "lobby",
                "Welcome",
                "rules",
                "Projects",
                "alpha",
                "voice-chat"
            ]
        );
        assert_eq!(names(Some("ALPHA")), ["Projects", "alpha"]);
        assert_eq!(names(Some("welcome")), ["Welcome", "rules"]);
    }
}
