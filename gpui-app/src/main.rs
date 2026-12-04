#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")] // no console window in release builds

//! pvpgn-chat: desktop chat client for PvPGN servers, built on GPUI.
//!
//! Protocol, session, chat state and saved accounts come from the `bnetchat`
//! library; this crate is the UI. Run with `cargo run -p pvpgn-chat`.

mod chat_view;
mod login_view;
mod toast;

use bnetchat::protocol::ServerEvent;
use bnetchat::session::{Credentials, Session};
use bnetchat::settings::Settings;
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;

use crate::chat_view::{ChatView, ChatViewEvent};
use crate::login_view::{LoginEvent, LoginView};

/// User preferences, shared by every view.
struct AppSettings(Settings);

impl Global for AppSettings {}

pub fn settings(cx: &App) -> &Settings {
    &cx.global::<AppSettings>().0
}

/// Change the settings and save them.
pub fn update_settings(cx: &mut App, f: impl FnOnce(&mut Settings)) {
    let s = &mut cx.global_mut::<AppSettings>().0;
    f(s);
    if let Err(e) = s.save() {
        log::warn!("{e}");
    }
}

pub fn set_dark(dark: bool, window: &mut Window, cx: &mut App) {
    Theme::change(theme_mode(dark), Some(window), cx);
    update_settings(cx, |s| s.dark = dark);
}

fn theme_mode(dark: bool) -> ThemeMode {
    if dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    }
}

/// A friendly label for a server address, e.g. `Eurobattle.net`.
fn server_label(server: &str) -> String {
    bnetchat::accounts::server_name(server)
        .map(str::to_string)
        .unwrap_or_else(|| server.to_string())
}

enum Screen {
    Login(Entity<LoginView>),
    Connecting(String),
    Chat(Entity<ChatView>),
}

struct BnetApp {
    screen: Screen,
    /// The account of the running chat, for reconnecting.
    credentials: Option<Credentials>,
    _subscriptions: Vec<Subscription>,
    _tasks: Vec<Task<()>>,
}

impl BnetApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut app = Self {
            screen: Screen::Connecting(String::new()),
            credentials: None,
            _subscriptions: vec![],
            _tasks: vec![],
        };
        app.show_login(None, window, cx);
        app
    }

    fn show_login(&mut self, error: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.credentials = None;
        self._tasks.clear();
        window.set_window_title("PvPGN Chat");
        let login = cx.new(|cx| LoginView::new(error, window, cx));
        self._subscriptions =
            vec![
                cx.subscribe_in(&login, window, |this, _, event: &LoginEvent, window, cx| {
                    let LoginEvent::Connect(cred) = event;
                    this.connect(cred.clone(), window, cx);
                }),
            ];
        self.screen = Screen::Login(login);
        cx.notify();
    }

    /// Log in on the background executor. On success, `chat` (if any) gets
    /// the new session, otherwise a chat screen is created. Server events are
    /// then forwarded to the chat view as they arrive.
    fn connect(&mut self, cred: Credentials, window: &mut Window, cx: &mut Context<Self>) {
        let reconnecting = match &self.screen {
            Screen::Chat(chat) => Some(chat.downgrade()),
            _ => None,
        };
        if reconnecting.is_none() {
            self.screen = Screen::Connecting(server_label(&cred.server));
            cx.notify();
        }
        log::info!("Connecting to {} as {}", cred.server, cred.user);
        self.credentials = Some(cred.clone());

        let (tx, rx) = smol::channel::unbounded::<ServerEvent>();
        let login_cred = cred.clone();
        let login = cx.background_executor().spawn(async move {
            let session = Session::connect(&login_cred, move |event| {
                let _ = tx.try_send(event);
            });
            if session.is_ok() {
                if let Err(e) = bnetchat::accounts::AccountStore::open().remember(&login_cred) {
                    log::warn!("{e}");
                }
            }
            session
        });

        let server = server_label(&cred.server);
        let task = cx.spawn_in(window, async move |this, cx| {
            let session = login.await;
            let chat = this.update_in(cx, |this, window, cx| match (session, reconnecting) {
                (Ok(session), Some(chat)) => {
                    chat.update(cx, |chat, cx| chat.attach(session, cx)).ok()?;
                    chat.upgrade()
                }
                (Err(err), Some(chat)) => {
                    log::warn!("Reconnect failed: {err}");
                    let _ = chat.update(cx, |chat, cx| chat.reconnect_failed(err, cx));
                    None
                }
                (Ok(session), None) => {
                    let chat = cx.new(|cx| ChatView::new(session, server, window, cx));
                    this._subscriptions = vec![cx.subscribe_in(
                        &chat,
                        window,
                        |this, _, event: &ChatViewEvent, window, cx| match event {
                            ChatViewEvent::LoggedOut => this.show_login(None, window, cx),
                            ChatViewEvent::Reconnect => {
                                if let Some(cred) = this.credentials.clone() {
                                    this.connect(cred, window, cx);
                                }
                            }
                        },
                    )];
                    this.screen = Screen::Chat(chat.clone());
                    cx.notify();
                    Some(chat)
                }
                (Err(err), None) => {
                    log::warn!("Login failed: {err}");
                    this.show_login(Some(err), window, cx);
                    None
                }
            });
            let Ok(Some(chat)) = chat else { return };
            let chat = chat.downgrade();

            // Apply events in batches: wait for one, then take whatever else is queued.
            while let Ok(first) = rx.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                if chat
                    .update_in(cx, |chat, window, cx| chat.apply_events(batch, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        // Keep the previous session's reader task until it ends on its own.
        self._tasks.push(task);
    }
}

impl Render for BnetApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(match &self.screen {
                Screen::Login(login) => login.clone().into_any_element(),
                Screen::Chat(chat) => chat.clone().into_any_element(),
                Screen::Connecting(server) => div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .child(gpui_kit::component::spinner::Spinner::new())
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .child(format!("Connecting to {server}…")),
                    )
                    .into_any_element(),
            })
    }
}

fn main() {
    // Override with RUST_LOG, e.g. `RUST_LOG=bnetchat=debug` to see raw traffic.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,bnetchat=info,pvpgn_chat=info".into()),
        )
        .init();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            // Toasts need an app identity (the Windows AppUserModelID).
            cx.set_app_identity(toast::APP_ID, toast::APP_NAME);
            toast::install();
            let settings = Settings::load();
            Theme::change(theme_mode(settings.dark), None, cx);
            cx.set_global(AppSettings(settings));

            let bounds = Bounds::centered(None, size(px(1180.), px(760.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("PvPGN Chat".into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(560.), px(420.))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| BnetApp::new(window, cx))
            })
            .expect("failed to open window");
            // Closing the window quits the app (which logs out, see ChatView).
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            cx.activate(true);
        });
}
