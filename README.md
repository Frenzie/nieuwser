# Nieuwser

A native, offline-first desktop client for [FreshRSS](https://freshrss.org), written in Rust with Slint. Linux is the primary target; Windows and macOS may or may not work. (They build.)

All business logic lives in a UI-agnostic core, so the Slint frontend can be replaced without touching sync or storage.

## Screenshots

<p align="center">
  <img src="assets/screenshots/wide.png" alt="Wide three-pane layout" width="900">
</p>

<p align="center">
  <img src="assets/screenshots/compact.png" alt="Compact single-pane reader" width="360">
</p>

The open article is [“The web is bearable with RSS”](https://pluralistic.net/2026/03/07/reader-mode/)
by Cory Doctorow, excerpted under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
The surrounding feed list is illustrative demo data.

## Features

- Three-pane reader: feed tree grouped by folder, article list, block-based reader view (no webview).
  Below 900 px it becomes a single-pane list/reader layout with a feed drawer. The article list
  can show all, unread, or read articles, and the feed tree follows that filter and the search
  query, hiding feeds (and folders) with no matching articles and showing counts for the active
  view. Folders with an aggregate count are selectable and can be collapsed from their chevron.
- Sync via the FreshRSS Google Reader API (`/api/greader.php`), including offline writes
  queued in an outbox and replayed on the next sync.
- One isolated SQLite profile per server/account. Switching accounts prepares the target profile
  and restarts into it, so its outbox, feeds, articles, and sync watermark are never mixed with
  another server.
- Token-based auth: the password is exchanged for an auth token and never stored.
- Remembers the window size and position between launches (position is skipped on Wayland).
- SQLite cache with a ~500 MB budget for article bodies and media; unread/starred bodies are never evicted.
- Local search, light/dark themes (following the system by default), and keyboard-first
  navigation (`j`/`k` for the next/previous
  article, `r`/`f` for read/star, `↑`/`↓`/`PageUp`/`PageDown`/`Space`/`Home`/`End` to scroll the
  reader, `Ctrl+A` to select all articles in the current view, `Ctrl+Z` to undo the last explicit
  read/star action, `Shift+↑`/`Shift+↓` to extend a selection in the list, `Esc` to close settings
  or the feed drawer / return to the article list in compact mode, `?` for shortcut help). In the compact
  reader, swipe up at the bottom or down at the top to switch articles with a live preview;
  swipe right to return to the list.
- Pull the article list down from its top to refresh.
- An "Undo" toast after read/star changes to several articles (and after every such change in
  compact mode).
- Mark all read asks for confirmation before queueing the server action; it cannot be undone
  from Nieuwser.
- Article zoom with `Ctrl` + `+`/`-`/`0`, remembered between launches.
- Interface text size setting (five steps), separate from the article text.
- Customizable command keys for next/previous, read, star, and open-in-browser via
  Settings → Keyboard shortcuts.
- Resizable panes in the wide layout (drag the dividers, double-click one to reset it, or Tab to
  it and use `←`/`→`) and right-click menus for feeds and articles, including bulk read/star
  actions on multi-selected articles (`Ctrl`/`Shift`+click).

## Kobo e-readers (experimental)

There is a build that runs on Kobo e-readers in place of the reader's own software. It has
only run in an emulator so far, not on a real device. Text fields bring up an on-screen
keyboard, but copying an account from the desktop app is easier than typing one in: close the
desktop app, then copy the contents of its data directory (`~/.local/share/nieuwser/` on
Linux: the `accounts` folder and the `active-account` file) into `.adds/nieuwser/data/` on the
reader, so that `.adds/nieuwser/data/active-account` exists.

1. Install [NickelMenu](https://github.com/pgaskin/NickelMenu) (it needs firmware 4.6 or
   later, and does not support firmware 5).
2. Connect the reader over USB and extract `nieuwser-<version>-kobo.zip` at the top of its
   storage. This adds `.adds/nieuwser/` and the menu entry `.adds/nm/nieuwser`. The `.adds`
   folder is hidden on most systems.
3. Eject the reader, turn Wi-Fi on, and choose **Nieuwser** in the NickelMenu menu.

The power button quits Nieuwser, after which the reader restarts into its normal software.

## Requirements

- Rust stable (edition 2024)
- On Linux: `pkg-config`, plus fontconfig and FreeType development headers
  (Debian/Ubuntu: `libfontconfig-dev libfreetype-dev`)
- A FreshRSS account and its server URL or API URL, e.g. `https://freshrss.example.net`
  or `https://freshrss.example.net/api/greader.php`

## Layout

```
crates/nieuwser-core/   API client, models, SQLite store, sync engine, reader conversion
crates/nieuwser-cli/    headless sync/debug tool
apps/nieuwser/          Slint application (desktop, and an e-ink build for Kobo)
PLAN.md                 handoff plan, decisions, data model, and status
```

## Build and run

```sh
make build   # cargo build --release -p nieuwser

# Desktop app; first run opens the account dialog.
# Per-server/account databases live under the platform data directory.
# NIEUWSER_DATA_DIR overrides that root; NIEUWSER_DB forces a single database (and disables switching).
make run     # release build; use "make dev" for a debug build
```

Release builds are much faster; the debug build is only useful for quick iteration.

The CLI shares the same store and sync engine:

```sh
# Sync (password via env; avoid putting it in shell history)
FRESHRSS_PASSWORD=... cargo run -p nieuwser-cli -- \
  --base https://freshrss.example.net/api/greader.php \
  --email me@example.net --db ./nieuwser.db sync

cargo run -p nieuwser-cli -- --db ./nieuwser.db feeds
cargo run -p nieuwser-cli -- --db ./nieuwser.db items --stream all --limit 20
```

The CLI also accepts `NIEUWSER_API_URL`, `NIEUWSER_EMAIL`, and `NIEUWSER_DB`. The desktop app
accepts `NIEUWSER_DATA_DIR` to move the per-account profile root, and `NIEUWSER_DB` as a
single-database override that disables account switching.

## Development

```sh
make test-core    # core tests, skips the Slint app
make check-core   # quick type-check of the core crate
cargo fmt --all --check
```

`cargo build -p nieuwser` is the quickest way to build the app; avoid
`--workspace` while iterating.

### E-ink readers

`packaging/kobo/dev.sh` sets up an emulated e-reader and runs the e-ink build in it, and
`packaging/kobo/package.sh` cross-compiles the release archive; see "E-ink" in
[PLAN.md](PLAN.md).

### Optional compiler cache

For clean builds, install [sccache](https://github.com/mozilla/sccache):

```sh
cargo binstall sccache   # or: cargo install --locked sccache
```

The Makefile uses it automatically when it is on `PATH` and `RUSTC_WRAPPER`
is not already set:

```sh
make build
make sccache-stats
```

To use it outside `make`, set `RUSTC_WRAPPER=sccache`. `SCCACHE_DIR` selects
the local cache directory; sccache can also use shared backends such as S3 or
GCS. Cargo's incremental `target/` cache already covers normal local rebuilds,
so sccache mainly helps clean builds and sharing results across checkouts.
`mold`/`lld` can additionally speed up linking.

Current status and open work are tracked in [PLAN.md](PLAN.md).

## Releasing

The release workflow runs when a GitHub release is published, or manually with
`workflow_dispatch` and an optional version override. A published release uses its tag as
the version and gets the assets attached directly. A manual run with no existing release
creates a **draft** GitHub release instead.

Assets produced:

- Linux x86_64/aarch64: `.AppImage`, `.deb`, `.tar.gz`
- macOS universal: `.dmg` and a CLI `.zip`
- Windows x64: `.msi` and a portable `.zip`
- Kobo e-readers: `-kobo.zip` (see above)
- `SHA256SUMS.txt`

Builds are unsigned: the macOS app is ad-hoc signed only, and the Windows packages have no
code-signing certificate, so Gatekeeper/SmartScreen will warn. Review the draft release and
publish it manually. Local packaging scripts live in `packaging/`.

The Linux AppImage bundles the X11 keyboard libraries winit loads at runtime. Run it with
`--integrate` to install its desktop entry and icon into the user application menu.

## License

GPL-3.0-or-later (see `Cargo.toml`).
