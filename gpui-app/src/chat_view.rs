//! Chat screen: conversation sidebar (channel, whispers, friends), message
//! transcript, composer and member list.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bnetchat::chat::{self, ChatMessage, ChatState, ConvKey, MessageKind, Notice, UserRole};
use bnetchat::flood::{self, FloodGate};
use bnetchat::protocol::{product_label, product_name, ServerEvent};
use bnetchat::session::Session;
use gpui_kit::component::avatar::Avatar;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::{settings, update_settings};

/// Consecutive lines from one author within this many seconds are grouped.
const GROUP_WINDOW_SECS: u64 = 5 * 60;
/// Seconds to wait before each automatic reconnect attempt.
const RECONNECT_DELAYS: &[u64] = &[3, 10, 30, 60];
/// Lines kept in the composer's Up/Down history.
const HISTORY_LEN: usize = 100;
/// How often the friends list is fetched again. PvPGN only announces mutual
/// friends logging on and off, so channel moves and non-mutual friends would
/// otherwise go stale. One short line, well inside the flood quota.
const FRIENDS_REFRESH: Duration = Duration::from_secs(60);

/// A member context-menu action, given the member's name.
type MemberAction = Box<dyn Fn(&mut ChatView, &str, &mut Window, &mut Context<ChatView>)>;

pub enum ChatViewEvent {
    LoggedOut,
    /// The connection dropped; log in again with the same account.
    Reconnect,
}

/// Tab-completion cycle: what the user typed, the candidates, and which one
/// is in the box now.
struct Completion {
    candidates: Vec<String>,
    index: usize,
}

pub struct ChatView {
    session: Option<Session>,
    server: String,
    chat: ChatState,
    input: Entity<InputState>,
    scroller: Entity<MessageScrollerState>,
    /// Rows the scroller knows about, how many drops it has seen, and for
    /// which conversation.
    list_len: usize,
    seen_dropped: u64,
    list_key: ConvKey,
    quoted: Option<ChatMessage>,
    show_members: bool,
    /// Lines waiting for the flood gate.
    outbox: VecDeque<String>,
    gate: FloodGate,
    pump_scheduled: bool,
    history: Vec<String>,
    history_pos: Option<usize>,
    draft: String,
    completion: Option<Completion>,
    /// Automatic reconnect: attempts so far, and the pending timer.
    reconnect_attempt: usize,
    reconnect_status: Option<String>,
    user_closed: bool,
    title: String,
    _reconnect_task: Option<Task<()>>,
    _pump_task: Option<Task<()>>,
    _friends_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ChatViewEvent> for ChatView {}

impl ChatView {
    pub fn new(
        session: Session,
        server: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut chat = ChatState::new(session.username());
        chat.highlight_words = settings(cx).highlight_words.clone();
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Message the channel"));
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        let input_sub =
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::PressEnter { .. } => this.send_input(window, cx),
                    InputEvent::Change => {
                        // Typing ends a Tab cycle and refreshes the hints.
                        this.completion = None;
                        cx.notify();
                    }
                    _ => {}
                }
            });
        input.update(cx, |input, cx| input.focus(window, cx));

        // Log out cleanly when the app quits, so the server frees the account.
        let quit = cx.on_app_quit(|this, _cx| {
            this.user_closed = true;
            if let Some(session) = this.session.as_mut() {
                session.close();
            }
            async {}
        });

        // Tab, Up/Down and Escape in the composer, before the input's own bindings.
        let weak = cx.entity().downgrade();
        let keys = cx.intercept_keystrokes(move |event, window, cx| {
            let handled = weak
                .update(cx, |this, cx| this.handle_key(&event.keystroke, window, cx))
                .unwrap_or(false);
            if handled {
                cx.stop_propagation();
            }
        });

        let mut view = Self {
            session: Some(session),
            server,
            chat,
            input,
            scroller,
            list_len: 0,
            seen_dropped: 0,
            list_key: ConvKey::Channel,
            quoted: None,
            show_members: true,
            outbox: VecDeque::new(),
            gate: FloodGate::new(),
            pump_scheduled: false,
            history: Vec::new(),
            history_pos: None,
            draft: String::new(),
            completion: None,
            reconnect_attempt: 0,
            reconnect_status: None,
            user_closed: false,
            title: String::new(),
            _reconnect_task: None,
            _pump_task: None,
            _friends_task: cx.spawn(async move |this, cx| loop {
                cx.background_executor().timer(FRIENDS_REFRESH).await;
                let alive = this.update(cx, |this, cx| {
                    // Skip while offline or while lines are still queued.
                    if this.session.is_some() && this.outbox.is_empty() {
                        this.queue_line("/friends list", cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }),
            _subscriptions: vec![input_sub, quit, keys],
        };
        // Fill the friends panel.
        view.queue_line("/friends list", cx);
        view
    }

    /// A new session after a reconnect; history and conversations stay.
    pub fn attach(&mut self, session: Session, cx: &mut Context<Self>) {
        self.session = Some(session);
        self.chat.connected = true;
        self.reconnect_attempt = 0;
        self.reconnect_status = None;
        self.gate = FloodGate::new();
        self.chat
            .push(MessageKind::System, None, "Reconnected.".to_string());
        // Go back where we were.
        if let Some(channel) = self.chat.recent_channels.first().cloned() {
            // Login already joins w3 (connect.rs); only rejoin somewhere else.
            if !channel.eq_ignore_ascii_case("Chat") && !channel.eq_ignore_ascii_case("w3") {
                self.queue_line(&format!("/join {channel}"), cx);
            }
        }
        self.queue_line("/friends list", cx);
        self.sync_scroller(cx);
        cx.notify();
    }

    /// A reconnect attempt failed; schedule the next one.
    pub fn reconnect_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.chat.push(
            MessageKind::Error,
            None,
            format!("Reconnect failed: {error}"),
        );
        self.schedule_reconnect(cx);
        self.sync_scroller(cx);
        cx.notify();
    }

    fn schedule_reconnect(&mut self, cx: &mut Context<Self>) {
        if self.user_closed {
            return;
        }
        let delay = RECONNECT_DELAYS[self.reconnect_attempt.min(RECONNECT_DELAYS.len() - 1)];
        self.reconnect_attempt += 1;
        self.reconnect_status = Some(format!(
            "Connection lost. Reconnecting in {delay} s (attempt {})…",
            self.reconnect_attempt
        ));
        self._reconnect_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(delay))
                .await;
            let _ = this.update(cx, |this, cx| this.reconnect_now(cx));
        }));
    }

    fn reconnect_now(&mut self, cx: &mut Context<Self>) {
        self._reconnect_task = None;
        self.reconnect_status = Some("Reconnecting…".into());
        cx.emit(ChatViewEvent::Reconnect);
        cx.notify();
    }

    pub fn apply_events(
        &mut self,
        events: Vec<ServerEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut notices = Vec::new();
        let mut disconnected = false;
        for event in events {
            disconnected |= matches!(event, ServerEvent::Disconnected { .. });
            if let Some(n) = self.chat.apply(event) {
                notices.push(n);
            }
        }
        if self.chat.friends_stale {
            self.chat.friends_stale = false;
            self.queue_line("/friends list", cx);
        }
        if disconnected {
            self.session = None;
            self.outbox.clear();
            self.schedule_reconnect(cx);
        }
        self.notify_user(notices, window, cx);
        self.sync_scroller(cx);
        cx.notify();
    }

    /// System notification and taskbar flash for whispers and mentions that
    /// arrive while the window is in the background.
    fn notify_user(&self, notices: Vec<Notice>, window: &mut Window, cx: &mut Context<Self>) {
        if notices.is_empty() {
            return;
        }
        // A minimized window can still report itself active; it is not in front.
        let active = window.is_window_active() && window.is_visible();
        log::debug!("{} notice(s); window active: {active}", notices.len());
        if active {
            return;
        }
        let enabled = settings(cx).notifications;
        let mut attention = false;
        for notice in notices {
            let (title, body) = match notice {
                Notice::Whisper { from, text } => (format!("{from} whispers"), text),
                Notice::Mention { from, text } => (
                    format!("{from} in #{}", self.chat.channel.as_deref().unwrap_or("")),
                    text,
                ),
                Notice::Presence { text } => ("Friends".to_string(), text),
                Notice::Kicked { text } => ("Kicked".to_string(), text),
                Notice::Broadcast { text } => ("Server broadcast".to_string(), text),
            };
            attention = true;
            if enabled {
                crate::toast::show(title, body, cx);
            }
        }
        if attention {
            window.request_attention();
        }
    }

    /// Keep the virtual list's row count in step with the shown log, which
    /// drops old messages from the front once it is full.
    fn sync_scroller(&mut self, cx: &mut Context<Self>) {
        let log = self.chat.active_log();
        let len = log.messages.len();
        let dropped = log.dropped;
        if self.list_key != self.chat.active {
            self.list_key = self.chat.active.clone();
            self.list_len = len;
            self.seen_dropped = dropped;
            self.scroller.update(cx, |s, cx| s.reset(len, cx));
            return;
        }
        let removed = (dropped.saturating_sub(self.seen_dropped) as usize).min(self.list_len);
        self.seen_dropped = dropped;
        let kept = self.list_len - removed;
        self.scroller.update(cx, |s, cx| {
            if removed > 0 {
                s.splice(0..removed, 0, cx);
            }
            if len > kept {
                s.append(len - kept, cx);
            } else if len < kept {
                s.reset(len, cx);
            }
        });
        self.list_len = len;
    }

    /// Queue a line (split if long) behind the flood gate.
    fn queue_line(&mut self, line: &str, cx: &mut Context<Self>) {
        if self.session.is_none() {
            self.chat
                .push_active(MessageKind::Error, "Not connected: the line was not sent.");
            self.sync_scroller(cx);
            cx.notify();
            return;
        }
        self.outbox.extend(flood::split_outgoing(line));
        self.pump(cx);
    }

    /// Send what the flood gate allows now; wake up later for the rest.
    fn pump(&mut self, cx: &mut Context<Self>) {
        while let Some(line) = self.outbox.front().cloned() {
            let now = Instant::now();
            let wait = self.gate.wait_for(&line, now);
            if !wait.is_zero() {
                if !self.pump_scheduled {
                    self.pump_scheduled = true;
                    self._pump_task = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(wait).await;
                        let _ = this.update(cx, |this, cx| {
                            this.pump_scheduled = false;
                            this.pump(cx);
                        });
                    }));
                }
                break;
            }
            self.outbox.pop_front();
            self.gate.record(&line, now);
            let result = match self.session.as_mut() {
                Some(session) => session.send(&line),
                None => Err("Not connected".into()),
            };
            match result {
                Ok(()) => self.chat.record_sent(&line),
                Err(e) => {
                    self.chat.push_active(MessageKind::Error, e);
                    self.outbox.clear();
                }
            }
        }
        self.sync_scroller(cx);
        cx.notify();
    }

    fn send_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        self.history.retain(|h| h != &text);
        self.history.push(text.clone());
        if self.history.len() > HISTORY_LEN {
            self.history.remove(0);
        }
        self.history_pos = None;
        self.completion = None;
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));

        // Local commands.
        match text.to_lowercase().as_str() {
            "/clear" => {
                self.chat.clear_active();
                self.sync_scroller(cx);
                cx.notify();
                return;
            }
            "/close" => {
                let key = self.chat.active.clone();
                self.close_conversation(&key, window, cx);
                return;
            }
            _ => {}
        }

        let line = match (&self.quoted, self.chat.active_peer()) {
            (Some(q), _) => chat::compose_outgoing(&text, Some(q)),
            (None, Some(peer)) => chat::whisper_line(peer, &text),
            (None, None) => text,
        };
        self.quoted = None;
        self.queue_line(&line, cx);
    }

    fn set_input(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            input.set_value(text, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn input_focused(&self, window: &Window, cx: &App) -> bool {
        self.input.read(cx).focus_handle(cx).is_focused(window)
    }

    /// Composer keys. Returns whether the key was used.
    fn handle_key(&mut self, key: &Keystroke, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let m = &key.modifiers;
        // Alt+Up/Down switch conversations from anywhere.
        if m.alt && !m.control && !m.platform && (key.key == "up" || key.key == "down") {
            self.cycle_conversation(key.key == "down", window, cx);
            return true;
        }
        if !self.input_focused(window, cx) || m.control || m.alt || m.platform {
            return false;
        }
        match key.key.as_str() {
            "tab" if !m.shift => {
                self.complete(window, cx);
                true
            }
            "up" | "down" if !m.shift => self.browse_history(key.key == "up", window, cx),
            "escape" => {
                if self.quoted.take().is_some() || self.completion.take().is_some() {
                    cx.notify();
                    return true;
                }
                if !self.input.read(cx).value().is_empty() {
                    self.set_input(String::new(), window, cx);
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    /// Tab: cycle through command, bot-command or name completions.
    fn complete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(c) = self.completion.as_mut() {
            c.index = (c.index + 1) % c.candidates.len();
            let text = c.candidates[c.index].clone();
            self.apply_completion(text, window, cx);
            return;
        }
        let value = self.input.read(cx).value().to_string();
        let hints = chat::command_hints(&value);
        let candidates = if !hints.is_empty() {
            hints.into_iter().map(|(c, _)| format!("{c} ")).collect()
        } else {
            chat::completions(&value, &self.chat.known_names())
        };
        if candidates.is_empty() {
            return;
        }
        let text = candidates[0].clone();
        let single = candidates.len() == 1;
        self.completion = (!single).then_some(Completion {
            candidates,
            index: 0,
        });
        self.apply_completion(text, window, cx);
    }

    fn apply_completion(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        // set_value does not emit Change, so the cycle survives.
        self.input
            .update(cx, |input, cx| input.set_value(text, window, cx));
        cx.notify();
    }

    /// Up/Down: walk through lines sent earlier. Returns whether it moved.
    fn browse_history(&mut self, older: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.history.is_empty() {
            return false;
        }
        let next = match (self.history_pos, older) {
            (None, true) => {
                self.draft = self.input.read(cx).value().to_string();
                Some(self.history.len() - 1)
            }
            (None, false) => return false,
            (Some(0), true) => Some(0),
            (Some(i), true) => Some(i - 1),
            (Some(i), false) if i + 1 < self.history.len() => Some(i + 1),
            (Some(_), false) => None,
        };
        self.history_pos = next;
        let text = match next {
            Some(i) => self.history[i].clone(),
            None => std::mem::take(&mut self.draft),
        };
        self.input
            .update(cx, |input, cx| input.set_value(text, window, cx));
        cx.notify();
        true
    }

    fn conversation_keys(&self) -> Vec<ConvKey> {
        std::iter::once(ConvKey::Channel)
            .chain(self.chat.whispers.iter().map(|t| ConvKey::whisper(&t.peer)))
            .collect()
    }

    fn cycle_conversation(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let keys = self.conversation_keys();
        let i = keys
            .iter()
            .position(|k| *k == self.chat.active)
            .unwrap_or(0);
        let n = keys.len();
        let next = if forward {
            (i + 1) % n
        } else {
            (i + n - 1) % n
        };
        self.open(keys[next].clone(), None, window, cx);
    }

    fn open(
        &mut self,
        key: ConvKey,
        name: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chat.open(key, name);
        self.quoted = None;
        let placeholder = match self.chat.active_peer() {
            Some(peer) => format!("Whisper {peer}"),
            None => format!(
                "Message #{}",
                self.chat.channel.as_deref().unwrap_or("channel")
            ),
        };
        self.input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, window, cx);
            input.focus(window, cx);
        });
        self.sync_scroller(cx);
        self.scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        cx.notify();
    }

    fn close_conversation(&mut self, key: &ConvKey, window: &mut Window, cx: &mut Context<Self>) {
        let was_active = &self.chat.active == key;
        self.chat.close_whisper(key);
        if was_active {
            self.open(ConvKey::Channel, None, window, cx);
        } else {
            cx.notify();
        }
    }

    fn whisper_to(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open(ConvKey::whisper(name), Some(name), window, cx);
    }

    fn logout(&mut self, cx: &mut Context<Self>) {
        self.user_closed = true;
        if let Some(session) = self.session.as_mut() {
            session.close();
        }
        cx.emit(ChatViewEvent::LoggedOut);
    }

    fn my_role(&self) -> UserRole {
        self.chat
            .users
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(&self.chat.me))
            .map(|(_, m)| m.role())
            .unwrap_or(UserRole::User)
    }

    /// Keep the window title in step with unread lines.
    fn update_title(&mut self, window: &mut Window) {
        let unread = self.chat.total_unread();
        let place = match self.chat.active_peer() {
            Some(peer) => peer.to_string(),
            None => format!("#{}", self.chat.channel.as_deref().unwrap_or("")),
        };
        let title = if unread > 0 {
            format!("({unread}) {place} · PvPGN Chat")
        } else {
            format!("{place} · PvPGN Chat")
        };
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }
    }

    // ---------------------------------------------------------------- sidebar

    fn render_sidebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let channel = self
            .chat
            .channel
            .clone()
            .unwrap_or_else(|| "Not in a channel".into());

        let mut body = div()
            .id("sidebar-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_2()
            .pb_2()
            .flex()
            .flex_col()
            .gap_0p5();

        // Channel and recent channels.
        body = body.child(section_title(
            "CHANNEL",
            Some(
                Button::new("join-channel")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Plus)
                    .tooltip("Join a channel")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_input("/join ".into(), window, cx)
                    }))
                    .into_any_element(),
            ),
            cx,
        ));
        let log = &self.chat.channel_log;
        body =
            body.child(
                nav_row("conv-channel", self.chat.active == ConvKey::Channel, cx)
                    .child(
                        div()
                            .w(px(20.))
                            .text_color(theme.muted_foreground)
                            .child("#"),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(channel.clone()))
                    .child(unread_badge(log.unread, log.mentioned, cx))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open(ConvKey::Channel, None, window, cx)
                    })),
            );
        for (i, name) in self
            .chat
            .recent_channels
            .iter()
            .filter(|c| !c.eq_ignore_ascii_case(&channel))
            .take(5)
            .enumerate()
        {
            let target = name.clone();
            body = body.child(
                nav_row(("recent", i), false, cx)
                    .text_color(theme.muted_foreground)
                    .child(div().w(px(20.)).child("#"))
                    .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.queue_line(&format!("/join {target}"), cx);
                        this.open(ConvKey::Channel, None, window, cx);
                    })),
            );
        }

        // Whisper conversations.
        if !self.chat.whispers.is_empty() {
            body = body.child(section_title("WHISPERS", None, cx));
            for (i, thread) in self.chat.whispers.iter().enumerate() {
                let key = ConvKey::whisper(&thread.peer);
                let active = self.chat.active == key;
                let online = self
                    .chat
                    .users
                    .keys()
                    .any(|u| u.eq_ignore_ascii_case(&thread.peer))
                    || self
                        .chat
                        .friends
                        .iter()
                        .any(|f| f.online && f.name.eq_ignore_ascii_case(&thread.peer));
                let (open_key, close_key) = (key.clone(), key.clone());
                body = body.child(
                    nav_row(("dm", i), active, cx)
                        .group("dm-row")
                        .child(presence_avatar(
                            &thread.peer,
                            online.then_some(theme.success),
                            cx,
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .when(thread.log.unread > 0, |el| el.font_semibold())
                                .child(thread.peer.clone()),
                        )
                        .child(unread_badge(thread.log.unread, thread.log.mentioned, cx))
                        .child(
                            div()
                                .invisible()
                                .group_hover("dm-row", |s| s.visible())
                                .child(
                                    Button::new(("close-dm", i))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Close)
                                        .tooltip("Close conversation")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.close_conversation(&close_key, window, cx)
                                        })),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open(open_key.clone(), None, window, cx)
                        })),
                );
            }
        }

        // Friends from the server's friends list.
        let online = self.chat.friends.iter().filter(|f| f.online).count();
        body = body.child(section_title(
            &format!("FRIENDS — {online}/{}", self.chat.friends.len()),
            Some(
                Button::new("refresh-friends")
                    .ghost()
                    .xsmall()
                    .icon(IconName::RefreshCw)
                    .tooltip("Refresh friends list")
                    .on_click(cx.listener(|this, _, _, cx| this.queue_line("/friends list", cx)))
                    .into_any_element(),
            ),
            cx,
        ));
        if self.chat.friends.is_empty() {
            body = body.child(
                div()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("No friends yet. Right-click someone and choose Add friend."),
            );
        }
        let mut friends: Vec<_> = self.chat.friends.iter().enumerate().collect();
        friends.sort_by_key(|(i, f)| (!f.online, *i));
        for (i, friend) in friends {
            let name = friend.name.clone();
            let menu_name = friend.name.clone();
            let view = cx.entity().downgrade();
            body = body.child(
                nav_row(("friend", i), false, cx)
                    .when(!friend.online, |el| el.opacity(0.55))
                    .child(presence_avatar(
                        &friend.name,
                        friend.online.then_some(theme.success),
                        cx,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().text_sm().truncate().child(friend.name.clone()))
                            .when(friend.online && !friend.status.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .truncate()
                                        .child(friend.status.clone()),
                                )
                            }),
                    )
                    .when(friend.mutual, |el| {
                        el.child(div().text_xs().text_color(theme.danger).child("♥"))
                    })
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.whisper_to(&name, window, cx)),
                    )
                    .context_menu(move |menu, _window, _cx| {
                        let item = |label: &str,
                                    f: fn(
                            &mut ChatView,
                            &str,
                            &mut Window,
                            &mut Context<ChatView>,
                        )| {
                            let (view, user) = (view.clone(), menu_name.clone());
                            PopupMenuItem::new(label.to_string()).on_click(move |_, window, cx| {
                                let _ = view.update(cx, |this, cx| f(this, &user, window, cx));
                            })
                        };
                        menu.item(item("Whisper", |this, u, w, cx| this.whisper_to(u, w, cx)))
                            .item(item("Where is…", |this, u, _, cx| {
                                this.queue_line(&format!("/whois {u}"), cx)
                            }))
                            .separator()
                            .item(item("Move up", |this, u, _, cx| {
                                this.queue_line(&format!("/friends promote {u}"), cx)
                            }))
                            .item(item("Move down", |this, u, _, cx| {
                                this.queue_line(&format!("/friends demote {u}"), cx)
                            }))
                            .separator()
                            .item(item("Remove friend", |this, u, _, cx| {
                                this.queue_line(&format!("/friends del {u}"), cx)
                            }))
                    }),
            );
        }

        div()
            .w(px(248.))
            .h_full()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(
                // Brand header with the server.
                div()
                    .h(px(56.))
                    .px_4()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .border_b_1()
                    .border_color(theme.sidebar_border)
                    .child(brand_mark(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().font_bold().text_sm().child("PvPGN Chat"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    .child(self.server.clone()),
                            ),
                    ),
            )
            .child(body)
            .child(self.render_account(cx))
            .when(window.bounds().size.width < px(720.), |el| el.hidden())
    }

    fn render_account(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let s = settings(cx).clone();
        let (dot, status) = if !self.chat.connected {
            (theme.danger, "Disconnected")
        } else if self.chat.dnd {
            (theme.danger, "Do Not Disturb")
        } else if self.chat.away {
            (theme.warning, "Away")
        } else {
            (theme.success, "Online")
        };
        let (away, dnd) = (self.chat.away, self.chat.dnd);
        let view = cx.entity().downgrade();

        div()
            .p_2()
            .flex()
            .items_center()
            .gap_2()
            .border_t_1()
            .border_color(theme.sidebar_border)
            .bg(theme.sidebar_accent.opacity(0.35))
            .child(presence_avatar(&self.chat.me, Some(dot), cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .truncate()
                            .child(self.chat.me.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(status),
                    ),
            )
            .child(
                Button::new("account-menu")
                    .ghost()
                    .small()
                    .icon(IconName::Settings)
                    .tooltip("Status and settings")
                    .dropdown_menu(move |menu, _window, _cx| {
                        let v = view.clone();
                        let act = move |label: &str,
                                        checked: bool,
                                        f: fn(
                            &mut ChatView,
                            &mut Window,
                            &mut Context<ChatView>,
                        )| {
                            let v = v.clone();
                            PopupMenuItem::new(label.to_string())
                                .checked(checked)
                                .on_click(move |_, window, cx| {
                                    let _ = v.update(cx, |this, cx| f(this, window, cx));
                                })
                        };
                        menu.item(PopupMenuItem::label("Status"))
                            .item(act("Away", away, |this, _, cx| {
                                this.queue_line("/away", cx)
                            }))
                            .item(act("Do Not Disturb", dnd, |this, _, cx| {
                                this.queue_line("/dnd", cx)
                            }))
                            .separator()
                            .item(PopupMenuItem::label("Display"))
                            .item(act("Dark theme", s.dark, |_, window, cx| {
                                let dark = !settings(cx).dark;
                                crate::set_dark(dark, window, cx);
                            }))
                            .item(act("Compact messages", s.compact, |this, _, cx| {
                                update_settings(cx, |s| s.compact = !s.compact);
                                this.scroller.update(cx, |s, cx| s.scroll_to_end(cx));
                                cx.notify();
                            }))
                            .item(act(
                                "Show joins and leaves",
                                s.show_join_leave,
                                |_, _, cx| {
                                    update_settings(cx, |s| s.show_join_leave = !s.show_join_leave);
                                    cx.notify();
                                },
                            ))
                            .item(act("Desktop notifications", s.notifications, |_, _, cx| {
                                update_settings(cx, |s| s.notifications = !s.notifications);
                                cx.notify();
                            }))
                    }),
            )
            .child(
                Button::new("logout")
                    .ghost()
                    .small()
                    .icon(IconName::CircleX)
                    .tooltip("Log out")
                    .on_click(cx.listener(|this, _, _, cx| this.logout(cx))),
            )
    }

    // ----------------------------------------------------------------- header

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let header = div()
            .h(px(56.))
            .px_4()
            .flex()
            .items_center()
            .gap_3()
            .flex_shrink_0()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.background);

        let header = match self.chat.active_peer() {
            Some(peer) => {
                let friend = self
                    .chat
                    .friends
                    .iter()
                    .find(|f| f.name.eq_ignore_ascii_case(peer));
                let here = self.chat.users.keys().any(|u| u.eq_ignore_ascii_case(peer));
                let status = match (friend, here) {
                    (_, true) => format!("In #{}", self.chat.channel.as_deref().unwrap_or("")),
                    (Some(f), _) if f.online => f.status.clone(),
                    (Some(_), _) => "Offline".into(),
                    _ => "Whisper conversation".into(),
                };
                let peer_name = peer.to_string();
                header
                    .child(Avatar::new().name(peer.to_string()).small())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(div().font_semibold().child(peer.to_string()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(status),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("whois-peer")
                            .ghost()
                            .small()
                            .icon(IconName::Search)
                            .tooltip("Where is this player?")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.queue_line(&format!("/whois {peer_name}"), cx)
                            })),
                    )
                    .child(
                        Button::new("close-peer")
                            .ghost()
                            .small()
                            .icon(IconName::Close)
                            .tooltip("Close conversation")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let key = this.chat.active.clone();
                                this.close_conversation(&key, window, cx)
                            })),
                    )
            }
            None => header
                .child(
                    div()
                        .size(px(28.))
                        .rounded(theme.radius)
                        .bg(theme.muted)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.muted_foreground)
                        .font_bold()
                        .child("#"),
                )
                .child(
                    div().font_semibold().child(
                        self.chat
                            .channel
                            .clone()
                            .unwrap_or_else(|| "Not in a channel".into()),
                    ),
                )
                .child(
                    div()
                        .text_xs()
                        .px_1p5()
                        .rounded_full()
                        .bg(theme.muted)
                        .text_color(theme.muted_foreground)
                        .child(format!("{}", self.chat.users.len())),
                )
                .children(self.chat.topic.clone().map(|topic| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .pl_3()
                        .border_l_1()
                        .border_color(theme.border)
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .truncate()
                        .child(topic)
                }))
                .when(self.chat.topic.is_none(), |el| el.child(div().flex_1()))
                .child(
                    Button::new("members")
                        .ghost()
                        .small()
                        .icon(if self.show_members {
                            IconName::PanelRightClose
                        } else {
                            IconName::PanelRightOpen
                        })
                        .tooltip("Toggle member list")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_members = !this.show_members;
                            cx.notify();
                        })),
                ),
        };
        header
    }

    fn render_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let status = self.reconnect_status.clone()?;
        let theme = cx.theme();
        Some(
            div()
                .px_4()
                .py_2()
                .flex()
                .items_center()
                .gap_3()
                .bg(theme.danger.opacity(0.12))
                .border_b_1()
                .border_color(theme.danger.opacity(0.4))
                .text_sm()
                .child(div().size(px(8.)).rounded_full().bg(theme.danger))
                .child(div().flex_1().child(status))
                .child(
                    Button::new("reconnect-now")
                        .small()
                        .label("Reconnect now")
                        .on_click(cx.listener(|this, _, _, cx| this.reconnect_now(cx))),
                ),
        )
    }

    // ------------------------------------------------------------- transcript

    fn render_transcript(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let weak = cx.entity().downgrade();
        let surface = cx.theme().background;
        MessageScroller::new(
            "transcript",
            self.scroller.clone(),
            move |index, _window, cx| {
                let Some(entity) = weak.upgrade() else {
                    return div().into_any_element();
                };
                let this = entity.read(cx);
                let log = this.chat.active_log();
                let Some(msg) = log.messages.get(index) else {
                    return div().into_any_element();
                };
                let s = settings(cx);
                if msg.kind == MessageKind::JoinLeave && !s.show_join_leave {
                    return div().into_any_element();
                }
                let prev = index.checked_sub(1).and_then(|i| log.messages.get(i));
                let in_thread = this.chat.active != ConvKey::Channel;
                let ctx = RowContext {
                    index,
                    // In a whisper thread every line is a whisper; no need to shout.
                    highlight: !in_thread && this.chat.is_highlight(msg),
                    in_thread,
                    divider: log.divider_index() == Some(index) && index > 0,
                    compact: s.compact,
                    me: &this.chat.me,
                };
                render_message(msg, prev, ctx, weak.clone(), cx)
            },
        )
        .with_bottom_fade(surface)
        // Rows space themselves (grouped lines sit tight, new groups get top padding).
        .with_row_style(StyleRefinement::default().pb_0())
        .flex_1()
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let peer = self.chat.active_peer()?;
        if !self.chat.active_log().messages.is_empty() {
            return None;
        }
        let theme = cx.theme();
        Some(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .child(Avatar::new().name(peer.to_string()).large())
                .child(div().text_lg().font_semibold().child(peer.to_string()))
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "This is the start of your whispers with {peer}. Whatever you type here is sent with /w."
                        )),
                ),
        )
    }

    // --------------------------------------------------------------- composer

    fn render_composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let value = self.input.read(cx).value().to_string();
        let hints = chat::command_hints(&value);
        let lines = flood::split_outgoing(&value).len();

        div()
            .px_4()
            .pb_4()
            .pt_1()
            .flex()
            .flex_col()
            .gap_2()
            .when(!hints.is_empty(), |el| {
                let mut list = div()
                    .flex()
                    .flex_col()
                    .p_1()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow_md()
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.muted_foreground)
                            .child(if value.starts_with('/') {
                                "COMMANDS"
                            } else {
                                "HOST BOT COMMANDS"
                            }),
                    );
                for (i, (name, desc)) in hints.iter().take(8).enumerate() {
                    let fill = format!("{name} ");
                    list = list.child(
                        div()
                            .id(("hint", i))
                            .px_2()
                            .py_1()
                            .flex()
                            .gap_3()
                            .rounded(theme.radius)
                            .cursor_pointer()
                            .when(i == 0, |el| el.bg(theme.list_hover))
                            .hover(|s| s.bg(theme.list_hover))
                            .child(
                                div()
                                    .w(px(96.))
                                    .flex_shrink_0()
                                    .font_semibold()
                                    .text_sm()
                                    .text_color(theme.primary)
                                    .child(name.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(*desc),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.set_input(fill.clone(), window, cx)
                            })),
                    );
                }
                el.child(list.child(
                    div()
                        .px_2()
                        .pt_1()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Tab to complete"),
                ))
            })
            .children(self.quoted.as_ref().map(|q| {
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .rounded(theme.radius)
                    .border_l_2()
                    .border_color(theme.primary)
                    .bg(theme.muted)
                    .text_sm()
                    .child(div().text_color(theme.muted_foreground).child("Quoting"))
                    .child(div().flex_1().min_w_0().truncate().child(q.display_text()))
                    .child(
                        Button::new("clear-quote")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.quoted = None;
                                cx.notify();
                            })),
                    )
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.input)))
                    .child(
                        Button::new("send")
                            .primary()
                            .icon(IconName::ArrowUp)
                            .tooltip("Send (Enter)")
                            .disabled(!self.chat.connected)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.send_input(window, cx)),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(match self.chat.active_peer() {
                        Some(peer) => format!("Whispering {peer}"),
                        None => "Enter to send · Tab completes names and commands · ↑ history · Alt+↑↓ switch".into(),
                    })
                    .child(div().flex_1())
                    .when(lines > 1, |el| el.child(format!("Sends as {lines} lines")))
                    .when(!self.outbox.is_empty(), |el| {
                        el.child(
                            div()
                                .text_color(theme.warning)
                                .child(format!("{} queued (flood protection)", self.outbox.len())),
                        )
                    }),
            )
    }

    // ---------------------------------------------------------------- members

    fn render_members(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let users = self.chat.sorted_users();
        let mut list = div().flex().flex_col().gap_0p5().p_2();

        let mut last_role = None;
        for (name, member) in users {
            let role = member.role();
            if last_role != Some(role) {
                last_role = Some(role);
                let count = self
                    .chat
                    .users
                    .values()
                    .filter(|m| m.role() == role)
                    .count();
                let title = match role {
                    UserRole::Admin => "ADMINS",
                    UserRole::Moderator => "OPERATORS",
                    UserRole::User => "MEMBERS",
                };
                list = list.child(
                    div()
                        .px_2()
                        .pt_3()
                        .pb_1()
                        .text_xs()
                        .font_semibold()
                        .text_color(muted)
                        .child(format!("{title} — {count}")),
                );
            }
            list = list.child(self.render_member(name, role, member.product.clone(), cx));
        }

        let theme = cx.theme();
        div()
            .id("members")
            .w(px(232.))
            .h_full()
            .flex_shrink_0()
            .overflow_y_scroll()
            .bg(theme.sidebar)
            .border_l_1()
            .border_color(theme.sidebar_border)
            .child(list)
    }

    fn render_member(
        &self,
        name: &str,
        role: UserRole,
        product: Option<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let is_friend = self.chat.is_friend(name);
        let is_ignored = self.chat.ignored.contains(name);
        let is_me = name.eq_ignore_ascii_case(&self.chat.me);
        let can_moderate = self.my_role() >= UserRole::Moderator && !is_me;
        let name_color = match role {
            UserRole::Admin => theme.warning,
            UserRole::Moderator => theme.info,
            UserRole::User => name_color(name, cx),
        };
        let view = cx.entity().downgrade();
        let user = name.to_string();
        let click_name = name.to_string();
        let stats_tag = product.clone().unwrap_or_else(|| "W3XP".into());

        div()
            .id(SharedString::from(format!("member-{name}")))
            .px_2()
            .py_1()
            .flex()
            .items_center()
            .gap_2()
            .rounded(theme.radius)
            .cursor_pointer()
            .hover(|s| s.bg(theme.sidebar_accent))
            .when(is_ignored, |el| el.opacity(0.45))
            .child(Avatar::new().name(name.to_string()).small())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(name_color)
                    .when(is_me, |el| el.font_semibold())
                    .child(name.to_string()),
            )
            .when(is_friend, |el| {
                el.child(div().text_xs().text_color(theme.danger).child("♥"))
            })
            .children(product.map(|code| product_chip(&code, cx)))
            .on_click(cx.listener(move |this, _, window, cx| {
                if !click_name.eq_ignore_ascii_case(&this.chat.me) {
                    this.whisper_to(&click_name, window, cx)
                }
            }))
            .context_menu(move |menu, _window, _cx| {
                let item = |label: String, f: MemberAction| {
                    let (view, user) = (view.clone(), user.clone());
                    let f = std::rc::Rc::new(f);
                    PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        let f = f.clone();
                        let _ = view.update(cx, |this, cx| f(this, &user, window, cx));
                    })
                };
                let tag = stats_tag.clone();
                let mut menu = menu
                    .item(item(
                        "Whisper".into(),
                        Box::new(|this, u, w, cx| this.whisper_to(u, w, cx)),
                    ))
                    .item(item(
                        "Where is…".into(),
                        Box::new(|this, u, _, cx| this.queue_line(&format!("/whois {u}"), cx)),
                    ))
                    .item(item(
                        "Stats".into(),
                        Box::new(move |this, u, _, cx| {
                            this.queue_line(&format!("/stats {u} {tag}"), cx)
                        }),
                    ))
                    .separator()
                    .item(item(
                        if is_friend {
                            "Remove friend"
                        } else {
                            "Add friend"
                        }
                        .into(),
                        Box::new(move |this, u, _, cx| {
                            let sub = if is_friend { "del" } else { "add" };
                            this.queue_line(&format!("/friends {sub} {u}"), cx)
                        }),
                    ))
                    .item(item(
                        if is_ignored {
                            "Unsquelch"
                        } else {
                            "Squelch (ignore)"
                        }
                        .into(),
                        Box::new(move |this, u, _, cx| {
                            let cmd = if is_ignored { "/unsquelch" } else { "/squelch" };
                            this.queue_line(&format!("{cmd} {u}"), cx)
                        }),
                    ))
                    .item(item(
                        "Watch logons".into(),
                        Box::new(|this, u, _, cx| this.queue_line(&format!("/watch {u}"), cx)),
                    ));
                if can_moderate {
                    menu = menu
                        .separator()
                        .item(item(
                            "Kick".into(),
                            Box::new(|this, u, _, cx| this.queue_line(&format!("/kick {u}"), cx)),
                        ))
                        .item(item(
                            "Ban".into(),
                            Box::new(|this, u, _, cx| this.queue_line(&format!("/ban {u}"), cx)),
                        ));
                }
                menu
            })
    }

    /// Reply or quote. Whispers open (or answer in) the whisper conversation;
    /// channel lines get a quote above the composer.
    fn quote(&mut self, msg: ChatMessage, window: &mut Window, cx: &mut Context<Self>) {
        match msg.peer.clone() {
            Some(peer) => self.whisper_to(&peer, window, cx),
            None => self.quoted = Some(msg),
        }
        self.input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_title(window);
        let show_members = self.show_members
            && self.chat.active == ConvKey::Channel
            && window.bounds().size.width >= px(940.);
        let empty = self.render_empty_state(cx).map(|e| e.into_any_element());
        div()
            .size_full()
            .flex()
            .child(self.render_sidebar(window, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .bg(cx.theme().background)
                    .child(self.render_header(cx))
                    .children(self.render_banner(cx))
                    .child(match empty {
                        Some(empty) => empty,
                        None => self.render_transcript(cx).into_any_element(),
                    })
                    .child(self.render_composer(cx)),
            )
            .when(show_members, |el| el.child(self.render_members(cx)))
    }
}

// ------------------------------------------------------------------ helpers

fn section_title(title: &str, action: Option<AnyElement>, cx: &App) -> impl IntoElement {
    div()
        .px_2()
        .pt_4()
        .pb_1()
        .flex()
        .items_center()
        .text_xs()
        .font_semibold()
        .text_color(cx.theme().muted_foreground)
        .child(div().flex_1().child(title.to_string()))
        .children(action)
}

fn nav_row(id: impl Into<ElementId>, active: bool, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    div()
        .id(id)
        .px_2()
        .py_1p5()
        .flex()
        .items_center()
        .gap_2()
        .rounded(theme.radius)
        .cursor_pointer()
        .text_sm()
        .when(active, |el| {
            el.bg(theme.sidebar_accent)
                .text_color(theme.sidebar_accent_foreground)
                .font_semibold()
        })
        .when(!active, |el| {
            el.text_color(theme.sidebar_foreground)
                .hover(|s| s.bg(theme.sidebar_accent.opacity(0.6)))
        })
}

fn unread_badge(count: usize, mentioned: bool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div().when(count > 0, |el| {
        el.min_w(px(18.))
            .h(px(18.))
            .px_1()
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .text_xs()
            .font_bold()
            .when(mentioned, |el| {
                el.bg(theme.danger).text_color(theme.danger_foreground)
            })
            .when(!mentioned, |el| {
                el.bg(theme.muted).text_color(theme.foreground)
            })
            .child(if count > 99 {
                "99+".to_string()
            } else {
                count.to_string()
            })
    })
}

/// Avatar with a small presence dot in the corner.
fn presence_avatar(name: &str, dot: Option<Hsla>, cx: &App) -> impl IntoElement {
    let ring = cx.theme().sidebar;
    div()
        .relative()
        .flex_shrink_0()
        .child(Avatar::new().name(name.to_string()).small())
        .children(dot.map(|color| {
            div()
                .absolute()
                .right(px(-2.))
                .bottom(px(-2.))
                .size(px(10.))
                .rounded_full()
                .border_2()
                .border_color(ring)
                .bg(color)
        }))
}

fn brand_mark(cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .size(px(32.))
        .rounded(px(9.))
        .bg(linear_gradient(
            135.,
            linear_color_stop(theme.primary, 0.),
            linear_color_stop(theme.magenta, 1.),
        ))
        .flex()
        .items_center()
        .justify_center()
        .text_color(theme.primary_foreground)
        .font_bold()
        .text_sm()
        .child("P")
}

fn product_chip(code: &str, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let color = match code {
        "W3XP" | "WAR3" => theme.blue,
        "SEXP" | "STAR" | "SSHR" | "JSTR" => theme.cyan,
        "D2XP" | "D2DV" | "DRTL" | "DSHR" => theme.red,
        "W2BN" => theme.yellow,
        _ => theme.muted_foreground,
    };
    div()
        .id(SharedString::from(format!("product-{code}")))
        .px_1()
        .rounded(px(4.))
        .border_1()
        .border_color(color.opacity(0.5))
        .bg(color.opacity(0.12))
        .text_color(color)
        .text_size(px(10.))
        .font_semibold()
        .child(product_label(code).to_string())
        .tooltip({
            let name = product_name(code).to_string();
            move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(name.clone()).build(window, cx)
            }
        })
}

/// A stable color per user, for names in the transcript and member list.
fn name_color(name: &str, cx: &App) -> Hsla {
    let theme = cx.theme();
    let palette = [
        theme.blue,
        theme.green,
        theme.cyan,
        theme.magenta,
        theme.yellow,
        theme.red,
        theme.blue_light,
        theme.green_light,
    ];
    palette[chat::avatar_index(name, palette.len())]
}

/// Chat text the user can select with the mouse and copy (Ctrl+C).
///
/// TextView renders Markdown, so escape it: chat lines are shown literally.
fn selectable_text(index: usize, text: &str) -> TextView {
    TextView::markdown(("msg-text", index), escape_markdown(text)).selectable(true)
}

fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '`'
                | '*'
                | '_'
                | '['
                | ']'
                | '<'
                | '>'
                | '#'
                | '|'
                | '~'
                | '-'
                | '+'
                | '.'
                | '!'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Whether `msg` continues a group started by `prev` (same author, close in time).
fn continues_group(msg: &ChatMessage, prev: Option<&ChatMessage>) -> bool {
    let talkish = |m: &ChatMessage| matches!(m.kind, MessageKind::Talk | MessageKind::Own);
    match prev {
        Some(p) => {
            talkish(msg)
                && talkish(p)
                && p.author == msg.author
                && msg.timestamp.saturating_sub(p.timestamp) < GROUP_WINDOW_SECS
                && chat::day_key(p.timestamp) == chat::day_key(msg.timestamp)
        }
        None => false,
    }
}

struct RowContext<'a> {
    index: usize,
    highlight: bool,
    /// Draw the "new messages" line above this row.
    divider: bool,
    compact: bool,
    /// Rendering a whisper thread: whispers look like ordinary chat there.
    in_thread: bool,
    me: &'a str,
}

/// Inside a whisper thread, show a whisper as a plain chat line by its author.
fn as_thread_line(msg: &ChatMessage, me: &str) -> ChatMessage {
    let mut line = msg.clone();
    if line.kind == MessageKind::Whisper {
        line.kind = if line.author.as_deref() == Some(me) {
            MessageKind::Own
        } else {
            MessageKind::Talk
        };
    }
    line
}

fn render_message(
    msg: &ChatMessage,
    prev: Option<&ChatMessage>,
    ctx: RowContext,
    view: WeakEntity<ChatView>,
    cx: &App,
) -> AnyElement {
    let (thread_msg, thread_prev);
    let (msg, prev) = if ctx.in_thread {
        thread_msg = as_thread_line(msg, ctx.me);
        thread_prev = prev.map(|p| as_thread_line(p, ctx.me));
        (&thread_msg, thread_prev.as_ref())
    } else {
        (msg, prev)
    };
    let theme = cx.theme();
    let index = ctx.index;
    let time = chat::format_time(msg.timestamp);
    let new_day = match prev {
        None => true,
        Some(p) => chat::day_key(p.timestamp) != chat::day_key(msg.timestamp),
    };

    let row = div()
        .id(("msg", index))
        .w_full()
        .px_4()
        .flex()
        .gap_3()
        .group("msg-row")
        .hover(|s| s.bg(theme.list_hover))
        .when(ctx.highlight, |el| {
            el.bg(theme.warning.opacity(0.08))
                .border_l_2()
                .border_color(theme.warning)
        });

    let hover_time = |time: String| {
        div()
            .w(px(44.))
            .flex_shrink_0()
            .text_xs()
            .text_color(theme.muted_foreground)
            .invisible()
            .group_hover("msg-row", |s| s.visible())
            .child(time)
    };

    let row = match msg.kind {
        MessageKind::Talk | MessageKind::Own if ctx.compact => {
            let author = msg.author.clone().unwrap_or_default();
            let color = if msg.kind == MessageKind::Own {
                theme.primary
            } else {
                name_color(&author, cx)
            };
            row.py_0p5()
                .items_baseline()
                .child(
                    div()
                        .w(px(44.))
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(time),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .gap_2()
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_semibold()
                                .text_color(color)
                                .child(author),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(selectable_text(index, &msg.text)),
                        ),
                )
        }
        MessageKind::Talk | MessageKind::Own => {
            let author = msg.author.clone().unwrap_or_default();
            if continues_group(msg, prev) && !ctx.divider {
                row.py_0p5().child(hover_time(time)).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(selectable_text(index, &msg.text)),
                )
            } else {
                let color = if msg.kind == MessageKind::Own {
                    theme.primary
                } else {
                    name_color(&author, cx)
                };
                row.pt_3()
                    .pb_0p5()
                    .child(
                        div()
                            .w(px(44.))
                            .flex_shrink_0()
                            .child(Avatar::new().name(author.clone())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap_2()
                                    .child(div().font_semibold().text_color(color).child(author))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(time),
                                    ),
                            )
                            .child(selectable_text(index, &msg.text)),
                    )
            }
        }
        kind => {
            let (icon, color) = match kind {
                MessageKind::Whisper => {
                    let incoming = msg.author.as_deref() != Some(ctx.me);
                    (if incoming { "↘" } else { "↗" }, theme.magenta)
                }
                MessageKind::Emote => ("✦", theme.foreground),
                MessageKind::JoinLeave => ("→", theme.success),
                MessageKind::Error => ("!", theme.danger),
                MessageKind::System => ("•", theme.info),
                _ => ("i", theme.muted_foreground),
            };
            let text_color = match kind {
                MessageKind::Emote | MessageKind::Whisper => theme.foreground,
                MessageKind::JoinLeave => theme.muted_foreground,
                _ => color,
            };
            row.py_1()
                .text_sm()
                .child(
                    div()
                        .w(px(44.))
                        .flex_shrink_0()
                        .flex()
                        .justify_center()
                        .text_color(color)
                        .child(icon),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(text_color)
                        .when(kind == MessageKind::Emote, |el| el.italic())
                        .when(kind == MessageKind::Whisper, |el| {
                            el.px_2()
                                .py_1()
                                .rounded(theme.radius)
                                .bg(theme.magenta.opacity(0.08))
                        })
                        .child(selectable_text(index, &msg.display_text())),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(time),
                )
        }
    };

    let msg_for_menu = msg.clone();
    let row = row.context_menu(move |menu, _window, _cx| {
        let (v1, v2, v3, m1, m2) = (
            view.clone(),
            view.clone(),
            view.clone(),
            msg_for_menu.clone(),
            msg_for_menu.clone(),
        );
        let text = msg_for_menu.display_text();
        let author = msg_for_menu
            .peer
            .clone()
            .or_else(|| msg_for_menu.author.clone());
        let mut menu = menu
            .item(PopupMenuItem::new("Reply").on_click(move |_, window, cx| {
                let _ = v1.update(cx, |this, cx| this.quote(m1.clone(), window, cx));
            }))
            .item(PopupMenuItem::new("Quote").on_click(move |_, window, cx| {
                let _ = v2.update(cx, |this, cx| this.quote(m2.clone(), window, cx));
            }));
        if let Some(author) = author {
            menu = menu.item(PopupMenuItem::new(format!("Whisper {author}")).on_click(
                move |_, window, cx| {
                    let _ = v3.update(cx, |this, cx| this.whisper_to(&author, window, cx));
                },
            ));
        }
        menu.separator()
            .item(PopupMenuItem::new("Copy text").on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
            }))
    });

    if !new_day && !ctx.divider {
        return row.into_any_element();
    }
    div()
        .w_full()
        .flex()
        .flex_col()
        .when(new_day, |el| {
            el.child(separator(
                chat::day_label(msg.timestamp),
                theme.border,
                theme.muted_foreground,
            ))
        })
        .when(ctx.divider, |el| {
            el.child(separator("New messages".into(), theme.danger, theme.danger))
        })
        .child(row)
        .into_any_element()
}

/// A horizontal rule with a label in the middle (day changes, unread line).
fn separator(label: String, line: Hsla, text: Hsla) -> impl IntoElement {
    div()
        .w_full()
        .px_4()
        .pt_4()
        .pb_1()
        .flex()
        .items_center()
        .gap_3()
        .child(div().flex_1().h(px(1.)).bg(line.opacity(0.6)))
        .child(
            div()
                .text_xs()
                .font_semibold()
                .text_color(text)
                .child(label),
        )
        .child(div().flex_1().h(px(1.)).bg(line.opacity(0.6)))
}
