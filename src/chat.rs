//! Chat state: the channel, whisper conversations, members and friends,
//! updated from [`ServerEvent`]s.
//!
//! No UI code lives here; front ends read this state and render it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};

use crate::protocol::{Friend, ServerEvent, UserFlags};

/// Longest message the input box accepts; longer text is split into
/// several lines (see [`crate::flood::split_outgoing`]).
pub const MAX_MESSAGE_LEN: usize = 480;

/// Messages kept per conversation before the oldest are dropped.
const MAX_MESSAGES: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    /// Someone talking in the channel.
    Talk,
    /// A line we sent.
    Own,
    Whisper,
    Emote,
    JoinLeave,
    Info,
    System,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub kind: MessageKind,
    /// Who said it, for talk/whisper/emote/own lines.
    pub author: Option<String>,
    pub text: String,
    /// Unix seconds.
    pub timestamp: u64,
    /// For whispers: the other person (sender of an incoming whisper,
    /// recipient of one we sent). Replies go back to them with `/w`.
    pub peer: Option<String>,
}

impl ChatMessage {
    fn new(kind: MessageKind, author: Option<&str>, text: impl Into<String>) -> Self {
        Self {
            kind,
            author: author.map(str::to_string),
            text: text.into(),
            timestamp: now_secs(),
            peer: None,
        }
    }

    /// The line as one string, as shown in plain-text views and copied to the clipboard.
    pub fn display_text(&self) -> String {
        match (&self.kind, &self.author) {
            (MessageKind::Talk | MessageKind::Own, Some(a)) => format!("{a}: {}", self.text),
            (MessageKind::Emote, Some(a)) => format!("{a} {}", self.text),
            (MessageKind::Whisper, _) => match (&self.peer, &self.author) {
                (Some(peer), Some(a)) if a == peer => format!("{peer} whispers: {}", self.text),
                (Some(peer), _) => format!("You whisper to {peer}: {}", self.text),
                _ => self.text.clone(),
            },
            _ => self.text.clone(),
        }
    }

    /// Whether this is something a person said (counts as unread).
    pub fn is_speech(&self) -> bool {
        matches!(
            self.kind,
            MessageKind::Talk | MessageKind::Whisper | MessageKind::Emote
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UserRole {
    User,
    Moderator,
    Admin,
}

impl UserRole {
    pub fn label(self) -> &'static str {
        match self {
            UserRole::Admin => "Administrator",
            UserRole::Moderator => "Channel operator",
            UserRole::User => "Member",
        }
    }
}

/// Someone in the current channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub flags: UserFlags,
    /// Product code from the user line, e.g. `W3XP`.
    pub product: Option<String>,
}

impl Member {
    pub fn role(&self) -> UserRole {
        self.flags.role()
    }
}

/// Which conversation a message belongs to or the user is looking at.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConvKey {
    Channel,
    /// A whisper conversation, keyed by the peer's lowercased name.
    Whisper(String),
}

impl ConvKey {
    pub fn whisper(peer: &str) -> Self {
        ConvKey::Whisper(peer.to_lowercase())
    }
}

/// A bounded message history with unread tracking.
#[derive(Debug, Default)]
pub struct Log {
    pub messages: VecDeque<ChatMessage>,
    /// How many old messages have been dropped from the front so far, so
    /// virtual lists can keep their row count in sync.
    pub dropped: u64,
    /// Speech lines that arrived while this conversation was not shown.
    pub unread: usize,
    /// Whether one of the unread lines mentions us or is a whisper.
    pub mentioned: bool,
    /// Absolute index (counting dropped lines) of the first unread line, for
    /// the "new messages" divider. Cleared when the user looks at it again.
    pub first_unread: Option<u64>,
}

impl Log {
    fn push(&mut self, msg: ChatMessage, visible: bool, highlight: bool) {
        if !visible && msg.is_speech() {
            if self.unread == 0 {
                self.first_unread = Some(self.dropped + self.messages.len() as u64);
            }
            self.unread += 1;
            self.mentioned |= highlight;
        }
        self.messages.push_back(msg);
        while self.messages.len() > MAX_MESSAGES {
            self.messages.pop_front();
            self.dropped += 1;
        }
    }

    /// Clear the unread count (the divider stays until [`Log::clear_divider`]).
    pub fn mark_read(&mut self) {
        self.unread = 0;
        self.mentioned = false;
    }

    pub fn clear_divider(&mut self) {
        self.first_unread = None;
    }

    /// Index into `messages` of the first unread line, if it is still kept.
    pub fn divider_index(&self) -> Option<usize> {
        let abs = self.first_unread?;
        abs.checked_sub(self.dropped).map(|i| i as usize)
    }
}

/// A private conversation with one person.
#[derive(Debug)]
pub struct WhisperThread {
    /// The peer's name as the server last spelled it.
    pub peer: String,
    pub log: Log,
    /// Unix seconds of the last line, for ordering.
    pub last_activity: u64,
}

/// Something worth telling the user about outside the transcript
/// (system notification, taskbar flash).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    Whisper {
        from: String,
        text: String,
    },
    Mention {
        from: String,
        text: String,
    },
    /// A friend or watched user logged on or off, or entered a game.
    Presence {
        text: String,
    },
    /// We were kicked out of a channel.
    Kicked {
        text: String,
    },
    /// A server-wide announcement (`/announce`, code 1006).
    Broadcast {
        text: String,
    },
}

#[derive(Debug)]
pub struct ChatState {
    /// Our own account name, used to highlight mentions.
    pub me: String,
    pub channel_log: Log,
    /// Whisper conversations, most recently active first.
    pub whispers: Vec<WhisperThread>,
    /// The conversation on screen.
    pub active: ConvKey,
    pub users: HashMap<String, Member>,
    pub channel: Option<String>,
    pub topic: Option<String>,
    /// Server-side friends list, as last reported by `/friends list`.
    pub friends: Vec<Friend>,
    /// Users squelched with `/squelch` this session (the server keeps the
    /// real list; it filters their lines before they reach us).
    pub ignored: HashSet<String>,
    /// Channels seen this session, most recent first, for quick switching.
    pub recent_channels: Vec<String>,
    pub connected: bool,
    pub away: bool,
    pub dnd: bool,
    /// Extra highlight words (lowercased), besides our name.
    pub highlight_words: Vec<String>,
    /// Set when the friends list changed on the server and should be
    /// fetched again with `/friends list`; the UI clears it.
    pub friends_stale: bool,
    /// Who kicked us, from the server's "<me> has been kicked by <op>" line,
    /// until our own LEAVE arrives.
    kicked_by: Option<String>,
    /// `/friends list` output being collected; it replaces [`ChatState::friends`]
    /// only once the list is complete, so a refresh never blanks the panel.
    pending_friends: Option<Vec<Friend>>,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl ChatState {
    pub fn new(me: impl Into<String>) -> Self {
        Self {
            me: me.into(),
            channel_log: Log::default(),
            whispers: Vec::new(),
            active: ConvKey::Channel,
            users: HashMap::new(),
            channel: None,
            topic: None,
            friends: Vec::new(),
            ignored: HashSet::new(),
            recent_channels: Vec::new(),
            connected: true,
            away: false,
            dnd: false,
            highlight_words: Vec::new(),
            friends_stale: false,
            kicked_by: None,
            pending_friends: None,
        }
    }

    /// The log for a conversation; an unknown whisper peer gives `None`.
    pub fn log(&self, key: &ConvKey) -> Option<&Log> {
        match key {
            ConvKey::Channel => Some(&self.channel_log),
            ConvKey::Whisper(k) => self
                .whispers
                .iter()
                .find(|t| t.peer.to_lowercase() == *k)
                .map(|t| &t.log),
        }
    }

    fn log_mut(&mut self, key: &ConvKey) -> Option<&mut Log> {
        match key {
            ConvKey::Channel => Some(&mut self.channel_log),
            ConvKey::Whisper(k) => self
                .whispers
                .iter_mut()
                .find(|t| t.peer.to_lowercase() == *k)
                .map(|t| &mut t.log),
        }
    }

    /// The log on screen (falls back to the channel).
    pub fn active_log(&self) -> &Log {
        self.log(&self.active).unwrap_or(&self.channel_log)
    }

    /// The whisper peer of the conversation on screen, if it is one.
    pub fn active_peer(&self) -> Option<&str> {
        match &self.active {
            ConvKey::Channel => None,
            ConvKey::Whisper(k) => self
                .whispers
                .iter()
                .find(|t| t.peer.to_lowercase() == *k)
                .map(|t| t.peer.as_str()),
        }
    }

    /// Show a conversation and mark it read. Opening a whisper conversation
    /// that does not exist yet creates it.
    pub fn open(&mut self, key: ConvKey, display_name: Option<&str>) {
        if let ConvKey::Whisper(k) = &key {
            if self.log(&key).is_none() {
                self.whispers.insert(
                    0,
                    WhisperThread {
                        peer: display_name.unwrap_or(k).to_string(),
                        log: Log::default(),
                        last_activity: now_secs(),
                    },
                );
            }
        }
        // Leaving a conversation drops its divider; arriving keeps it once.
        let previous = std::mem::replace(&mut self.active, key.clone());
        if previous != key {
            if let Some(log) = self.log_mut(&previous) {
                log.clear_divider();
            }
        }
        if let Some(log) = self.log_mut(&key) {
            log.mark_read();
        }
    }

    /// Close a whisper conversation; the channel cannot be closed.
    pub fn close_whisper(&mut self, key: &ConvKey) {
        if let ConvKey::Whisper(k) = key {
            self.whispers.retain(|t| t.peer.to_lowercase() != *k);
            if &self.active == key {
                self.active = ConvKey::Channel;
                self.channel_log.mark_read();
            }
        }
    }

    /// Total unread lines outside the conversation on screen.
    pub fn total_unread(&self) -> usize {
        self.channel_log.unread + self.whispers.iter().map(|t| t.log.unread).sum::<usize>()
    }

    /// Add a line to the channel log.
    pub fn push(&mut self, kind: MessageKind, author: Option<&str>, text: impl Into<String>) {
        self.push_to(&ConvKey::Channel, ChatMessage::new(kind, author, text));
    }

    /// Add a line to the conversation on screen (for local feedback).
    pub fn push_active(&mut self, kind: MessageKind, text: impl Into<String>) {
        let key = self.active.clone();
        self.push_to(&key, ChatMessage::new(kind, None, text));
    }

    fn push_to(&mut self, key: &ConvKey, msg: ChatMessage) {
        let visible = &self.active == key;
        let highlight = self.is_highlight(&msg);
        if let Some(log) = self.log_mut(key) {
            log.push(msg, visible, highlight);
        }
    }

    /// File a whisper in the peer's conversation (creating it) and echo it
    /// in the channel, as classic clients do.
    fn push_whisper(&mut self, author: &str, peer: &str, text: String) {
        let mut msg = ChatMessage::new(MessageKind::Whisper, Some(author), text);
        msg.peer = Some(peer.to_string());
        let key = ConvKey::whisper(peer);
        match self
            .whispers
            .iter()
            .position(|t| t.peer.to_lowercase() == peer.to_lowercase())
        {
            Some(i) => {
                let mut t = self.whispers.remove(i);
                t.peer = peer.to_string();
                t.last_activity = msg.timestamp;
                self.whispers.insert(0, t);
            }
            None => self.whispers.insert(
                0,
                WhisperThread {
                    peer: peer.to_string(),
                    log: Log::default(),
                    last_activity: msg.timestamp,
                },
            ),
        }
        self.push_to(&key, msg.clone());
        // The channel copy never counts as unread: the thread already does.
        self.channel_log.push(msg, true, false);
    }

    /// Record a line we just sent. Slash commands are not echoed: the server
    /// answers them itself (e.g. a whisper comes back as `WhisperSent`).
    pub fn record_sent(&mut self, line: &str) {
        if line.starts_with('/') {
            self.note_command(line);
            return;
        }
        let me = self.me.clone();
        self.push(MessageKind::Own, Some(&me), line);
    }

    /// Track state changes our own commands cause.
    fn note_command(&mut self, line: &str) {
        let mut words = line.split_whitespace();
        let cmd = words.next().unwrap_or("").to_lowercase();
        let arg = words.next();
        match (cmd.as_str(), arg) {
            ("/squelch" | "/ignore", Some(name)) => {
                self.ignored.insert(name.to_string());
            }
            ("/unsquelch" | "/unignore", Some(name)) => {
                self.ignored.remove(name);
            }
            ("/friends" | "/f", Some(sub))
                if sub.eq_ignore_ascii_case("list") || sub.eq_ignore_ascii_case("l") =>
            {
                self.pending_friends = Some(Vec::new());
            }
            _ => {}
        }
    }

    pub fn clear_active(&mut self) {
        let key = self.active.clone();
        if let Some(log) = self.log_mut(&key) {
            log.messages.clear();
            log.first_unread = None;
        }
    }

    /// Update state from one server event. Returns a [`Notice`] for events
    /// the user should hear about even when the window is in the background.
    pub fn apply(&mut self, event: ServerEvent) -> Option<Notice> {
        match event {
            ServerEvent::User {
                name,
                flags,
                product,
            } => {
                self.users.insert(name, Member { flags, product });
            }
            ServerEvent::Join {
                name,
                flags,
                product,
            } => {
                self.users.insert(name.clone(), Member { flags, product });
                self.push(
                    MessageKind::JoinLeave,
                    None,
                    format!("{name} joined the channel"),
                );
            }
            // PvPGN sends our own LEAVE when we are kicked, and leaves a bot
            // connection in no channel at all (channel.cpp).
            ServerEvent::Leave { name } if name.eq_ignore_ascii_case(&self.me) => {
                let channel = self.channel.take().unwrap_or_default();
                self.users.clear();
                self.topic = None;
                let text = match self.kicked_by.take() {
                    Some(by) => format!("You were kicked from {channel} by {by}."),
                    None => format!("You were kicked from {channel}."),
                };
                self.push(
                    MessageKind::Error,
                    None,
                    format!("{text} Click it under Channel to rejoin."),
                );
                return Some(Notice::Kicked { text });
            }
            ServerEvent::Leave { name } => {
                self.users.remove(&name);
                self.push(
                    MessageKind::JoinLeave,
                    None,
                    format!("{name} left the channel"),
                );
            }
            ServerEvent::Talk { from, text } => {
                if !self.ignored.contains(&from) {
                    let mention = self.mentions_me(&text).then(|| Notice::Mention {
                        from: from.clone(),
                        text: text.clone(),
                    });
                    self.push(MessageKind::Talk, Some(&from), text);
                    return mention;
                }
            }
            ServerEvent::Emote { from, text } => {
                if !self.ignored.contains(&from) {
                    self.push(MessageKind::Emote, Some(&from), text);
                }
            }
            ServerEvent::Whisper { from, text } => {
                if let Some(text) = self.presence_notice(&from, &text) {
                    self.push(MessageKind::Info, None, text.clone());
                    return Some(Notice::Presence { text });
                }
                if !self.ignored.contains(&from) {
                    self.push_whisper(&from.clone(), &from, text.clone());
                    return Some(Notice::Whisper { from, text });
                }
            }
            ServerEvent::WhisperSent { to, text } => {
                let me = self.me.clone();
                self.push_whisper(&me, &to, text);
            }
            ServerEvent::Broadcast { text } => {
                self.push(MessageKind::System, None, format!("Broadcast: {text}"));
                return Some(Notice::Broadcast { text });
            }
            ServerEvent::Channel { name } => {
                self.users.clear();
                self.topic = None;
                self.push(MessageKind::System, None, format!("Joined channel {name}"));
                self.recent_channels
                    .retain(|c| !c.eq_ignore_ascii_case(&name));
                self.recent_channels.insert(0, name.clone());
                self.recent_channels.truncate(8);
                self.channel = Some(name);
            }
            ServerEvent::ChannelTopic { channel, topic } => {
                self.channel = Some(channel);
                self.topic = Some(topic);
            }
            ServerEvent::FriendEntry(friend) => match self.pending_friends.as_mut() {
                Some(pending) => pending.push(friend),
                None => match self
                    .friends
                    .iter_mut()
                    .find(|f| f.name.eq_ignore_ascii_case(&friend.name))
                {
                    Some(f) => *f = friend,
                    None => self.friends.push(friend),
                },
            },
            ServerEvent::Away { away } => {
                self.away = away;
                self.push_active(
                    MessageKind::Info,
                    if away {
                        "You are now marked as away."
                    } else {
                        "You are no longer marked as away."
                    },
                );
            }
            ServerEvent::Dnd { dnd } => {
                self.dnd = dnd;
                self.push_active(
                    MessageKind::Info,
                    if dnd {
                        "Do Not Disturb is on: whispers are refused."
                    } else {
                        "Do Not Disturb is off."
                    },
                );
            }
            // Servers send blank INFO lines as spacers in their welcome text.
            ServerEvent::Info { text } if text.trim().is_empty() => {}
            ServerEvent::Info { text } => {
                if self.pending_friends.is_some() && is_friends_chrome(&text) {
                    if text.trim().starts_with("End of") {
                        self.friends = self.pending_friends.take().unwrap_or_default();
                    }
                    return None;
                }
                // Anything else ends the list; an unfinished one is dropped and
                // the previous list stays.
                self.pending_friends = None;
                if let Some(by) = kicked_by(&text, &self.me) {
                    self.kicked_by = Some(by);
                }
                if friends_changed(&text) {
                    self.friends_stale = true;
                }
                // Command replies go where the user typed the command.
                self.push_active(MessageKind::Info, text);
            }
            ServerEvent::Error { text } => self.push_active(MessageKind::Error, text),
            ServerEvent::Null => {}
            ServerEvent::Malformed { line } => {
                self.push(MessageKind::Error, None, format!("Malformed: {line}"))
            }
            ServerEvent::Unknown { line } => self.push(MessageKind::System, None, line),
            ServerEvent::Disconnected { reason } => {
                self.connected = false;
                // The roster is stale now; the server resends it after a reconnect.
                self.users.clear();
                let text = format!("Disconnected: {reason}");
                if self.active != ConvKey::Channel {
                    self.push_active(MessageKind::Error, text.clone());
                }
                self.push(MessageKind::Error, None, text);
            }
        }
        None
    }

    /// Members sorted by role (admins first), then case-insensitively by name.
    pub fn sorted_users(&self) -> Vec<(&str, &Member)> {
        let mut users: Vec<_> = self.users.iter().map(|(n, m)| (n.as_str(), m)).collect();
        users.sort_by(|a, b| {
            b.1.role()
                .cmp(&a.1.role())
                .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
        });
        users
    }

    fn mentions_me(&self, text: &str) -> bool {
        (!self.me.is_empty() && contains_word(text, &self.me))
            || self
                .highlight_words
                .iter()
                .any(|w| !w.is_empty() && contains_word(text, w))
    }

    /// PvPGN tells us about mutual friends and watched users with a whisper
    /// from them, e.g. `Your friend Bob has entered Eurobattle.net.`
    /// Returns the line to show instead of a whisper, updating the friend.
    fn presence_notice(&mut self, from: &str, text: &str) -> Option<String> {
        let is_friend = text.starts_with("Your friend ");
        if !is_friend && !text.starts_with("Watched user ") {
            return None;
        }
        if let Some(f) = self
            .friends
            .iter_mut()
            .find(|f| f.name.eq_ignore_ascii_case(from))
        {
            if text.contains(" has left ") && !text.contains(" game") {
                f.online = false;
                f.status = "offline".into();
            } else if text.contains(" has entered ") {
                f.online = true;
                if let Some(i) = text.find(" has entered ") {
                    f.status = format!("in {}", text[i + 13..].trim_end_matches('.'));
                }
            }
        }
        Some(text.to_string())
    }

    /// Whether a message should stand out: incoming whispers, and lines naming us.
    pub fn is_highlight(&self, msg: &ChatMessage) -> bool {
        match msg.kind {
            MessageKind::Whisper => msg.author.as_deref() != Some(self.me.as_str()),
            MessageKind::Talk | MessageKind::Emote => self.mentions_me(&msg.text),
            _ => false,
        }
    }

    pub fn is_friend(&self, name: &str) -> bool {
        self.friends
            .iter()
            .any(|f| f.name.eq_ignore_ascii_case(name))
    }

    /// Names for Tab completion: channel members, friends and whisper peers.
    pub fn known_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.users.keys().cloned().collect();
        names.extend(self.friends.iter().map(|f| f.name.clone()));
        names.extend(self.whispers.iter().map(|t| t.peer.clone()));
        names.sort_by_key(|n| n.to_lowercase());
        names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        names
    }
}

/// Header and footer lines PvPGN wraps around `/friends list` output:
/// `Your <server> - Friends List`, `=-=-=...`, `End of Friends List`.
fn is_friends_chrome(text: &str) -> bool {
    let t = text.trim();
    (t.starts_with("Your ") && t.contains("Friends List"))
        || t.starts_with("End of Friends List")
        || (!t.is_empty() && t.chars().all(|c| c == '=' || c == '-'))
}

/// The operator in `<me> has been kicked by <op>.` or `... by <op> (reason).`
fn kicked_by(text: &str, me: &str) -> Option<String> {
    let rest = text.trim().strip_prefix(me).or_else(|| {
        let n = me.len();
        let head = text.trim().get(..n)?;
        head.eq_ignore_ascii_case(me).then(|| &text.trim()[n..])
    })?;
    let by = rest.strip_prefix(" has been kicked by ")?;
    let name = by.split([' ', '(']).next()?.trim_end_matches('.');
    (!name.is_empty()).then(|| name.to_string())
}

/// Replies to `/friends add|del|promote|demote` that change the list.
fn friends_changed(text: &str) -> bool {
    let t = text.trim();
    (t.starts_with("Added ") && t.ends_with("to your friends list."))
        || (t.starts_with("Removed ") && t.ends_with("from your friends list."))
        || ((t.starts_with("Promoted ") || t.starts_with("Demoted "))
            && t.ends_with("friends list."))
        || t.ends_with("added you to his/her friends list.")
}

/// Case-insensitive whole-word search (so "me" does not match "meet").
fn contains_word(text: &str, word: &str) -> bool {
    let text = text.to_lowercase();
    let word = word.to_lowercase();
    let is_word_char = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(&word).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + word.len()..].chars().next();
        !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
    })
}

/// What to prefill the input with to reply to `msg`: `/w name ` for a
/// whisper (WC3 has no @-mentions), nothing for channel lines.
pub fn reply_prefix(msg: &ChatMessage) -> Option<String> {
    msg.peer.as_ref().map(|peer| format!("/w {peer} "))
}

/// Text to send for `input`, with a quote of `quoted` if any.
///
/// Quoting a whisper sends exactly `/w name <input>` back to that person
/// (no quote text, so bot commands like `.map` still work). Quoting a
/// channel line prefixes a short quote and sends it to the channel.
pub fn compose_outgoing(input: &str, quoted: Option<&ChatMessage>) -> String {
    let Some(q) = quoted else {
        return input.to_string();
    };

    if let Some(peer) = &q.peer {
        return whisper_line(peer, input);
    }

    const MAX_QUOTE: usize = 60;
    let mut excerpt: String = q.text.chars().take(MAX_QUOTE).collect();
    if q.text.chars().count() > MAX_QUOTE {
        excerpt.push_str("...");
    }
    let quote = format!(
        "[{} {}: \"{}\"]",
        q.author.as_deref().unwrap_or("?"),
        format_time(q.timestamp),
        excerpt
    );

    format!("{quote} {input}")
}

/// `/w peer input`, unless the input is already a command (then it is sent
/// as typed, so `/join` etc. still work from a whisper conversation).
pub fn whisper_line(peer: &str, input: &str) -> String {
    let prefix = format!("/w {peer} ");
    if input.to_lowercase().starts_with(&prefix.to_lowercase()) {
        return format!("{prefix}{}", &input[prefix.len()..]);
    }
    if input.starts_with('/') {
        return input.to_string();
    }
    format!("{prefix}{input}")
}

/// Chat commands offered by Tab completion and the command hints, with a
/// short description. All are plain PvPGN commands any user may run.
pub const COMMANDS: &[(&str, &str)] = &[
    ("/whisper", "<name> <text>  Private message (/w, /msg, /m)"),
    ("/reply", "<text>  Answer the last whisper (/r)"),
    ("/me", "<action>  Emote in the channel (/emote)"),
    ("/join", "<channel>  Switch channels (/j)"),
    ("/rejoin", "Leave and rejoin the channel"),
    ("/channels", "List public channels (/chs)"),
    ("/whois", "<name>  Where someone is (/where, /whereis)"),
    ("/whoami", "Where you are"),
    ("/stats", "<name> [game]  Wins, losses and level (/astat)"),
    ("/friends", "add|del|list|msg|promote|demote  Friends (/f)"),
    ("/clan", "Clan commands"),
    ("/away", "[message]  Toggle away status"),
    ("/dnd", "[message]  Toggle Do Not Disturb"),
    ("/squelch", "<name>  Ignore someone (/ignore)"),
    ("/unsquelch", "<name>  Stop ignoring (/unignore)"),
    ("/games", "List open games"),
    ("/users", "How many users are online"),
    ("/time", "Server time"),
    ("/news", "Server news"),
    ("/mail", "send|read|delete  Offline mail"),
    ("/ping", "Your latency to the server"),
    ("/watch", "<name>  Get told when someone logs in"),
    ("/unwatch", "<name>  Stop watching"),
    ("/topic", "[text]  Show or set the channel topic"),
    ("/kick", "<name>  Kick from the channel (operators)"),
    ("/ban", "<name>  Ban from the channel (operators)"),
    ("/unban", "<name>  Lift a channel ban (operators)"),
    ("/help", "[command]  Server help"),
];

/// Tab completion for the word ending at the end of `input`.
///
/// The first word completes against [`COMMANDS`] when it starts with `/`;
/// any other word completes against `names`. Returns every candidate whose
/// prefix matches (case-insensitively), in order; the caller cycles them.
pub fn completions(input: &str, names: &[String]) -> Vec<String> {
    let start = input.rfind(' ').map(|i| i + 1).unwrap_or(0);
    let word = &input[start..];
    if word.is_empty() {
        return Vec::new();
    }
    let lower = word.to_lowercase();
    let head = &input[..start];
    if start == 0 && word.starts_with('/') {
        COMMANDS
            .iter()
            .filter(|(c, _)| c.starts_with(&lower))
            .map(|(c, _)| format!("{c} "))
            .collect()
    } else {
        let at_start = head.trim().is_empty();
        names
            .iter()
            .filter(|n| n.to_lowercase().starts_with(&lower))
            .map(|n| {
                // A name alone at the start addresses someone: "Bob: ".
                let suffix = if at_start { ": " } else { " " };
                format!("{head}{n}{suffix}")
            })
            .collect()
    }
}

/// Common host-bot commands (GHost++ and its forks). Bots answer to `!` or,
/// on some servers, `.`; the hint uses whichever prefix the user typed.
pub const BOT_COMMANDS: &[(&str, &str)] = &[
    ("pub", "<game name>  Host a public game"),
    ("priv", "<game name>  Host a private game"),
    ("map", "<map>  Load a map for your next game"),
    ("gopub", "<game name>  Host a public game (Eurobattle)"),
    ("stats", "[name]  Player statistics"),
    ("statsdota", "[name]  DotA statistics"),
    ("ping", "Latency of players in the lobby"),
    ("sc", "Spoof check (whisper it to the host bot)"),
    ("autohost", "Auto-host settings (bot admins)"),
    ("version", "Bot version"),
];

/// Commands whose name starts with what the user typed so far, for the
/// hint list above the composer. Empty once a space is typed.
pub fn command_hints(input: &str) -> Vec<(String, &'static str)> {
    if input.contains(' ') {
        return Vec::new();
    }
    let lower = input.to_lowercase();
    if lower.starts_with('/') {
        return COMMANDS
            .iter()
            .filter(|(c, _)| c.starts_with(&lower))
            .map(|(c, d)| (c.to_string(), *d))
            .collect();
    }
    let Some(prefix) = lower.chars().next().filter(|c| *c == '!' || *c == '.') else {
        return Vec::new();
    };
    let typed = &lower[1..];
    BOT_COMMANDS
        .iter()
        .filter(|(c, _)| c.starts_with(typed))
        .map(|(c, d)| (format!("{prefix}{c}"), *d))
        .collect()
}

/// `HH:MM` in local time for a Unix timestamp.
pub fn format_time(timestamp: u64) -> String {
    match Local.timestamp_opt(timestamp as i64, 0).single() {
        Some(t) => t.format("%H:%M").to_string(),
        None => String::new(),
    }
}

/// Local calendar day for a Unix timestamp, for day separators.
pub fn day_key(timestamp: u64) -> Option<chrono::NaiveDate> {
    Local
        .timestamp_opt(timestamp as i64, 0)
        .single()
        .map(|t| t.date_naive())
}

/// "Today", "Yesterday" or e.g. "Monday, 1 December 2026".
pub fn day_label(timestamp: u64) -> String {
    let (Some(day), Some(today)) = (day_key(timestamp), day_key(now_secs())) else {
        return String::new();
    };
    if day == today {
        "Today".into()
    } else if today.pred_opt() == Some(day) {
        "Yesterday".into()
    } else {
        day.format("%A, %-d %B %Y").to_string()
    }
}

/// One or two uppercase initials for an avatar.
pub fn initials(name: &str) -> String {
    let mut words = name.split_whitespace();
    let first = words.next().and_then(|w| w.chars().next());
    let second = words.next().and_then(|w| w.chars().next());
    match (first, second) {
        (Some(a), Some(b)) => format!("{}{}", a.to_uppercase(), b.to_uppercase()),
        (Some(a), None) => a.to_uppercase().collect(),
        _ => "?".to_string(),
    }
}

/// A stable index in `0..palette_len` for coloring a user's name or avatar.
pub fn avatar_index(name: &str, palette_len: usize) -> usize {
    let hash = name
        .to_lowercase()
        .bytes()
        .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
    hash as usize % palette_len.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::parse_line;

    fn feed(state: &mut ChatState, lines: &[&str]) {
        for l in lines {
            state.apply(parse_line(l));
        }
    }

    #[test]
    fn channel_join_resets_users_and_tracks_roster() {
        let mut s = ChatState::new("me");
        feed(
            &mut s,
            &[
                "1007 CHANNEL \"W3\"",
                "1001 USER Alice 0001 [W3XP]",
                "1001 USER bob 0010 [W3XP]",
                "1002 JOIN Carl 0002 [W3XP]",
                "1003 LEAVE bob 0000",
            ],
        );
        assert_eq!(s.channel.as_deref(), Some("W3"));
        let roles: Vec<_> = s
            .sorted_users()
            .into_iter()
            .map(|(n, m)| (n, m.role()))
            .collect();
        assert_eq!(
            roles,
            vec![("Alice", UserRole::Admin), ("Carl", UserRole::Moderator)]
        );
        assert_eq!(s.users["Carl"].product.as_deref(), Some("W3XP"));
        assert_eq!(s.recent_channels, vec!["W3".to_string()]);
    }

    #[test]
    fn ignored_users_are_hidden_and_mentions_are_whole_words() {
        let mut s = ChatState::new("me");
        s.record_sent("/squelch troll");
        feed(
            &mut s,
            &[
                "1005 TALK troll 0000 \"spam\"",
                "1005 TALK Ann 0000 \"hi me\"",
                "1005 TALK Ann 0000 \"meet you there\"",
            ],
        );
        let log = &s.channel_log.messages;
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].display_text(), "Ann: hi me");
        assert!(s.is_highlight(&log[0]));
        assert!(!s.is_highlight(&log[1]));
    }

    #[test]
    fn mention_returns_a_notice() {
        let mut s = ChatState::new("Ice");
        let n = s.apply(parse_line("1005 TALK Ann 0000 \"gg ice!\""));
        assert_eq!(
            n,
            Some(Notice::Mention {
                from: "Ann".into(),
                text: "gg ice!".into()
            })
        );
    }

    #[test]
    fn friend_logon_whispers_become_presence_lines() {
        let mut s = ChatState::new("me");
        feed(&mut s, &["1018 INFO \"1: *Bob, offline\""]);
        let n = s.apply(parse_line(
            "1004 WHISPER Bob 0000 \"Your friend Bob has entered Eurobattle.net.\"",
        ));
        assert!(matches!(n, Some(Notice::Presence { .. })));
        assert!(
            s.whispers.is_empty(),
            "no whisper thread for a presence notice"
        );
        assert!(s.friends[0].online);
        s.apply(parse_line(
            "1004 WHISPER Bob 0000 \"Your friend Bob has left Eurobattle.net.\"",
        ));
        assert!(!s.friends[0].online);
    }

    #[test]
    fn being_kicked_leaves_no_channel_but_keeps_it_to_rejoin() {
        let mut s = ChatState::new("Me");
        feed(
            &mut s,
            &[
                "1007 CHANNEL \"W3\"",
                "1001 USER Me 0000 [CHAT]",
                "1001 USER Op 0008 [W3XP]",
                "1018 INFO \"Me has been kicked by Op.\"",
                "1003 LEAVE me 0000",
            ],
        );
        assert_eq!(s.channel, None);
        assert!(s.users.is_empty());
        assert_eq!(s.recent_channels, vec!["W3".to_string()]);
        let last = s.channel_log.messages.back().unwrap();
        assert!(last.text.starts_with("You were kicked from W3 by Op."));

        // Without the announcement the notice still says what happened.
        feed(&mut s, &["1007 CHANNEL \"W3\""]);
        let n = s.apply(parse_line("1003 LEAVE Me 0000"));
        assert_eq!(
            n,
            Some(Notice::Kicked {
                text: "You were kicked from W3.".into()
            })
        );
        assert_eq!(
            kicked_by("me has been kicked by Op (spam).", "Me"),
            Some("Op".into())
        );
    }

    #[test]
    fn broadcasts_raise_a_notice() {
        let mut s = ChatState::new("me");
        let n = s.apply(parse_line(
            "1006 _ \"Announcement from Admin: Server restart in 5 minutes\"",
        ));
        assert_eq!(
            n,
            Some(Notice::Broadcast {
                text: "Announcement from Admin: Server restart in 5 minutes".into()
            })
        );
        assert_eq!(
            s.channel_log.messages.back().unwrap().text,
            "Broadcast: Announcement from Admin: Server restart in 5 minutes"
        );
    }

    #[test]
    fn highlight_words_count_as_mentions() {
        let mut s = ChatState::new("me");
        s.highlight_words = vec!["dota".into()];
        let n = s.apply(parse_line("1005 TALK Ann 0000 \"anyone for DotA?\""));
        assert!(matches!(n, Some(Notice::Mention { .. })));
    }

    #[test]
    fn message_history_is_capped() {
        let mut s = ChatState::new("me");
        for i in 0..1100 {
            s.push(MessageKind::Info, None, i.to_string());
        }
        assert_eq!(s.channel_log.messages.len(), 1000);
        assert_eq!(s.channel_log.messages.front().unwrap().text, "100");
        assert_eq!(s.channel_log.dropped, 100);
    }

    #[test]
    fn whispers_get_their_own_conversation_with_unread_counts() {
        let mut s = ChatState::new("me");
        let notice = s.apply(parse_line("1004 WHISPER Bob 0000 \"want to scrim?\""));
        assert!(matches!(notice, Some(Notice::Whisper { .. })));
        assert_eq!(s.whispers.len(), 1);
        assert_eq!(s.whispers[0].peer, "Bob");
        assert_eq!(s.whispers[0].log.unread, 1);
        assert!(s.whispers[0].log.mentioned);
        // Also echoed in the channel, without counting twice.
        assert_eq!(s.channel_log.messages.len(), 1);
        assert_eq!(s.channel_log.unread, 0);
        assert_eq!(s.total_unread(), 1);

        s.open(ConvKey::whisper("bob"), None);
        assert_eq!(s.total_unread(), 0);
        assert_eq!(s.active_peer(), Some("Bob"));
        assert_eq!(s.active_log().divider_index(), Some(0));

        // Our reply lands in the same thread (case-insensitive peer).
        feed(&mut s, &["1010 WHISPER BOB 0000 \"sure\""]);
        assert_eq!(s.whispers.len(), 1);
        assert_eq!(s.whispers[0].log.messages.len(), 2);
        assert_eq!(s.whispers[0].log.unread, 0);

        // Channel talk while reading a whisper counts as unread there.
        feed(&mut s, &["1005 TALK Ann 0000 \"hi\""]);
        assert_eq!(s.channel_log.unread, 1);
        s.open(ConvKey::Channel, None);
        assert_eq!(s.total_unread(), 0);

        s.close_whisper(&ConvKey::whisper("Bob"));
        assert!(s.whispers.is_empty());
    }

    #[test]
    fn whispers_reply_and_quote_with_w_command() {
        let mut s = ChatState::new("me");
        feed(
            &mut s,
            &[
                "1004 WHISPER Bob 0000 \"want to scrim?\"",
                "1010 WHISPER Ann 0000 \"hi\"",
            ],
        );
        let incoming = &s.channel_log.messages[0];
        let outgoing = &s.channel_log.messages[1];
        assert_eq!(incoming.display_text(), "Bob whispers: want to scrim?");
        assert_eq!(outgoing.display_text(), "You whisper to Ann: hi");
        assert_eq!(reply_prefix(incoming).as_deref(), Some("/w Bob "));
        assert_eq!(reply_prefix(outgoing).as_deref(), Some("/w Ann "));
        assert_eq!(
            compose_outgoing(".map footmen", Some(incoming)),
            "/w Bob .map footmen"
        );
        // Typing the /w yourself does not double it.
        assert_eq!(
            compose_outgoing("/w Bob sure", Some(incoming)),
            "/w Bob sure"
        );
        // Other commands pass through from a whisper conversation.
        assert_eq!(whisper_line("Bob", "/join w3"), "/join w3");
    }

    #[test]
    fn friends_list_replaces_local_friends() {
        let mut s = ChatState::new("me");
        feed(&mut s, &["1018 INFO \"1: *Old, offline\""]);
        s.record_sent("/friends list");
        feed(&mut s, &["1018 INFO \"Your PvPGN - Friends List\""]);
        assert!(
            s.is_friend("old"),
            "old list stays until the refresh is complete"
        );
        feed(
            &mut s,
            &[
                "1018 INFO \"Your PvPGN - Friends List\"",
                "1018 INFO \"=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=\"",
                "1018 INFO \"1:  Bob, offline\"",
                "1018 INFO \"2: *Ann, in channel \"W3\",,  using Warcraft III Frozen Throne\"",
                "1018 INFO \"=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=-=\"",
                "1018 INFO \"End of Friends List\"",
            ],
        );
        // The next INFO line is shown again.
        feed(&mut s, &["1018 INFO \"Added Cid to your friends list.\""]);
        assert!(s.friends_stale);
        assert_eq!(s.channel_log.messages.len(), 1);
        assert_eq!(s.friends.len(), 2);
        assert!(
            !s.is_friend("old"),
            "the completed list replaces the old one"
        );
        assert!(s.is_friend("bob"));
        assert!(!s.friends[0].online);
        assert!(s.friends[1].online);
        assert_eq!(
            s.friends[1].status,
            "in channel \"W3\", using Warcraft III Frozen Throne"
        );
    }

    #[test]
    fn tab_completion() {
        let names = vec!["Alice".to_string(), "alan".to_string(), "Bob".to_string()];
        assert_eq!(completions("al", &names), vec!["Alice: ", "alan: "]);
        assert_eq!(completions("hi bo", &names), vec!["hi Bob "]);
        assert_eq!(completions("/jo", &names), vec!["/join "]);
        assert!(completions("hi ", &names).is_empty());
        assert_eq!(command_hints("/wh").len(), 3);
        assert!(command_hints("/w bob").is_empty());
        assert!(command_hints("hello").is_empty());
        assert_eq!(command_hints(".pu")[0].0, ".pub");
        assert_eq!(command_hints("!st").len(), 2);
    }

    #[test]
    fn helpers() {
        assert_eq!(initials("bob"), "B");
        assert_eq!(initials("big bob"), "BB");
        assert_eq!(initials(""), "?");
        assert_eq!(avatar_index("Bob", 8), avatar_index("bob", 8));
        assert!(contains_word("hey ice, gg", "Ice"));
        assert!(!contains_word("iceberg", "ice"));
        let q = ChatMessage {
            kind: MessageKind::Talk,
            author: Some("Ann".into()),
            text: "x".into(),
            timestamp: 0,
            peer: None,
        };
        let expected = format!("[Ann {}: \"x\"] ok", format_time(0));
        assert_eq!(compose_outgoing("ok", Some(&q)), expected);
        assert_eq!(reply_prefix(&q), None);
        assert_eq!(day_label(now_secs()), "Today");
    }
}
