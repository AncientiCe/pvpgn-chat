# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.1] - 2026-12-28

Security updates to the libraries the app is built with. Nothing changes in how it works.

### Security

- Linux: `zbus` 5.19.1 fixes a flaw that let another program on the same computer cut the app
  off from D-Bus with a malformed message (RUSTSEC-2026-0724). Windows and macOS builds do not
  use it.
- `serde_json` 1.0.157 fixes two flaws in reading untrusted JSON: a crash from deeply nested
  input and skipped validation (RUSTSEC-2026-0649, RUSTSEC-2026-0650).

## [0.3.0] - 2026-12-04

Whisper conversations, a live friends list, desktop notifications and flood protection, built
on what PvPGN servers actually send to chat clients.

### Upgrading

1. Your theme preference moves from `theme.json` into `settings.json` on first start, and
   `theme.json` is deleted.
2. On Windows the app adds a "PvPGN Chat" shortcut to your Start Menu, and puts it back each
   time it starts. Windows needs it to show the app's notification banners.

### Added

- Whisper conversations: each person you whisper with gets a thread in the sidebar, with an
  unread count (red when it is a whisper or mentions you). Typing in a thread sends `/w`.
  Alt+Up/Down switches conversations.
- Friends panel from the server's `/friends list`: who is online and where, mutual friends
  marked, plus whisper, where-is, move up/down and remove from the right-click menu. Friend
  log-on and log-off notices show as status lines instead of whispers. The list refreshes
  itself every minute and after you change it, without blanking while it reloads.
- Status menu: Away and Do Not Disturb (`/away`, `/dnd`), read back from the server's replies.
- Command hints above the composer for PvPGN commands and host-bot commands (`.pub`, `!map`,
  `sc` and others), and Tab completion for commands and names. Up/Down recalls lines sent
  earlier.
- Flood protection: lines are paced to stay under PvPGN's message quota, so the server no
  longer drops them or disconnects you, and long messages are split into 160-character lines.
- Automatic reconnect after a dropped connection, with a banner and a Reconnect now button.
  History and conversations are kept.
- Desktop notifications and a taskbar flash for whispers, mentions, friend log-ons, kicks and
  server broadcasts while the window is in the background or minimized. On Windows the app adds
  a "PvPGN Chat" Start Menu shortcut, which Windows needs before it shows notification banners.
- Being kicked says so, and by whom when the server tells us; the member list clears and one
  click on the channel under Channel rejoins it.
- Member list: game badges (TFT, RoC, BW, LoD…), operator section, whois and stats, server-side
  friend add/remove and squelch, kick and ban when you are an operator.
- Transcript: date separators, a "New messages" line, per-user name colors, timestamps on
  hover for grouped lines, and an optional compact layout.
- Settings saved in `settings.json`: theme, compact messages, join/leave lines, notifications
  and extra highlight words.

### Changed

- Times are shown in local time instead of UTC.
- Mentions match your name as a whole word only.
- User roles follow PvPGN's flag bits: admins (0x01), operators (0x08 and temporary 0x02).
  The bot flag 0x10 no longer marks someone as an admin.
- Ignore now uses the server's `/squelch`, so it applies everywhere, not only in this window.
- The window is titled PvPGN Chat and shows the unread count.

### Removed

- `theme.json`; the theme preference moves into `settings.json` on first start.

## [0.2.0] - 2026-11-27

A new desktop client built on [GPUI](https://www.gpui.rs/), the GPU-rendered UI framework from
the Zed editor. It replaces the egui client. Release downloads are now `pvpgn-chat` for
Windows, macOS (Apple silicon) and Linux.

### Upgrading

1. Your saved login moves into the OS credential store on first start (Windows Credential
   Manager, macOS Keychain, Linux kernel keyring). The old plain-text `credentials.json` is
   deleted afterwards.
2. The chat gateway only accepts accounts with `BNET\auth\botlogin` set to `true` on the server.
   Ask a server admin if login says the account has no bot access.

### Added

- **GPUI client.** Channel sidebar, topic header, grouped messages with avatars and
  timestamps, a member list grouped by role, dark and light themes.
- **Saved accounts.** Pick an account from a dropdown and press Enter to log in. Passwords are
  kept in the OS credential store; `accounts.json` lists only server and username. A login is
  saved only after the server accepts it.
- **Server picker.** Eurobattle.net is built in; *Other…* takes any `host:port`.
- **Right-click menus.** On members: whisper, ping, watch, unwatch, friend, ignore. On messages:
  reply, quote, copy.
- **Selectable message text.** Drag to select and copy with Ctrl+C.
- **Debug logging.** Set `RUST_LOG=warn,bnetchat=debug` to see raw server traffic. Passwords
  are never logged.
- MIT license.

### Changed

- **Whisper replies use `/w`.** Reply and Quote on a whisper send `/w name <message>`, so bot
  commands like `.map` work. WC3 has no @-mentions, so the client no longer adds any.
- **Clean logout.** The client sends `/quit` when you log out or close the window, so the server
  frees the account at once instead of keeping it logged in.
- **Clearer login errors.** "Account has no bot access" fails at once instead of after a 10 s
  timeout. "Login failed" now says it can mean a wrong password or a session still open
  elsewhere, since PvPGN sends the same reply for both.
- **Protocol parsing follows PvPGN's line formats.** Chat text no longer shows the flags field
  or quotes. Emotes, broadcasts and channel-full/restricted errors are handled, and blank
  welcome lines are skipped.
- Ignored users' messages are hidden; mentions of your name are highlighted.
- The protocol, session, chat state and saved accounts are a separate `bnetchat` library with
  unit tests and an end-to-end test against a fake chat gateway.

### Fixed

- New messages now show up as soon as they arrive, without moving the mouse first.
- A chat line split across two network reads, including the first one after login, is no
  longer cut in half.
- Short or malformed server lines no longer crash the client.
- A mistyped password no longer overwrites a working saved login.

### Removed

- The egui client.

### Security

- Passwords are no longer stored in plain text.
- Updated `bytes`, `tracing-subscriber` and `url` to fix RUSTSEC-2026-0007, RUSTSEC-2025-0055 and
  RUSTSEC-2026-0592.

## [0.1.0] - 2025-07-05

- egui client: light and dark themes, user list with roles and right-click actions, message
  quoting, logout, and login error handling.

## [0.0.1] - 2025-05-17

- First egui client and cross-platform release builds.

[Unreleased]: https://github.com/AncientiCe/pvpgn-chat/compare/v0.3.1...HEAD
[0.3.1]: https://github.com/AncientiCe/pvpgn-chat/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/AncientiCe/pvpgn-chat/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/AncientiCe/pvpgn-chat/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/AncientiCe/pvpgn-chat/compare/v0.0.1...v0.1.0
[0.0.1]: https://github.com/AncientiCe/pvpgn-chat/releases/tag/v0.0.1
