//! State the gateway keeps current, for what REST can't answer: unread
//! channels (read states), active threads, known users, and role and channel
//! names. Also routes gateway commands (member searches, guild
//! subscriptions) from tools to the connection, and turns answers to what
//! the user sent through tools into feedback events for the MCP client.
//! <https://docs.discord.food/topics/read-state>

use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::{Result, bail};
use rsa::rand_core::{OsRng, RngCore};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{json::ValueExt, snowflake};

/// Gateway opcode for Request Guild Members.
const REQUEST_GUILD_MEMBERS: u8 = 8;
/// Gateway opcode for Guild Subscriptions Bulk.
const GUILD_SUBSCRIPTIONS_BULK: u8 = 37;
/// Channel types of DMs and group DMs.
const DM_TYPES: [u64; 2] = [1, 3];
/// Channel types of announcement, public and private threads.
const THREAD_TYPES: [u64; 3] = [10, 11, 12];
/// Channel types of forum and media channels, which hold only threads.
const THREAD_ONLY_TYPES: [u64; 2] = [15, 16];
/// Message types of plain messages and replies.
const DEFAULT: u64 = 0;
const REPLY: u64 = 19;
/// Message reference type of a forward.
const FORWARD: u64 = 1;
/// Relationship type of a blocked user.
const BLOCKED: u64 = 2;
/// Message type of a user leaving a group DM.
const RECIPIENT_REMOVE: u64 = 2;
/// Message type of a poll's results, which Discord posts as its author.
const POLL_RESULT: u64 = 46;
/// Read state flag: the mention count holds no pings.
/// <https://docs.discord.food/topics/read-state#read-state-flags>
const IS_MENTION_LOW_IMPORTANCE: u64 = 1 << 2;

pub(crate) struct Live {
    state: Mutex<State>,
    ready: watch::Sender<bool>,
    commands: mpsc::UnboundedSender<Value>,
    /// Drained by the gateway connection while it runs.
    pub command_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>,
    member_requests: Mutex<HashMap<String, oneshot::Sender<MemberReply>>>,
    follows: Mutex<Follows>,
    /// Guilds whose active threads arrived since this session subscribed.
    threads_synced: watch::Sender<HashSet<String>>,
    feedback: mpsc::UnboundedSender<Value>,
    /// Feedback events (`notifications/claude/channel` params), drained by
    /// the MCP server.
    pub feedback_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>,
}

/// What the user's tool calls asked to follow. Kept across reconnects,
/// dropped with the session.
#[derive(Default)]
struct Follows {
    /// Guilds subscribed to, as the web app subscribes to the guild in view.
    guilds: HashSet<String>,
    /// DMs and threads the user posted in: new messages there are feedback.
    channels: HashSet<String>,
    /// Messages the user sent: replies to them are feedback.
    messages: HashSet<String>,
}

#[derive(Default)]
struct State {
    my_id: String,
    guild_names: HashMap<String, String>,
    channels: HashMap<String, ChannelInfo>,
    /// Active threads (channel objects) by ID.
    threads: HashMap<String, Value>,
    read_states: HashMap<String, ReadState>,
    /// Notification settings by guild ID; `""` holds the DM settings.
    settings: HashMap<String, Settings>,
    /// The user's own roles by guild ID.
    my_roles: HashMap<String, HashSet<String>>,
    blocked: HashSet<String>,
    ignored: HashSet<String>,
    users: HashMap<String, KnownUser>,
    /// Role ID -> name, across all guilds (snowflakes are globally unique).
    role_names: HashMap<String, String>,
}

struct ChannelInfo {
    kind: u64,
    /// `#name` for guild channels, `@user` for DMs.
    name: String,
    guild_id: Option<String>,
    /// Category of a channel, or channel of a thread.
    parent_id: Option<String>,
    last_message_id: u64,
}

#[derive(Default)]
struct Settings {
    muted: Option<Mute>,
    muted_channels: HashMap<String, Mute>,
    suppress_everyone: bool,
    suppress_roles: bool,
}

impl Settings {
    fn from_json(settings: &Value) -> Self {
        Self {
            muted: Mute::from_json(settings),
            muted_channels: settings["channel_overrides"]
                .items()
                .filter_map(|o| Some((o["channel_id"].string(), Mute::from_json(o)?)))
                .collect(),
            suppress_everyone: settings["suppress_everyone"] == true,
            suppress_roles: settings["suppress_roles"] == true,
        }
    }
}

/// A mute, ending at the instant of this snowflake or never.
#[derive(Clone, Copy)]
struct Mute(Option<u64>);

impl Mute {
    fn from_json(settings: &Value) -> Option<Self> {
        let end = settings["mute_config"]["end_time"]
            .as_str()
            .and_then(|end| snowflake::parse(end).ok());
        (settings["muted"] == true).then_some(Self(end))
    }

    fn active(self, now: u64) -> bool {
        self.0.is_none_or(|end| end > now)
    }
}

#[derive(Clone, Copy, Default)]
struct ReadState {
    last_acked_id: u64,
    mention_count: u64,
    /// The count holds only "notify on all messages" hits, not pings.
    low_importance: bool,
}

impl ReadState {
    /// Mentions that pinged the user.
    const fn pings(self) -> u64 {
        if self.low_importance {
            0
        } else {
            self.mention_count
        }
    }
}

/// How the gateway answered a member search.
enum MemberReply {
    Chunk(Value),
    /// Retry after this many seconds.
    RateLimited(f64),
}

struct KnownUser {
    username: String,
    display_name: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Unread {
    pub channel_id: String,
    pub name: String,
    /// Server name; absent for DMs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guild: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guild_id: Option<String>,
    /// Unread mentions of the user.
    pub mentions: u64,
    /// The last message the user has seen; read after it to catch up.
    pub last_read_message_id: String,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct FoundUser {
    pub id: String,
    pub username: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Server nickname, for members found in a server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nick: Option<String>,
}

impl Live {
    pub(crate) fn new() -> Self {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (feedback, feedback_rx) = mpsc::unbounded_channel();
        Self {
            state: Mutex::default(),
            ready: watch::Sender::new(false),
            commands,
            command_rx: tokio::sync::Mutex::new(command_rx),
            member_requests: Mutex::default(),
            follows: Mutex::default(),
            threads_synced: watch::Sender::default(),
            feedback,
            feedback_rx: tokio::sync::Mutex::new(feedback_rx),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn follows(&self) -> MutexGuard<'_, Follows> {
        self.follows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The session ended (logout, other account, disconnect): forget it all.
    pub(crate) fn reset(&self) {
        self.ready.send_replace(false);
        *self.state() = State::default();
        *self.follows() = Follows::default();
        self.threads_synced.send_replace(HashSet::new());
    }

    pub(crate) fn is_ready(&self) -> bool {
        *self.ready.borrow()
    }

    /// Waits until the gateway's READY has been processed.
    pub(crate) async fn wait_ready(&self, timeout: Duration) -> Result<()> {
        let mut ready = self.ready.subscribe();
        match tokio::time::timeout(timeout, ready.wait_for(|r| *r)).await {
            Ok(Ok(_)) => Ok(()),
            _ => bail!("the Discord gateway didn't become ready in time; try again"),
        }
    }

    /// Applies a gateway dispatch event.
    pub(crate) fn handle(&self, event: &str, data: &Value) {
        match event {
            "READY" => {
                *self.state() = State::from_ready(data);
                self.threads_synced.send_replace(HashSet::new());
                self.ready.send_replace(true);
                // A new session starts without subscriptions.
                let guilds: Vec<String> = self.follows().guilds.iter().cloned().collect();
                self.send_subscriptions(&guilds);
            }
            "GUILD_CREATE" => self.state().add_guild(data),
            "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" => {
                let role = &data["role"];
                self.state()
                    .role_names
                    .insert(role["id"].string(), role["name"].string());
            }
            "CHANNEL_CREATE" | "CHANNEL_UPDATE" | "THREAD_CREATE" | "THREAD_UPDATE" => {
                self.state()
                    .add_channel(data, data["guild_id"].opt_string());
            }
            // All of a guild's active threads, or those of `channel_ids`.
            "THREAD_LIST_SYNC" => {
                let guild_id = data["guild_id"].string();
                {
                    let mut state = self.state();
                    let synced: Option<HashSet<&str>> = data
                        .get("channel_ids")
                        .map(|ids| ids.items().filter_map(Value::as_str).collect());
                    state.threads.retain(|_, thread| {
                        thread["guild_id"].as_str() != Some(&guild_id)
                            || synced.as_ref().is_some_and(|ids| {
                                !ids.contains(thread["parent_id"].as_str().unwrap_or_default())
                            })
                    });
                    for thread in data["threads"].items() {
                        state.add_channel(thread, Some(guild_id.clone()));
                    }
                }
                self.threads_synced.send_modify(|synced| {
                    synced.insert(guild_id);
                });
            }
            "CHANNEL_DELETE" | "THREAD_DELETE" => {
                let mut state = self.state();
                let id = data["id"].string();
                state.channels.remove(&id);
                state.threads.remove(&id);
                state.read_states.remove(&id);
            }
            // Without `unavailable`, the user left or was removed.
            "GUILD_DELETE" if data["unavailable"] != true => {
                let guild_id = data["id"].opt_string();
                let mut state = self.state();
                state
                    .channels
                    .retain(|_, channel| channel.guild_id != guild_id);
                state
                    .threads
                    .retain(|_, thread| thread["guild_id"].opt_string() != guild_id);
            }
            // In large guilds Discord sends new message IDs this way instead
            // of MESSAGE_CREATE.
            "PASSIVE_UPDATE_V2" => {
                let mut state = self.state();
                for update in data["updated_channels"].items() {
                    if let Some(channel) = state
                        .channels
                        .get_mut(update["id"].as_str().unwrap_or_default())
                    {
                        channel.last_message_id = channel
                            .last_message_id
                            .max(update["last_message_id"].snowflake());
                    }
                }
            }
            "USER_GUILD_SETTINGS_UPDATE" => {
                let guild_id = data["guild_id"].string();
                self.state()
                    .settings
                    .insert(guild_id, Settings::from_json(data));
            }
            "GUILD_MEMBER_UPDATE" => {
                let mut state = self.state();
                if data["user"]["id"].as_str() == Some(&state.my_id) {
                    let roles = data["roles"].items().map(ValueExt::string).collect();
                    state.my_roles.insert(data["guild_id"].string(), roles);
                }
            }
            "RELATIONSHIP_ADD" | "RELATIONSHIP_UPDATE" => self.state().update_relationship(data),
            "RELATIONSHIP_REMOVE" => {
                let mut state = self.state();
                let id = data["id"].as_str().unwrap_or_default();
                state.blocked.remove(id);
                state.ignored.remove(id);
            }
            "MESSAGE_CREATE" => {
                self.state().on_message(data);
                self.push_feedback(data);
            }
            "MESSAGE_ACK" => {
                let mut state = self.state();
                let read = state
                    .read_states
                    .entry(data["channel_id"].string())
                    .or_default();
                read.last_acked_id = data["message_id"].snowflake();
                // Left out when unchanged.
                if let Some(mentions) = data["mention_count"].as_u64() {
                    read.mention_count = mentions;
                }
                if let Some(flags) = data["flags"].as_u64() {
                    read.low_importance = flags & IS_MENTION_LOW_IMPORTANCE != 0;
                }
            }
            "GUILD_MEMBERS_CHUNK" => {
                self.reply_to_member_search(&data["nonce"], MemberReply::Chunk(data.clone()));
            }
            // Member searches are limited to one per guild every 30s.
            "RATE_LIMITED" if data["opcode"] == REQUEST_GUILD_MEMBERS => {
                let wait = data["retry_after"].as_f64().unwrap_or(30.0);
                self.reply_to_member_search(&data["meta"]["nonce"], MemberReply::RateLimited(wait));
            }
            _ => {}
        }
    }

    /// Channels with messages after the last acknowledged one, those with
    /// mentions first, then most recent. Muted ones only if `include_muted`
    /// or they mention the user.
    pub(crate) fn unread(&self, include_muted: bool) -> Vec<Unread> {
        let state = self.state();
        let now = snowflake::now();
        let mut unread: Vec<(u64, Unread)> = state
            .channels
            .iter()
            .filter_map(|(id, channel)| {
                let read = state.read_states.get(id)?;
                let visible =
                    include_muted || read.pings() > 0 || !state.is_muted(id, channel, now);
                (channel.last_message_id > read.last_acked_id && visible).then(|| {
                    let unread = Unread {
                        channel_id: id.clone(),
                        name: channel.name.clone(),
                        guild: channel
                            .guild_id
                            .as_ref()
                            .and_then(|g| state.guild_names.get(g).cloned()),
                        guild_id: channel.guild_id.clone(),
                        mentions: read.pings(),
                        last_read_message_id: read.last_acked_id.to_string(),
                    };
                    (channel.last_message_id, unread)
                })
            })
            .collect();
        unread.sort_by(|(a_last, a), (b_last, b)| {
            b.mentions.cmp(&a.mentions).then(b_last.cmp(a_last))
        });
        unread.into_iter().map(|(_, u)| u).collect()
    }

    /// Replaces `<@&role>` and `<#channel>` mentions with names it knows.
    pub(crate) fn resolve_mentions(&self, text: &str) -> String {
        let state = self.state();
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some((before, after)) = rest.split_once('<') {
            out.push_str(before);
            if let Some((name, after_tag)) = state.mention_name(after) {
                out.push_str(&name);
                rest = after_tag;
            } else {
                out.push('<');
                rest = after;
            }
        }
        out.push_str(rest);
        out
    }

    /// The guild of a known server channel or thread.
    pub(crate) fn guild_of(&self, channel_id: &str) -> Option<String> {
        self.state().channels.get(channel_id)?.guild_id.clone()
    }

    /// Whether a known channel is a forum or media channel.
    pub(crate) fn is_thread_only(&self, channel_id: &str) -> bool {
        self.state()
            .channels
            .get(channel_id)
            .is_some_and(|c| THREAD_ONLY_TYPES.contains(&c.kind))
    }

    /// Subscribes to a guild's typing, threads and activities, as the web
    /// app does for the guild in view. Discord then sends the guild's active
    /// threads and, in large guilds, its messages.
    pub(crate) fn subscribe(&self, guild_id: &str) {
        if self.follows().guilds.insert(guild_id.to_owned()) && self.is_ready() {
            self.send_subscriptions(&[guild_id.to_owned()]);
        }
    }

    fn send_subscriptions(&self, guild_ids: &[String]) {
        if guild_ids.is_empty() {
            return;
        }
        let subscriptions: serde_json::Map<String, Value> = guild_ids
            .iter()
            .map(|id| {
                let features = json!({ "typing": true, "threads": true, "activities": true });
                (id.clone(), features)
            })
            .collect();
        let command =
            json!({ "op": GUILD_SUBSCRIPTIONS_BULK, "d": { "subscriptions": subscriptions } });
        self.commands
            .send(command)
            .expect("Live holds the receiver");
    }

    /// Subscribes to the guild and waits for its active threads.
    pub(crate) async fn sync_threads(&self, guild_id: &str, timeout: Duration) -> Result<()> {
        self.subscribe(guild_id);
        let mut synced = self.threads_synced.subscribe();
        match tokio::time::timeout(timeout, synced.wait_for(|s| s.contains(guild_id))).await {
            Ok(Ok(_)) => Ok(()),
            _ => bail!("Discord didn't send the server's active threads in time; try again"),
        }
    }

    /// Active threads in a channel, most recently active first.
    pub(crate) fn active_threads(&self, channel_id: &str) -> Vec<Value> {
        let mut threads: Vec<Value> = self
            .state()
            .threads
            .values()
            .filter(|t| t["parent_id"].as_str() == Some(channel_id))
            .cloned()
            .collect();
        threads.sort_by_key(|t| {
            std::cmp::Reverse(t["last_message_id"].snowflake().max(t["id"].snowflake()))
        });
        threads
    }

    /// Follows a message the user sent through a tool: replies to it are
    /// feedback, and so is every later message in a DM or thread.
    pub(crate) fn follow(&self, channel_id: &str, message_id: &str) {
        let conversation = self
            .state()
            .channels
            .get(channel_id)
            .is_some_and(|c| DM_TYPES.contains(&c.kind) || THREAD_TYPES.contains(&c.kind));
        let mut follows = self.follows();
        follows.messages.insert(message_id.to_owned());
        if conversation {
            follows.channels.insert(channel_id.to_owned());
        }
    }

    /// Follows a forum post the user started: every message in it is
    /// feedback.
    pub(crate) fn follow_post(&self, thread_id: &str) {
        self.follows().channels.insert(thread_id.to_owned());
    }

    /// Queues a message from someone else that answers something the user
    /// sent through a tool, as a channel event.
    fn push_feedback(&self, message: &Value) {
        let kind = message["type"].as_u64().unwrap_or(DEFAULT);
        let reference = &message["message_reference"];
        let reply_to = reference["message_id"]
            .as_str()
            .filter(|_| reference["type"] != FORWARD);
        let channel_id = message["channel_id"].string();
        {
            let follows = self.follows();
            let answers = reply_to.is_some_and(|id| follows.messages.contains(id))
                || follows.channels.contains(&channel_id);
            if !answers || (kind != DEFAULT && kind != REPLY) {
                return;
            }
        }
        let (channel, guild) = {
            let state = self.state();
            if message["author"]["id"].as_str() == Some(&state.my_id) {
                return;
            }
            let channel = state.channels.get(&channel_id);
            let guild = channel
                .and_then(|c| c.guild_id.as_ref())
                .and_then(|g| state.guild_names.get(g).cloned());
            (channel.map(|c| c.name.clone()), guild)
        };
        let message = crate::discord::Message::from(message);
        let mut meta = json!({
            "channel_id": channel_id, "message_id": message.id, "user": message.author,
            "user_id": message.author_id, "ts": message.timestamp,
        });
        if let Some(reply_to) = reply_to {
            meta["in_reply_to"] = reply_to.into();
        }
        if let Some(channel) = channel {
            meta["channel"] = channel.into();
        }
        if let Some(guild) = guild {
            meta["guild"] = guild.into();
        }
        if !message.attachments.is_empty() {
            meta["attachments"] = message.attachments.join(" ").into();
        }
        let content = if message.content.is_empty() {
            "(no text)".to_owned()
        } else {
            self.resolve_mentions(&message.content)
        };
        // Fails only once the MCP server is gone.
        drop(
            self.feedback
                .send(json!({ "content": content, "meta": meta })),
        );
    }

    /// Users whose username or display name contains `query`: friends, DM
    /// partners and authors seen since connecting.
    pub(crate) fn find_known_users(&self, query: &str) -> Vec<FoundUser> {
        let query = query.to_lowercase();
        let contains = |name: &str| name.to_lowercase().contains(&query);
        self.state()
            .users
            .iter()
            .filter(|(_, u)| {
                contains(&u.username) || u.display_name.as_deref().is_some_and(contains)
            })
            .map(|(id, u)| FoundUser {
                id: id.clone(),
                username: u.username.clone(),
                display_name: u.display_name.clone(),
                nick: None,
            })
            .collect()
    }

    /// Members of a guild whose username or nickname starts with `query`,
    /// asked over the gateway as the client's member search does (the REST
    /// equivalent is closed to user accounts).
    pub(crate) async fn query_members(
        &self,
        guild_id: &str,
        query: &str,
    ) -> Result<Vec<FoundUser>> {
        let nonce = format!("{:x}", OsRng.next_u64());
        let (reply_tx, reply_rx) = oneshot::channel();
        self.member_requests().insert(nonce.clone(), reply_tx);
        let command = json!({ "op": REQUEST_GUILD_MEMBERS, "d": {
            "guild_id": [guild_id], "query": query, "limit": 10, "presences": false, "nonce": nonce,
        }});
        self.commands
            .send(command)
            .expect("Live holds the receiver");
        let chunk = match tokio::time::timeout(Duration::from_secs(10), reply_rx).await {
            Ok(Ok(MemberReply::Chunk(chunk))) => chunk,
            Ok(Ok(MemberReply::RateLimited(wait))) => {
                bail!("Discord limits member searches per server; retry in {wait:.0}s")
            }
            Ok(Err(_)) | Err(_) => {
                self.member_requests().remove(&nonce);
                bail!("Discord didn't answer the member search in time");
            }
        };
        Ok(chunk["members"]
            .items()
            .map(|member| FoundUser {
                id: member["user"]["id"].string(),
                username: member["user"]["username"].string(),
                display_name: member["user"]["global_name"].opt_string(),
                nick: member["nick"].opt_string(),
            })
            .collect())
    }

    fn reply_to_member_search(&self, nonce: &Value, reply: MemberReply) {
        let waiter = nonce
            .as_str()
            .and_then(|nonce| self.member_requests().remove(nonce));
        if let Some(waiter) = waiter {
            // Fails only if the search already timed out.
            drop(waiter.send(reply));
        }
    }

    fn member_requests(&self) -> MutexGuard<'_, HashMap<String, oneshot::Sender<MemberReply>>> {
        self.member_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn from_ready(ready: &Value) -> Self {
        let mut state = Self {
            my_id: ready["user"]["id"].string(),
            ..Self::default()
        };
        for user in ready["users"].items() {
            state.add_user(user);
        }
        for relationship in ready["relationships"].items() {
            state.add_user(&relationship["user"]);
            state.update_relationship(relationship);
        }
        // merged_members has the user's own member object for each guild,
        // in the order of `guilds`.
        let members = ready["merged_members"]
            .items()
            .map(Some)
            .chain(std::iter::repeat(None));
        for (guild, members) in ready["guilds"].items().zip(members) {
            state.add_guild(guild);
            let me = members.into_iter().flat_map(ValueExt::items).find(|m| {
                m["user_id"].as_str().or_else(|| m["user"]["id"].as_str()) == Some(&state.my_id)
            });
            if let Some(me) = me {
                let roles = me["roles"].items().map(ValueExt::string).collect();
                state.my_roles.insert(guild["id"].string(), roles);
            }
        }
        for channel in ready["private_channels"].items() {
            for user in channel["recipients"].items() {
                state.add_user(user);
            }
            state.add_channel(channel, None);
        }
        for read in versioned(&ready["read_state"]) {
            // Type 0 is channel messages; others track events, badges, etc.
            if read["read_state_type"].as_u64().unwrap_or(0) == 0 {
                let read_state = ReadState {
                    last_acked_id: read["last_message_id"].snowflake(),
                    mention_count: read["mention_count"].as_u64().unwrap_or(0),
                    low_importance: read["flags"].as_u64().unwrap_or(0) & IS_MENTION_LOW_IMPORTANCE
                        != 0,
                };
                state.read_states.insert(read["id"].string(), read_state);
            }
        }
        for settings in versioned(&ready["user_guild_settings"]) {
            state
                .settings
                .insert(settings["guild_id"].string(), Settings::from_json(settings));
        }
        state
    }

    /// Whether the channel is muted, directly, through its category (or a
    /// thread's channel and that one's category), or through its guild.
    fn is_muted(&self, id: &str, channel: &ChannelInfo, now: u64) -> bool {
        let Some(settings) = self
            .settings
            .get(channel.guild_id.as_deref().unwrap_or_default())
        else {
            return false;
        };
        if settings.muted.is_some_and(|m| m.active(now)) {
            return true;
        }
        let mut next = Some(id);
        while let Some(id) = next {
            if settings
                .muted_channels
                .get(id)
                .is_some_and(|m| m.active(now))
            {
                return true;
            }
            next = self.channels.get(id).and_then(|c| c.parent_id.as_deref());
        }
        false
    }

    /// Whether a message from someone else counts as a mention, as the
    /// official clients count them.
    /// <https://docs.discord.food/topics/read-state#channel-read-state-automations>
    fn counts_as_mention(&self, message: &Value, channel_id: &str, now: u64) -> bool {
        if message["author"]["id"]
            .as_str()
            .is_some_and(|author| self.blocked.contains(author) || self.ignored.contains(author))
        {
            return false;
        }
        let mentions_me = message["mentions"]
            .items()
            .any(|u| u["id"].as_str() == Some(&self.my_id));
        let Some(guild_id) = message["guild_id"].as_str() else {
            // Every DM message counts, unless the DM is muted.
            let muted = self
                .channels
                .get(channel_id)
                .is_some_and(|c| self.is_muted(channel_id, c, now));
            return message["type"] != RECIPIENT_REMOVE && (mentions_me || !muted);
        };
        let settings = self.settings.get(guild_id);
        let everyone =
            message["mention_everyone"] == true && !settings.is_some_and(|s| s.suppress_everyone);
        let my_roles = self.my_roles.get(guild_id);
        let role = !settings.is_some_and(|s| s.suppress_roles)
            && message["mention_roles"].items().any(|r| {
                my_roles.is_some_and(|mine| mine.contains(r.as_str().unwrap_or_default()))
            });
        mentions_me || everyone || role
    }

    /// Blocks and ignores from a full or partial relationship.
    fn update_relationship(&mut self, relationship: &Value) {
        let id = relationship["id"].string();
        if let Some(kind) = relationship["type"].as_u64() {
            toggle(&mut self.blocked, &id, kind == BLOCKED);
        }
        if let Some(ignored) = relationship["user_ignored"].as_bool() {
            toggle(&mut self.ignored, &id, ignored);
        }
    }

    fn add_user(&mut self, user: &Value) {
        if let Some(id) = user["id"].as_str() {
            let known = KnownUser {
                username: user["username"].string(),
                display_name: user["global_name"].opt_string(),
            };
            self.users.insert(id.to_owned(), known);
        }
    }

    fn add_guild(&mut self, guild: &Value) {
        let Some(guild_id) = guild["id"].opt_string() else {
            return;
        };
        // READY puts guild fields under `properties`; GUILD_CREATE may not.
        if let Some(name) = guild["properties"]["name"]
            .as_str()
            .or_else(|| guild["name"].as_str())
        {
            self.guild_names.insert(guild_id.clone(), name.to_owned());
        }
        for role in guild["roles"].items() {
            self.role_names
                .insert(role["id"].string(), role["name"].string());
        }
        for channel in guild["channels"].items().chain(guild["threads"].items()) {
            self.add_channel(channel, Some(guild_id.clone()));
        }
    }

    fn add_channel(&mut self, channel: &Value, guild_id: Option<String>) {
        let Some(id) = channel["id"].opt_string() else {
            return;
        };
        let kind = channel["type"]
            .as_u64()
            .or_else(|| self.channels.get(&id).map(|c| c.kind))
            .unwrap_or_default();
        if THREAD_TYPES.contains(&kind) {
            self.update_thread(&id, channel, guild_id.as_deref());
        }
        let name = match channel["name"].as_str().filter(|n| !n.is_empty()) {
            Some(name) if guild_id.is_some() => format!("#{name}"),
            Some(name) => name.to_owned(),
            None => self.dm_name(channel),
        };
        // Updates may leave out the last message ID.
        let last_message_id = self
            .channels
            .get(&id)
            .map_or(0, |c| c.last_message_id)
            .max(channel["last_message_id"].snowflake());
        let info = ChannelInfo {
            kind,
            name,
            guild_id,
            parent_id: channel["parent_id"].opt_string(),
            last_message_id,
        };
        self.channels.insert(id, info);
    }

    /// Keeps active threads current; archived ones drop out. Updates may be
    /// partial.
    fn update_thread(&mut self, id: &str, thread: &Value, guild_id: Option<&str>) {
        if thread["thread_metadata"]["archived"] == true {
            self.threads.remove(id);
            return;
        }
        let entry = self
            .threads
            .entry(id.to_owned())
            .or_insert_with(|| json!({}));
        if let (Some(entry), Some(fields)) = (entry.as_object_mut(), thread.as_object()) {
            entry.extend(fields.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        if let Some(guild_id) = guild_id {
            entry["guild_id"] = guild_id.into();
        }
    }

    /// Names a DM after its recipients (`recipient_ids` in READY).
    fn dm_name(&self, channel: &Value) -> String {
        let ids = channel["recipient_ids"]
            .items()
            .map(ValueExt::string)
            .chain(channel["recipients"].items().map(|u| u["id"].string()));
        ids.map(|id| match self.users.get(&id) {
            Some(user) => format!("@{}", user.username),
            None => id,
        })
        .collect::<Vec<_>>()
        .join(", ")
    }

    fn on_message(&mut self, message: &Value) {
        let channel_id = message["channel_id"].string();
        let message_id = message["id"].snowflake();
        self.add_user(&message["author"]);
        let channel = self.channels.entry(channel_id.clone()).or_insert_with(|| {
            let guild_id = message["guild_id"].opt_string();
            let name = if guild_id.is_some() {
                channel_id.clone()
            } else {
                format!("@{}", message["author"]["username"].string())
            };
            ChannelInfo {
                kind: if guild_id.is_some() { 0 } else { DM_TYPES[0] },
                name,
                guild_id,
                parent_id: None,
                last_message_id: 0,
            }
        });
        channel.last_message_id = channel.last_message_id.max(message_id);
        if let Some(thread) = self.threads.get_mut(&channel_id) {
            thread["message_count"] = (thread["message_count"].as_u64().unwrap_or(0) + 1).into();
            thread["last_message_id"] = message["id"].clone();
        }

        let from_me = message["author"]["id"].as_str() == Some(&self.my_id);
        let mention = !from_me && self.counts_as_mention(message, &channel_id, snowflake::now());
        let read = self.read_states.entry(channel_id).or_default();
        // Sending a message acknowledges the channel; a poll of yours ending
        // doesn't.
        if from_me && message["type"] != POLL_RESULT {
            *read = ReadState {
                last_acked_id: message_id,
                ..ReadState::default()
            };
        } else if mention {
            read.mention_count += 1;
            read.low_importance = false;
        }
    }

    /// If `text` (what follows a `<`) starts a `<@&role>` or `<#channel>`
    /// tag naming something known, its readable name and the text after it.
    fn mention_name<'t>(&self, text: &'t str) -> Option<(String, &'t str)> {
        let (rest, is_role) = text
            .strip_prefix("@&")
            .map(|rest| (rest, true))
            .or_else(|| text.strip_prefix('#').map(|rest| (rest, false)))?;
        let (id, after) = rest.split_once('>')?;
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let name = if is_role {
            format!("@{}", self.role_names.get(id)?)
        } else {
            self.channels.get(id)?.name.clone()
        };
        Some((name, after))
    }
}

fn toggle(set: &mut HashSet<String>, id: &str, on: bool) {
    if on {
        set.insert(id.to_owned());
    } else {
        set.remove(id);
    }
}

/// Entries of a READY "versioned array" (`{entries, partial, version}`),
/// which older payloads send as a plain array.
fn versioned(value: &Value) -> std::slice::Iter<'_, Value> {
    value.get("entries").unwrap_or(value).items()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_unread_users_and_names_from_gateway_events() {
        let live = Live::new();
        live.handle(
            "READY",
            &json!({
                "user": {"id": "1"},
                "users": [{"id": "2", "username": "bob"}],
                "guilds": [{"id": "10", "properties": {"name": "G"}, "channels": [
                    {"id": "100", "name": "general", "last_message_id": "500"},
                    {"id": "101", "name": "quiet", "last_message_id": "600"},
                ]}],
                "private_channels": [{"id": "200", "type": 1, "recipient_ids": ["2"], "last_message_id": "700"}],
                "read_state": {"entries": [
                    {"id": "100", "last_message_id": "400", "mention_count": 0},
                    {"id": "101", "last_message_id": "500"},
                    {"id": "200", "last_message_id": "700"},
                ]},
                "user_guild_settings": {"entries": [
                    {"guild_id": "10", "channel_overrides": [{"channel_id": "101", "muted": true}]},
                ]},
            }),
        );
        let names = |unread: Vec<Unread>| unread.into_iter().map(|u| u.name).collect::<Vec<_>>();
        assert_eq!(names(live.unread(false)), ["#general"]);
        assert_eq!(live.unread(true).len(), 2);

        // A DM mention makes the DM unread and sorts it first.
        live.handle(
            "MESSAGE_CREATE",
            &json!({"id": "800", "channel_id": "200", "author": {"id": "2", "username": "bob"}, "mentions": [{"id": "1"}]}),
        );
        let unread = live.unread(false);
        assert_eq!((unread[0].name.as_str(), unread[0].mentions), ("@bob", 1));

        live.handle(
            "MESSAGE_ACK",
            &json!({"channel_id": "200", "message_id": "800"}),
        );
        assert_eq!(names(live.unread(false)), ["#general"]);
        assert_eq!(live.find_known_users("BO")[0].id, "2");

        live.handle(
            "GUILD_ROLE_CREATE",
            &json!({"guild_id": "10", "role": {"id": "55", "name": "Miners"}}),
        );
        assert_eq!(
            live.resolve_mentions("hey <@&55> see <#100>, not <@&99> or <3"),
            "hey @Miners see #general, not <@&99> or <3"
        );
    }

    #[test]
    fn follows_mutes_and_mention_rules() {
        let live = Live::new();
        live.handle(
            "READY",
            &json!({
                "user": {"id": "1"},
                "guilds": [{"id": "10", "properties": {"name": "G"}, "channels": [
                    {"id": "90", "name": "cat", "type": 4},
                    {"id": "100", "name": "in-cat", "parent_id": "90", "last_message_id": "500"},
                    {"id": "101", "name": "big", "last_message_id": "400"},
                ]}],
                "merged_members": [[{"user_id": "1", "roles": ["77"]}]],
                "read_state": {"entries": [
                    {"id": "100", "last_message_id": "400"},
                    {"id": "101", "last_message_id": "400"},
                ]},
                "user_guild_settings": {"entries": [
                    {"guild_id": "10", "suppress_everyone": true, "channel_overrides": [
                        {"channel_id": "90", "muted": true, "mute_config": null},
                    ]},
                ]},
            }),
        );
        let names = || {
            live.unread(false)
                .into_iter()
                .map(|u| u.name)
                .collect::<Vec<_>>()
        };
        // Muted through its category.
        assert_eq!(names(), Vec::<String>::new());

        // A large guild reports new messages as passive updates.
        live.handle(
            "PASSIVE_UPDATE_V2",
            &json!({"guild_id": "10", "updated_channels": [{"id": "101", "last_message_id": "600"}]}),
        );
        assert_eq!(names(), ["#big"]);

        // A mute that already ended doesn't count.
        live.handle(
            "USER_GUILD_SETTINGS_UPDATE",
            &json!({"guild_id": "10", "suppress_everyone": true, "channel_overrides": [
                {"channel_id": "90", "muted": true, "mute_config": {"end_time": "2020-01-01T00:00:00+00:00"}},
            ]}),
        );
        assert_eq!(names().len(), 2);

        // Suppressed @everyone doesn't count; a mention of the user's role does.
        let message = |id: &str, extra: Value| {
            let mut message =
                json!({"id": id, "channel_id": "101", "guild_id": "10", "author": {"id": "2"}});
            message
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            live.handle("MESSAGE_CREATE", &message);
        };
        message("700", json!({"mention_everyone": true}));
        message("701", json!({"mention_roles": ["77"]}));
        let big = |live: &Live| {
            live.unread(false)
                .into_iter()
                .find(|u| u.name == "#big")
                .unwrap()
                .mentions
        };
        assert_eq!(big(&live), 1);

        // An ack without mention_count keeps it.
        live.handle(
            "MESSAGE_ACK",
            &json!({"channel_id": "101", "message_id": "650"}),
        );
        assert_eq!(big(&live), 1);
    }

    #[test]
    fn skips_ignored_authors_low_importance_counts_and_own_poll_results() {
        let live = Live::new();
        live.handle(
            "READY",
            &json!({
                "user": {"id": "1"},
                "relationships": [{"id": "3", "type": 1, "user_ignored": true, "user": {"id": "3", "username": "loud"}}],
                "private_channels": [
                    {"id": "200", "type": 1, "recipient_ids": ["2"], "last_message_id": "700"},
                    {"id": "201", "type": 1, "recipient_ids": ["3"], "last_message_id": "400"},
                ],
                "read_state": {"entries": [
                    {"id": "200", "last_message_id": "600", "mention_count": 3, "flags": 4},
                    {"id": "201", "last_message_id": "400"},
                ]},
            }),
        );
        let mentions = |id: &str| {
            live.unread(true)
                .into_iter()
                .find(|u| u.channel_id == id)
                .map(|u| u.mentions)
        };
        // Counted only because of "notify on all messages": not pings.
        assert_eq!(
            mentions("200"),
            Some(0),
            "low-importance count shown as pings"
        );

        // An ignored user's DM is unread but doesn't count as a mention.
        live.handle(
            "MESSAGE_CREATE",
            &json!({"id": "800", "channel_id": "201", "author": {"id": "3"}}),
        );
        assert_eq!(mentions("201"), Some(0), "ignored author counted");
        live.handle(
            "RELATIONSHIP_UPDATE",
            &json!({"id": "3", "user_ignored": false}),
        );
        live.handle(
            "MESSAGE_CREATE",
            &json!({"id": "801", "channel_id": "201", "author": {"id": "3"}}),
        );
        assert_eq!(mentions("201"), Some(1), "unignored author not counted");

        // The results of the user's own poll don't mark the DM read.
        live.handle(
            "MESSAGE_CREATE",
            &json!({"id": "802", "channel_id": "201", "type": 46, "author": {"id": "1"}}),
        );
        assert_eq!(
            mentions("201"),
            Some(1),
            "own poll result acked the channel"
        );
    }

    #[tokio::test]
    async fn reports_rate_limited_member_search() {
        let live = Live::new();
        let search = live.query_members("10", "bo");
        let answer = async {
            let command = live
                .command_rx
                .lock()
                .await
                .recv()
                .await
                .expect("command sent");
            live.handle(
                "RATE_LIMITED",
                &json!({"opcode": 8, "retry_after": 12.5, "meta": {"guild_id": "10", "nonce": command["d"]["nonce"]}}),
            );
        };
        let (result, ()) = tokio::join!(search, answer);
        let error = result.err().expect("rate-limited search succeeded");
        assert_eq!(
            error.to_string(),
            "Discord limits member searches per server; retry in 12s"
        );
    }

    /// Answers to what tools sent are pushed; the user's own messages,
    /// forwards and other channels' messages aren't.
    #[test]
    fn pushes_feedback_only_for_followed_messages_and_threads() {
        let live = Live::new();
        live.handle(
            "READY",
            &json!({
                "user": {"id": "1"},
                "guilds": [{"id": "10", "properties": {"name": "G"}, "channels": [
                    {"id": "100", "type": 0, "name": "general"},
                ], "threads": [{"id": "300", "type": 11, "parent_id": "100", "name": "old"}]}],
            }),
        );
        live.follow("100", "500");
        live.follow_post("400");
        let message = |id: &str, channel: &str, author: &str, reference: Value| {
            json!({"id": id, "channel_id": channel, "type": 0, "content": format!("m{id}"),
                   "author": {"id": author, "username": "bob"}, "message_reference": reference})
        };
        for m in [
            message("601", "100", "2", json!({"message_id": "500"})),
            message("602", "100", "2", json!({"message_id": "500", "type": 1})),
            message("603", "100", "2", Value::Null),
            message("604", "400", "2", Value::Null),
            message("605", "400", "1", Value::Null),
            message("606", "300", "2", Value::Null),
        ] {
            live.handle("MESSAGE_CREATE", &m);
        }
        let mut rx = live.feedback_rx.try_lock().unwrap();
        let first = rx.try_recv().unwrap();
        assert_eq!(first["content"], "m601");
        assert_eq!(first["meta"]["in_reply_to"], "500");
        assert_eq!(first["meta"]["channel"], "#general");
        assert_eq!(first["meta"]["guild"], "G");
        assert_eq!(rx.try_recv().unwrap()["content"], "m604");
        assert!(rx.try_recv().is_err(), "unexpected feedback");
    }

    /// A guild's thread sync replaces its active threads; archiving drops one.
    #[test]
    fn keeps_active_threads_from_sync_and_updates() {
        let live = Live::new();
        live.handle(
            "READY",
            &json!({"user": {"id": "1"}, "guilds": [{"id": "10", "threads": [
                {"id": "300", "type": 11, "parent_id": "100", "name": "gone"},
            ]}]}),
        );
        live.handle("THREAD_LIST_SYNC", &json!({"guild_id": "10", "threads": [
            {"id": "301", "type": 11, "parent_id": "100", "name": "a", "last_message_id": "900"},
            {"id": "302", "type": 11, "parent_id": "100", "name": "b"},
            {"id": "303", "type": 11, "parent_id": "101", "name": "other"},
        ]}));
        live.handle(
            "MESSAGE_CREATE",
            &json!({"id": "950", "channel_id": "302", "author": {"id": "2"}}),
        );
        live.handle(
            "THREAD_UPDATE",
            &json!({"id": "301", "guild_id": "10", "type": 11,
            "thread_metadata": {"archived": true}}),
        );
        let names: Vec<Value> = live
            .active_threads("100")
            .iter()
            .map(|t| t["name"].clone())
            .collect();
        assert_eq!(names, [json!("b")]);
        assert_eq!(live.active_threads("100")[0]["message_count"], 1);
    }
}
