//! Tool inputs and the object wrappers around list outputs (structured tool
//! output must be a JSON object). Doc comments become the schema
//! descriptions the model reads.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    discord,
    live::{FoundUser, Unread},
};

#[derive(Deserialize, JsonSchema)]
pub(super) struct ChannelsParams {
    /// Server (guild) ID from `discord_list_guilds`.
    pub guild_id: String,
    /// Only channels whose name contains this (case-insensitive), with their category.
    pub query: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct DmsParams {
    /// Max conversations to return, most recently active first. Default 50.
    pub limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct ReadParams {
    /// Channel, thread, or DM ID.
    pub channel_id: String,
    /// 1-100, default 50.
    pub limit: Option<u8>,
    /// Only messages before this message ID (page backwards).
    pub before: Option<String>,
    /// Only messages after this message ID.
    pub after: Option<String>,
    /// Messages around this message ID (for context of a search hit).
    pub around: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct SearchParams {
    /// Search a whole server. Give this or `channel_id`.
    pub guild_id: Option<String>,
    /// Search one channel, thread or DM.
    pub channel_id: Option<String>,
    /// Text to search for.
    pub content: Option<String>,
    /// Only messages by this user ID.
    pub author_id: Option<String>,
    /// Only messages that have one of: link, embed, file, image, video, sound, sticker.
    pub has: Option<String>,
    /// Only messages mentioning this user ID, or "me".
    pub mentions: Option<String>,
    /// Only messages before this date (YYYY-MM-DD or RFC 3339, UTC) or message ID.
    pub before: Option<String>,
    /// Only messages after this date (YYYY-MM-DD or RFC 3339, UTC) or message ID.
    pub after: Option<String>,
    /// Only pinned (true) or unpinned (false) messages.
    pub pinned: Option<bool>,
    /// Pagination offset, step 25.
    pub offset: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct SendParams {
    /// Channel, thread, or DM ID.
    pub channel_id: String,
    /// Message text, Discord markdown, max 2000 characters. May be empty when sending files.
    pub content: String,
    /// Message ID to reply to.
    pub reply_to: Option<String>,
    /// Local file paths to attach (max 10).
    pub files: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct PostParams {
    /// Forum or media channel ID.
    pub channel_id: String,
    /// Post title, max 100 characters.
    pub title: String,
    /// The post's first message, Discord markdown, max 2000 characters. May be empty when sending files.
    pub content: String,
    /// Tag names (or IDs) to apply, max 5. Some forums require one; an unknown name gets the list of the forum's tags.
    pub tags: Option<Vec<String>>,
    /// Local file paths to attach (max 10).
    pub files: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct EditParams {
    /// Channel, thread, or DM ID.
    pub channel_id: String,
    pub message_id: String,
    /// New message text, max 2000 characters.
    pub content: String,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct MessageParams {
    /// Channel, thread, or DM ID.
    pub channel_id: String,
    pub message_id: String,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct ReactParams {
    /// Channel, thread, or DM ID.
    pub channel_id: String,
    pub message_id: String,
    /// Unicode emoji, or custom emoji as name:id.
    pub emoji: String,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct ChannelParams {
    /// Channel, thread, or DM ID.
    pub channel_id: String,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct MentionsParams {
    /// Only mentions in this server.
    pub guild_id: Option<String>,
    /// Page back: only mentions before this message ID.
    pub before: Option<String>,
    /// 1-100, default 25.
    pub limit: Option<u8>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct ThreadsParams {
    /// Forum or text channel ID.
    pub channel_id: String,
    /// Only threads whose title matches this.
    pub query: Option<String>,
    /// true: only archived, false: only active. Default both.
    pub archived: Option<bool>,
    /// Page through archived threads and title matches, step 25.
    pub offset: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct UnreadParams {
    /// Include muted servers and channels (default false; muted ones with mentions are always shown).
    pub include_muted: Option<bool>,
    /// Max channels, default 30.
    pub limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct FindUserParams {
    /// Start of a username, display name or nickname.
    pub query: String,
    /// Also search this server's members (needed for people you share no DM with).
    pub guild_id: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Guilds {
    pub guilds: Vec<discord::Guild>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Channels {
    pub channels: Vec<discord::Channel>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Dms {
    pub dms: Vec<discord::Dm>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Messages {
    pub messages: Vec<discord::Message>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Threads {
    pub threads: Vec<discord::Thread>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct UnreadChannels {
    /// Channels and DMs with unread messages, ones with mentions first.
    pub unread: Vec<Unread>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Users {
    pub users: Vec<FoundUser>,
}
