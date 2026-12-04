//! Outgoing flood control, so the server never drops or disconnects us.
//!
//! PvPGN's defaults (`conf/bnetd.conf`, enforced in `connection.cpp`) count
//! each line as `ceil(len / 40)` units: 5 or more units inside 5 seconds and
//! the line is dropped ("Your message quota has been exceeded!"), 10 or more
//! and the connection is closed. Lines over 200 characters are refused
//! outright, and anything over 160 always costs 5 units, so it is refused too.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Characters per quota unit (`quota_wrapline`).
const WRAP: usize = 40;
/// Units allowed in the window; the server refuses at 5, so stay at 4.
const BUDGET: u32 = 4;
/// The quota window (`quota_time`), plus a little slack for latency.
const WINDOW: Duration = Duration::from_millis(5_300);
/// Longest line we send: 4 units.
pub const MAX_LINE: usize = 160;

/// Quota units the server charges for `line`.
pub fn units(line: &str) -> u32 {
    let len = line.chars().count().max(1);
    len.div_ceil(WRAP) as u32
}

/// Tracks what was sent recently and says when the next line may go.
#[derive(Debug, Default)]
pub struct FloodGate {
    sent: VecDeque<(Instant, u32)>,
}

impl FloodGate {
    pub fn new() -> Self {
        Self::default()
    }

    fn expire(&mut self, now: Instant) {
        while let Some((t, _)) = self.sent.front() {
            if now.duration_since(*t) >= WINDOW {
                self.sent.pop_front();
            } else {
                break;
            }
        }
    }

    /// How long to wait before `line` may be sent; zero means now.
    pub fn wait_for(&mut self, line: &str, now: Instant) -> Duration {
        self.expire(now);
        let cost = units(line).min(BUDGET);
        let mut used: u32 = self.sent.iter().map(|(_, u)| u).sum();
        if used + cost <= BUDGET {
            return Duration::ZERO;
        }
        // Wait until enough old lines leave the window.
        for (t, u) in &self.sent {
            used -= u;
            if used + cost <= BUDGET {
                return (*t + WINDOW).saturating_duration_since(now);
            }
        }
        Duration::ZERO
    }

    /// Note that `line` was sent at `now`.
    pub fn record(&mut self, line: &str, now: Instant) {
        self.sent.push_back((now, units(line)));
    }
}

/// Split one outgoing line into lines the server accepts (at most
/// [`MAX_LINE`] characters), breaking at spaces where possible.
///
/// A whisper (`/w name text`, also `/m`, `/msg`, `/whisper`) is split with
/// the command repeated on every piece; other commands are sent as typed.
pub fn split_outgoing(line: &str) -> Vec<String> {
    if line.chars().count() <= MAX_LINE {
        return vec![line.to_string()];
    }
    let (prefix, body) = match whisper_prefix(line) {
        Some(prefix) => (prefix.to_string(), &line[prefix.len()..]),
        None if line.starts_with('/') => return vec![line.to_string()],
        None => (String::new(), line),
    };
    let room = MAX_LINE.saturating_sub(prefix.chars().count()).max(20);
    wrap(body, room)
        .into_iter()
        .map(|piece| format!("{prefix}{piece}"))
        .collect()
}

/// `"/w name "` (with the trailing space) for a whisper command line.
fn whisper_prefix(line: &str) -> Option<&str> {
    let mut idx = 0;
    let mut parts = line.splitn(3, ' ');
    let cmd = parts.next()?;
    if !matches!(
        cmd.to_lowercase().as_str(),
        "/w" | "/m" | "/msg" | "/whisper"
    ) {
        return None;
    }
    idx += cmd.len() + 1;
    let name = parts.next()?;
    idx += name.len() + 1;
    parts.next()?;
    Some(&line[..idx])
}

/// Break `text` into pieces of at most `room` characters, at spaces when possible.
fn wrap(text: &str, room: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for word in text.split(' ') {
        let mut word = word.to_string();
        // A single word longer than the room is cut hard.
        while word.chars().count() > room {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            let head: String = word.chars().take(room).collect();
            word = word.chars().skip(room).collect();
            out.push(head);
        }
        let extra = if current.is_empty() { 0 } else { 1 };
        if current.chars().count() + extra + word.chars().count() > room {
            out.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(&word);
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_match_the_server() {
        assert_eq!(units(""), 1);
        assert_eq!(units("hi"), 1);
        assert_eq!(units(&"x".repeat(40)), 1);
        assert_eq!(units(&"x".repeat(41)), 2);
        assert_eq!(units(&"x".repeat(160)), 4);
    }

    #[test]
    fn gate_spaces_out_bursts() {
        let t0 = Instant::now();
        let mut gate = FloodGate::new();
        for _ in 0..4 {
            assert_eq!(gate.wait_for("hi", t0), Duration::ZERO);
            gate.record("hi", t0);
        }
        // The fifth short line in the window must wait for the first to expire.
        let wait = gate.wait_for("hi", t0);
        assert_eq!(wait, WINDOW);
        assert_eq!(gate.wait_for("hi", t0 + WINDOW), Duration::ZERO);
    }

    #[test]
    fn long_lines_are_split_and_whispers_keep_their_prefix() {
        let text = "word ".repeat(80);
        let pieces = split_outgoing(text.trim());
        assert!(pieces.len() >= 3);
        assert!(pieces.iter().all(|p| p.chars().count() <= MAX_LINE));
        assert_eq!(pieces.join(" "), text.trim());

        let w = format!("/w Bob {}", "a ".repeat(120).trim());
        let pieces = split_outgoing(&w);
        assert!(pieces.len() == 2);
        assert!(pieces.iter().all(|p| p.starts_with("/w Bob ")));
        assert!(pieces.iter().all(|p| p.chars().count() <= MAX_LINE));

        assert_eq!(split_outgoing("short"), vec!["short".to_string()]);
        let cmd = format!("/topic {}", "x".repeat(190));
        assert_eq!(split_outgoing(&cmd), vec![cmd.clone()]);
    }
}
