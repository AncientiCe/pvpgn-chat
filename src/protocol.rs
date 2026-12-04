//! Parsing of PvPGN chat-gateway ("bot protocol") lines into typed events.
//!
//! Line formats follow PvPGN's `bnetd/message.cpp`, e.g.
//! `1005 TALK <name> <flags:04x> "<text>"`. This module has no UI code so any
//! front end can reuse it.

/// One event coming from the server, already parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerEvent {
    /// A user present in the channel (1001), or a flags update (1009).
    User {
        name: String,
        flags: UserFlags,
        /// Product code from the `[W3XP]` tag, when the line has one.
        product: Option<String>,
    },
    Join {
        name: String,
        flags: UserFlags,
        product: Option<String>,
    },
    Leave {
        name: String,
    },
    /// Someone whispered to us.
    Whisper {
        from: String,
        text: String,
    },
    /// Echo of a whisper we sent.
    WhisperSent {
        to: String,
        text: String,
    },
    Talk {
        from: String,
        text: String,
    },
    Emote {
        from: String,
        text: String,
    },
    Broadcast {
        text: String,
    },
    /// We entered a channel; the user list is about to be resent.
    Channel {
        name: String,
    },
    ChannelTopic {
        channel: String,
        topic: String,
    },
    /// One line of `/friends list` output.
    FriendEntry(Friend),
    /// Reply to `/away`.
    Away {
        away: bool,
    },
    /// Reply to `/dnd`.
    Dnd {
        dnd: bool,
    },
    Info {
        text: String,
    },
    Error {
        text: String,
    },
    /// Keep-alive from the server; nothing to show.
    Null,
    /// A known code whose arguments could not be parsed.
    Malformed {
        line: String,
    },
    /// A code this client does not handle.
    Unknown {
        line: String,
    },
    /// The connection ended (server closed it or a read failed).
    Disconnected {
        reason: String,
    },
}

/// The 4-digit hex flags field of USER/JOIN lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UserFlags(pub u32);

impl UserFlags {
    pub const BLIZZARD: u32 = 0x01;
    pub const OPERATOR: u32 = 0x02;
    pub const SPEAKER: u32 = 0x04;
    pub const ADMIN: u32 = 0x08;
    pub const NO_UDP: u32 = 0x10;
    pub const SQUELCHED: u32 = 0x20;
    pub const GUEST: u32 = 0x40;

    pub fn parse(hex: &str) -> Self {
        UserFlags(u32::from_str_radix(hex.trim(), 16).unwrap_or(0))
    }

    pub fn has(self, bit: u32) -> bool {
        self.0 & bit != 0
    }

    /// PvPGN gives server and channel admins the 0x01 icon, operators 0x08
    /// and temporary operators 0x02 (`channel.cpp`).
    pub fn role(self) -> crate::chat::UserRole {
        use crate::chat::UserRole;
        if self.has(Self::BLIZZARD) {
            UserRole::Admin
        } else if self.has(Self::ADMIN) || self.has(Self::OPERATOR) {
            UserRole::Moderator
        } else {
            UserRole::User
        }
    }
}

/// One friend from `/friends list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Friend {
    pub name: String,
    /// Friendship is mutual (they listed us too); only then does the server
    /// reveal where they are.
    pub mutual: bool,
    pub online: bool,
    /// Where they are, e.g. `in channel W3`, as the server worded it.
    pub status: String,
}

/// Parse a `/friends list` entry such as `1: Bob, offline` or
/// `2: *Ann, in channel W3, using Warcraft III`.
pub fn parse_friend(text: &str) -> Option<Friend> {
    let (num, rest) = text.split_once(": ")?;
    if num.is_empty() || !num.trim().chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (name, status) = match rest.split_once(", ") {
        Some((n, s)) => (n, s.trim()),
        None => (rest, ""),
    };
    let (mutual, name) = match name.strip_prefix('*') {
        Some(n) => (true, n),
        None => (false, name),
    };
    let name = name.split_whitespace().next()?.to_string();
    // PvPGN pads the status with ",," and double spaces; tidy it.
    let status = status
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let lower = status.to_lowercase();
    let online = !(lower.is_empty() || lower.starts_with("offline"));
    Some(Friend {
        name,
        mutual,
        online,
        status,
    })
}

/// Product code from a `[W3XP]` tag.
fn product_tag(rest: &str) -> Option<String> {
    let tag = rest.trim().strip_prefix('[')?.split(']').next()?.trim();
    (!tag.is_empty()).then(|| tag.to_string())
}

/// A short label for a product code, e.g. `TFT` for `W3XP`.
pub fn product_label(code: &str) -> &str {
    match code {
        "W3XP" => "TFT",
        "WAR3" => "RoC",
        "SEXP" => "BW",
        "STAR" | "SSHR" | "JSTR" => "SC",
        "W2BN" => "W2",
        "D2XP" => "LoD",
        "D2DV" => "D2",
        "DRTL" | "DSHR" => "D1",
        "CHAT" | "TAHC" => "Chat",
        other => other,
    }
}

/// The full product name for a product code.
pub fn product_name(code: &str) -> &str {
    match code {
        "W3XP" => "Warcraft III: The Frozen Throne",
        "WAR3" => "Warcraft III: Reign of Chaos",
        "SEXP" => "StarCraft: Brood War",
        "STAR" | "SSHR" | "JSTR" => "StarCraft",
        "W2BN" => "Warcraft II Battle.net Edition",
        "D2XP" => "Diablo II: Lord of Destruction",
        "D2DV" => "Diablo II",
        "DRTL" | "DSHR" => "Diablo",
        "CHAT" | "TAHC" => "Chat client",
        other => other,
    }
}

/// Remove one pair of surrounding double quotes, if present.
fn unquote(s: &str) -> String {
    let s = s.trim();
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(s)
        .to_string()
}

/// Parse one protocol line (without the trailing `\r\n`).
pub fn parse_line(line: &str) -> ServerEvent {
    let mut parts = line.splitn(3, ' ');
    let code = parts.next().unwrap_or("");
    // The second token repeats the type as text; we dispatch on the numeric code.
    let _kind = parts.next();
    let args = parts.next().unwrap_or("");

    let malformed = || ServerEvent::Malformed {
        line: line.to_string(),
    };
    // `<name> <flags> [rest]`
    let name_flags_rest = || {
        let mut it = args.splitn(3, ' ');
        match (it.next(), it.next()) {
            (Some(name), Some(flags)) if !name.is_empty() => {
                Some((name.to_string(), flags.to_string(), it.next().unwrap_or("")))
            }
            _ => None,
        }
    };

    match code {
        "1001" | "1009" => match name_flags_rest() {
            Some((name, flags, tag)) => ServerEvent::User {
                name,
                flags: UserFlags::parse(&flags),
                product: product_tag(tag),
            },
            None => malformed(),
        },
        "1002" => match name_flags_rest() {
            Some((name, flags, tag)) => ServerEvent::Join {
                name,
                flags: UserFlags::parse(&flags),
                product: product_tag(tag),
            },
            None => malformed(),
        },
        "1003" => match args.split(' ').next() {
            Some(name) if !name.is_empty() => ServerEvent::Leave {
                name: name.to_string(),
            },
            _ => malformed(),
        },
        "1004" | "1005" | "1010" | "1023" => match name_flags_rest() {
            Some((name, _flags, text)) => {
                let text = unquote(text);
                match code {
                    "1004" => ServerEvent::Whisper { from: name, text },
                    "1005" => ServerEvent::Talk { from: name, text },
                    "1010" => ServerEvent::WhisperSent { to: name, text },
                    _ => ServerEvent::Emote { from: name, text },
                }
            }
            None => malformed(),
        },
        "1006" => ServerEvent::Broadcast {
            text: unquote(args),
        },
        "1007" => ServerEvent::Channel {
            name: unquote(args),
        },
        "1013" => ServerEvent::Error {
            text: "Channel is full".into(),
        },
        "1014" => ServerEvent::Error {
            text: "Channel does not exist".into(),
        },
        "1015" => ServerEvent::Error {
            text: "Channel is restricted".into(),
        },
        "1018" => {
            let text = unquote(args);
            // e.g. `W3 topic: You can now .pub and .gopub from channel`
            match text.find(" topic: ") {
                Some(i) => ServerEvent::ChannelTopic {
                    channel: text[..i].trim().to_string(),
                    topic: text[i + " topic: ".len()..].trim().to_string(),
                },
                None => info_event(text),
            }
        }
        "1019" => ServerEvent::Error {
            text: unquote(args),
        },
        "2000" => ServerEvent::Null,
        _ => ServerEvent::Unknown {
            line: line.to_string(),
        },
    }
}

/// Recognise structured replies inside INFO text.
fn info_event(text: String) -> ServerEvent {
    match text.trim() {
        "You are now marked as being away." | "You are now marked as away." => {
            return ServerEvent::Away { away: true }
        }
        "You are no longer marked as away." => return ServerEvent::Away { away: false },
        "Do Not Disturb mode engaged." => return ServerEvent::Dnd { dnd: true },
        "Do Not Disturb mode canceled." | "Do Not Disturb mode cancelled." => {
            return ServerEvent::Dnd { dnd: false }
        }
        _ => {}
    }
    match parse_friend(&text) {
        Some(f) => ServerEvent::FriendEntry(f),
        None => ServerEvent::Info { text },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_user_with_flags_and_tag() {
        assert_eq!(
            parse_line("1001 USER Bob 0010 [W3XP]"),
            ServerEvent::User {
                name: "Bob".into(),
                flags: UserFlags(0x10),
                product: Some("W3XP".into()),
            }
        );
        assert_eq!(
            parse_line("1009 USER Bob 0002"),
            ServerEvent::User {
                name: "Bob".into(),
                flags: UserFlags(0x02),
                product: None,
            }
        );
    }

    #[test]
    fn parses_talk_and_strips_flags_and_quotes() {
        assert_eq!(
            parse_line("1005 TALK Bob 0000 \"hello \"there\"\""),
            ServerEvent::Talk {
                from: "Bob".into(),
                text: "hello \"there\"".into()
            }
        );
    }

    #[test]
    fn parses_whispers_and_emote() {
        assert_eq!(
            parse_line("1004 WHISPER Bob 0000 \"psst\""),
            ServerEvent::Whisper {
                from: "Bob".into(),
                text: "psst".into()
            }
        );
        assert_eq!(
            parse_line("1010 WHISPER Bob 0000 \"hi\""),
            ServerEvent::WhisperSent {
                to: "Bob".into(),
                text: "hi".into()
            }
        );
        assert_eq!(
            parse_line("1023 EMOTE Bob 0000 \"waves\""),
            ServerEvent::Emote {
                from: "Bob".into(),
                text: "waves".into()
            }
        );
    }

    #[test]
    fn parses_topic_and_plain_info() {
        assert_eq!(
            parse_line("1018 INFO \"W3 topic: no need for whisper\""),
            ServerEvent::ChannelTopic {
                channel: "W3".into(),
                topic: "no need for whisper".into()
            }
        );
        assert_eq!(
            parse_line("1018 INFO \"hello\""),
            ServerEvent::Info {
                text: "hello".into()
            }
        );
    }

    #[test]
    fn parses_friends_and_status_replies() {
        assert_eq!(
            parse_friend("1: Bob, offline"),
            Some(Friend {
                name: "Bob".into(),
                mutual: false,
                online: false,
                status: "offline".into()
            })
        );
        let ann = parse_friend("2: *Ann, in channel W3").unwrap();
        assert!(ann.mutual && ann.online);
        assert_eq!(ann.name, "Ann");
        assert_eq!(parse_friend("12:30 is the time"), None);
        assert_eq!(
            parse_line("1018 INFO \"Do Not Disturb mode engaged.\""),
            ServerEvent::Dnd { dnd: true }
        );
        assert_eq!(UserFlags::parse("0010").role(), crate::chat::UserRole::User);
        assert_eq!(
            UserFlags::parse("0001").role(),
            crate::chat::UserRole::Admin
        );
        assert_eq!(
            UserFlags::parse("0008").role(),
            crate::chat::UserRole::Moderator
        );
        let bob = parse_friend(r#"3: *bob, in channel "Chat",,  using Warcraft III"#).unwrap();
        assert_eq!(bob.status, r#"in channel "Chat", using Warcraft III"#);
        assert_eq!(parse_friend("1:  bob, offline").unwrap().name, "bob");
        assert_eq!(product_label("W3XP"), "TFT");
    }

    #[test]
    fn parses_channel_name() {
        assert_eq!(
            parse_line("1007 CHANNEL \"W3\""),
            ServerEvent::Channel { name: "W3".into() }
        );
    }

    #[test]
    fn missing_args_are_malformed_not_panics() {
        assert!(matches!(
            parse_line("1002 JOIN"),
            ServerEvent::Malformed { .. }
        ));
        assert!(matches!(
            parse_line("1004 WHISPER Bob"),
            ServerEvent::Malformed { .. }
        ));
        assert!(matches!(parse_line(""), ServerEvent::Unknown { .. }));
        assert_eq!(parse_line("2000 NULL"), ServerEvent::Null);
    }
}
