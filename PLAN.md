# Nieuwser — Handoff Plan

A native FreshRSS desktop client in Rust. Linux is the primary target; Windows and macOS
must remain buildable. Slint is the UI toolkit for the prototype.

## Decisions

- **UI:** Slint. The UI must stay replaceable, so all business logic lives in `nieuwser-core`.
- **Article view:** block-level document IR (headings, paragraphs, lists, quotes, code, rules,
  tables, images) rendered with native Slint widgets; inline links open externally. No embedded
  webview or Blitz. See UI for the layout.
- **Search:** SQLite FTS5 over title, author, summary, and content, using prefix terms with a
  feed-title fallback. Existing rows are backfilled once on migration.
- **Network safety:** HTTP response bodies are bounded. Remote images reject private, loopback,
  link-local, and metadata addresses; resolve and pin public addresses; do not follow redirects;
  enforce byte/pixel limits before decoding; and cap concurrent fetches.
- **Sync:** FreshRSS Google Reader API (`/api/greader.php`), not Fever.
- **Storage:** SQLite via `rusqlite`; metadata kept indefinitely, ~500 MB default budget for
  article bodies and media. Never evict unread/starred bodies. Oldest read/unstarred bodies are
  cleared after sync; a cleared body is fetched again when the article is opened.
- **Offline:** yes. Local changes are written to an outbox and replayed on the next sync.
- **Auth:** the settings dialog exchanges the password for a FreshRSS auth token via ClientLogin.
  Only the token is stored locally; the password is never persisted.
- **Release:** publishing a GitHub release, or running the Release workflow manually, builds
  Linux, macOS, and Windows packages and creates/updates a draft release with `SHA256SUMS`.
- **Scope:** single account, no feed management in the initial PoC.
- **Figma:** Slint's one-way "Figma to Slint" importer; imported screens go in `ui/imported/`
  and are not hand-edited.

## Repo layout

```
crates/nieuwser-core/   API client, models, SQLite store, sync engine, reader conversion
crates/nieuwser-cli/    headless sync/debug tool
apps/nieuwser/          Slint application
.opencode/skills/       vendored Slint AI skill (gitignored; see AI coding assistants)
opencode.json           opencode project config: skills path and the slint-docs MCP server
PLAN.md                 this file
```

The core crate has no UI dependencies. The CLI and UI both use the same store and sync engine.

## FreshRSS sync

Base URL is the server's API address, e.g. `https://freshrss.example.net/api/greader.php`.

1. **Auth:** `POST /accounts/ClientLogin` with `Email` and the *API password*. Response is plain
   text; use the `Auth=` line as `Authorization: GoogleLogin auth=<Auth>`.
2. **CSRF:** `GET /reader/api/0/token`; send the result as `T=` on writes.
3. **Metadata:** `subscription/list?output=json`, `tag/list?output=json`,
   `unread-count?output=json`. `output=json` is mandatory.
4. **Push before pull:** replay `outbox` via `edit-tag` (repeated `i=`, `a=`, `r=`) and
   `mark-all-as-read`.
5. **Pull:** `stream/contents/{stream}?output=json&n=500&ot=<seconds>&c=<continuation>`.
   `ot` is "newer than", in seconds; `nt` is only an upper bound. `continuation` anchors
   pagination. Initial sync caps at 5,000 items; later syncs page until exhausted.
6. **Reconcile:** fetch unread IDs (`stream/items/ids` + `xt=.../read`) and starred IDs, then
   update local state. Only reconcile when the fetched set is complete (not capped/truncated).
   Then fetch contents for missing unread/starred IDs via `stream/items/contents` in batches of
   50, capped at 1,000 per sync (starred first).

Gotchas:

- `ot`/`nt` are seconds and bound the crawl time: use `ot` for items newer than the last sync,
  `nt` only for upper-bound pagination. Store the server's `updated` time from `stream/contents`
  as the next `ot` minus a short overlap; the newest item timestamp is not a safe watermark.
  `timestampUsec` is microseconds; `mark-all-as-read` `ts` is also microseconds (FreshRSS
  compares it with microsecond entry IDs).
- Feeds belong to exactly one folder in FreshRSS.
- IDs come in two forms: `stream/contents` returns
  `tag:google.com,2005:reader/item/<16-hex>`, while `stream/items/ids` returns the same ID as a
  decimal. Store the hex suffix locally, but send full item tags (or decimal IDs) to `edit-tag`
  and `stream/items/contents`: FreshRSS treats an all-digit bare ID as decimal and can misread
  an all-digit hex suffix. Match decimal IDs to local timestamps for reconciliation.
- Always send `Content-Type: application/x-www-form-urlencoded` on writes.
- Treat an empty `subscription/list` response as incomplete and never prune the local archive on it.
- Stop continuation paging on a repeated token or after 1,000 pages.

## Data model

The app keeps one SQLite database per normalized server URL + username under
`<data dir>/accounts/<key>/nieuwser.db`. `<data dir>/active-account` points at the current
profile. The previous single `<data dir>/nieuwser.db` is migrated on first launch if it contains
an account. Switching profiles writes the target account/token and restarts the app, so outboxes,
sync watermarks, feeds, and articles never cross accounts. `NIEUWSER_DB` is a single-database
override for tests/manual use and disables switching.

- `account` (single row per database): base URL, email, auth token.
- `folders`: FreshRSS label stream IDs and names.
- `feeds`: `feed/<id>`, title, URLs, icon, folder, unread count.
- `items`: raw ID, feed, title, author, timestamps, URLs, summary/content HTML, read/starred.
- `outbox`: pending read/unread/star/unstar/mark-all-read operations.
- `sync_state`: watermarks and timestamps.

Local state changes update `items` and enqueue an outbox row in one transaction. Remote state
pulled from the server updates `items` without enqueueing. A permanent 4xx push failure is
dead-lettered so it cannot block later operations; the sync report shows the dead count.

## UI

Adaptive three-pane layout: feed tree with unread counts, article list, reader pane.
Below 900 px the same panes switch to a single-pane layout: the article list and reader fill
the window, the feed tree becomes a drawer opened from the list header, and the reader gets a
back button. Escape closes the drawer or returns from the reader to the list. The article list
loads 300 items at a time and fetches the next page automatically when the list is scrolled to
within ten rows of its end (a page that fails or adds nothing is retried only after the next
scroll); empty states and a minimum window size keep the layout usable. Dragging the article
list down from its top refreshes (`PullToRefresh`, a `SwipeGestureHandler` around the `ListView`
that is only enabled at the top and while no sync is running). The feed tree, article
list, and reader fade into the pane background at an edge that has more content beyond it. The
pane dividers can be dragged, double-clicked to restore the default width, or focused with Tab
and moved with `←`/`→` (Shift for larger steps); they are exposed to assistive technology as
sliders. The hand-drawn controls (toolbar icon buttons, filter chips, shortcut key fields) are
reachable with Tab, activate with Enter or Space, and show a focus ring; they take focus from
Tab only, so clicking one never leaves a ring behind or moves focus away from the reader keys.
The icon-only toolbar buttons show their label in a tooltip (Slint's `Tooltip`) on hover.
The list can be filtered to all, unread-only, or read-only articles, and the
chosen filter is remembered. The list reconciles rows by article ID instead of replacing the
model, preserving scroll/selection across refreshes; the active row is kept in view when moving
with `j`/`k`. Feed unread counts are pill badges, right-aligned in a column with a
fixed minimum width. Window size and
position are stored in SQLite and restored on launch; Wayland position saves are skipped
because that compositor does not expose them.

Reader blocks use native `StyledText` with inline emphasis, code, and clickable links. The reader
renders the block model in an all-at-once `VerticalLayout` inside a `Flickable` (not a virtualized
`ListView`, so images and touch drags work reliably); title/meta are
leading blocks — the meta line is "feed · author · date", skipping empty parts — and a skeleton
covers the loading gap. With no article selected the reader shows a centered empty state
(`ReaderKind.empty`: app icon, "No article selected", and the current next-article key). Dates are absolute ("29 Feb 2024"), computed in UTC from the stored
`published` seconds so no timezone database is needed; the article list keeps its relative ages. Noto Emoji is bundled and registered as
Slint's emoji fallback. Article images and feed icons are fetched on demand, cached in SQLite,
rendered natively, and loaded with bounded concurrency; inline images are promoted out of
paragraphs. The reader text uses a copy of the system sans font whose line metrics are rewritten
at startup (`READER_LINE_HEIGHT`), because `StyledText` has no line-height property.

Both `ListView`s expose accessibility semantics: the lists have `accessible-role: list`, and every
feed and article row is a `list-item` with a composed label (unread/starred state, feed, age,
unread counts) plus item index/count/selected, enabled state, and a default action (select the
feed / open the article). Folders additionally report expandable/expanded with an expand action.
`reveal-article()` uses `ListView.ensure-row-visible()` with `ScrollBehavior.instant`, so holding
`j`/`k` never queues smooth-scroll animations; the shared `article-row-height` token still sizes
the rows.

UI type is sized in `rem` against `Window.default-font-size`, so every interface label scales
with that one value (body 1rem, secondary 0.733–0.867rem, headings 1.333–1.467rem). The base is
15px times the "Interface text size" setting, five steps from 90% to 130% stored as `text_size`;
boxes that hold text (dialogs, filter chips, count and key columns) are sized in rem or from
their label so they grow with it. The reader is
deliberately excluded: `ReaderText` and the reader title/meta keep absolute `px` so article text
doesn't change when only the interface is scaled. The reader has its own zoom instead
(`ReaderStyle.zoom`, 50–300% in 10% steps, stored as `reader_zoom`): `Ctrl` with `+`/`-`/`0`
zooms in, out, and resets, scaling the article's type and the 640 px column together so the line
length in characters stays the same.

Links open with the system browser. A second, configurable command is available for everything
else — `mpv` by default, for video/audio links that a browser would stream poorly. It is a
template stored in `sync_state` (`open_with_command`), default `mpv --force-window=yes {}`:
`shell-words` splits it into argv (no shell runs, so `|`, `&&`, and `$(…)` are literal), `{}` in
any argument becomes the article URL, and without a placeholder the URL is appended. `Shift+O`
and the article context menu ("Open with mpv") use it; an empty template hides both. Failures
surface as `Could not run mpv: …`, and the read-on-open setting covers both openers.

Keyboard-first: `j` next article, `k` previous, `↑`/`↓` scroll the reader, `r` toggle read,
`f` toggle star, `o`/`Ctrl+O` open the selected article(s) in the browser, `Ctrl+A` select all
articles in the current view, `Shift+↑`/`Shift+↓` extend the selected range in the list, `Esc`
close settings,
close the compact feed drawer, or return from the compact reader to the article list, `Ctrl+Z`
undo explicit read/star actions (session-scoped), and `?` opens the shortcut help. The help
draws the fixed keys as key caps (`KeyCap`/`HelpRow`) and gestures as plain text. Mark-all-read
asks for confirmation. The five command keys are editable from Settings → Keyboard shortcuts;
bindings are stored in SQLite. Reader/navigation keys are fixed. In both layouts, three quick
presses of Space/`↓`/PageDown advance to the next article once the reader is at the bottom, and
Shift+Space/`↑`/PageUp go to the previous one at the top. A progress hint appears while the
gesture is counting; at the first/last article the presses fall back to scrolling. In the
compact reader, swipe up at the bottom or down at the top to switch to the next/previous article
with a live preview of the adjacent article, and swipe right returns to the article list.
Double-clicking or middle-clicking an article row opens it in the browser; the reader toolbar
also has a globe button for the selected article.
After a read/star change an "Undo" toast (`undo-toast`) offers the same undo for six seconds. It
appears for changes to several articles, and for single ones only in the compact layout, where
the status line with the `Ctrl+Z` hint is hidden.
Mark-read-on-open is optional in Settings (default on) for both the reader and "Open in browser".
The theme follows the system by default and can be forced to light or dark in Settings; the
choice is stored locally (`color_mode`) and also switches the standard Slint widget palette. In
system mode the palette's scheme is left unset so Slint tracks the OS, and `Theme.dark` is read
back from the lightness of the palette's background.

## Release

`.github/workflows/release.yml` runs on a published GitHub release or manual dispatch. It builds:

- Linux x86_64/aarch64: AppImage, `.deb`, `.tar.gz`
- macOS universal: `.dmg` and CLI `.zip` (ad-hoc signed)
- Windows x64: `.msi` and portable `.zip` (unsigned)
- `SHA256SUMS.txt` on a draft GitHub release

Linux packaging bundles the dynamically loaded xkbcommon libraries, supports
`AppImage --integrate`, and produces reproducible `.tar.gz`/`.deb` files. CI smoke-tests the
AppImage under Xvfb, runs clippy, formatting, and the full test suite. macOS/Windows packaging
paths exist but have not yet been exercised by a GitHub release run.

## Android (assessed, deferred)

Status: not started; deferred on 2026-10-22. No Android SDK/NDK or Rust Android targets are
installed in the dev environment, so this is an assessment from the code and Slint 1.18.1
documentation (the Slint version at the time), not a verified build.

Feasible: Slint 1.19 supports Android through `backend-android-activity-06`. The app must be a
`cdylib` exporting `android_main`, call `slint::android::init(app)`, target API 26+, and use the
Skia renderer (the only Android renderer). `cargo apk` is the shortest build path.

Already suitable:

- `nieuwser-core` is UI-agnostic with no Linux-only dependencies. Bundled `rusqlite` keeps FTS5
  available; `reqwest`/rustls already pulls the Android platform verifier; `tokio`, `image`, and
  `scraper` cross-compile.
- The compact single-pane layout already activates below 900 px.

Blockers and required work:

1. **`arboard` does not compile for Android.** It is only used for "copy selected links"
   (`set_clipboard_text` in `apps/nieuwser/src/main.rs`). Make it non-Android and disable that action initially, or
   add a JNI `ClipboardManager` helper.
2. **Binary-only entry point.** `apps/nieuwser/src/main.rs` owns `main`. Add a library target
   (`crate-type = ["cdylib", "rlib"]`), move startup into a shared `run()`, and export
   `#[unsafe(no_mangle)] android_main` that calls `slint::android::init`.
3. **Database path.** `directories::ProjectDirs` returns `None` on Android, leaving an unwritable
   relative fallback (`data_root` in `apps/nieuwser/src/accounts.rs`). Pass
   `AndroidApp::internal_data_path()` into the app instead.
4. **External links.** `open_external` spawns `xdg-open`/`open`/`cmd`
   (`open_external` in `apps/nieuwser/src/main.rs`); Android needs a JNI `ACTION_VIEW` intent.
5. **Window constraints.** `min-width: 560px; min-height: 480px`
   (`MainWindow` in `apps/nieuwser/ui/app.slint`) exceeds phone dimensions. Lower them or make them
   desktop-only.
6. **Manifest/config:** `INTERNET` permission, app ID, icon, and a cleartext-HTTP policy for
   self-hosted FreshRSS servers (HTTPS needs none).
7. **Background sync.** The 15-minute `slint::Timer` only runs while the activity is alive. Sync
   on launch/resume first; real background sync needs WorkManager or a foreground service.

Notes from Flectar Mail (read on 2026-12-08, not built here): a Slint 1.19 app that ships on
Android, <https://github.com/flectar/mail>. It is AGPL-3.0, so take the approach, not the code.

- **Host crate.** Its Android build is a separate `cdylib` crate (`platform/android`) that depends
  on the app as a library and alone pulls in `jni`, `backend-android-activity-06`, and
  `renderer-skia`. That keeps Android dependencies out of the desktop build and is a tidier form
  of blocker 2: the app crate only gains an `rlib` with `run()`.
- **`cargo apk` is enough to start.** Flectar uses a Gradle project with its own `NativeActivity`
  subclass because Java calls back into Rust (OAuth, notifications). Such an activity must call
  `System.loadLibrary` itself or those callbacks fail with `UnsatisfiedLinkError`. Nieuwser needs
  this only once it adds WorkManager sync or share intents.
- **Safe area.** `Window.safe-area-insets` (built into Slint 1.19) must be subtracted on all four
  sides or content sits under the status and gesture bars; the compact breakpoint should use the
  inset-adjusted width.
- **Back.** Since Slint 1.18 the Android backend delivers Back as `Key.Back` and finishes the
  activity when no element accepts it. Handle it in the main key handler with the same chain as
  `Esc` (drawer, dialogs, compact reader → list) and reject it at the top level so Android leaves
  the app. A key needs a focused element, which a phone may lack after a tap; Flectar patched the
  backend to send Back as a window close request instead, so check that focus survives taps.
- **On-screen keyboard.** `Window.virtual-keyboard-position`/`-size` exist; the login and
  settings dialogs must keep their buttons reachable while the keyboard is open.
- **Cleartext HTTP.** The policy for self-hosted servers (blocker 6) goes in a
  `network_security_config.xml` referenced from the manifest; trusting user-installed
  certificates there also covers self-signed HTTPS.
- **Known Slint 1.19 bugs.** The Android backend hits a `todo!()` on pointer scroll (mouse wheel
  or touchpad, e.g. a Chromebook or DeX; Slint #14494, fixed by PR #14495), and flings do not
  start when the system reduces motion, which Battery Saver also triggers (Slint PR #13630).
  Check whether the Slint version in use has both fixed before carrying patches.

Resume checklist: install the `aarch64-linux-android` (and optionally `x86_64-linux-android`)
targets plus NDK/SDK/JDK; add the Slint feature and library target; gate `arboard`; pass the
Android data path; add the link-opening JNI shim; relax the size constraints; apply the safe-area
insets; handle Back; build an APK; then add an Android job to CI.

Effort estimate: a launching APK with the current UI is roughly half a day to a day once the SDK
is installed; a usable mobile build is a few days; production background sync, signing, lifecycle
handling, and device testing are materially more.

## E-ink (assessed, deferred)

Status: not started; assessed on 2026-10-23 from the code, Slint 1.18.1 sources, FBInk, Plato,
and KOReader/koreader-base. No e-reader hardware, koxtoolchain, or cross targets are installed
here, so this is not a verified build.

Feasible: yes for Linux-based e-readers (Kobo, Kindle, PocketBook, Cervantes, reMarkable) with a
custom Slint platform. Android-based e-readers are the easier route: use the Android section and
let the OS handle refresh. "Swiftly" means low-latency page turns, not animations: partial e-ink
updates are roughly A2 ~120 ms, DU ~260 ms, and GL16/GC16 ~450 ms; full flashes take seconds.

Already suitable:

- `nieuwser-core` is UI-agnostic, native Rust, and has no browser/webview dependency. The compact
  single-pane layout already fits 6–8" screens.
- Slint 1.18.1 has a software renderer with dirty-region output, RGB565/RGBA targets, and a
  `/dev/fb0` display path (`i-slint-backend-linuxkms`, `SLINT_BACKEND_LINUXFB`, software renderer,
  `SLINT_SCALE_FACTOR`). Our headless UI test already drives the UI through
  `MinimalSoftwareWindow`.
- FBInk handles Kobo/Kindle/PocketBook/Cervantes/reMarkable framebuffer quirks and exposes
  `fbink_refresh_rect` with DU/A2/GL16/GC16 waveform modes plus input scanning; Rust bindings
  exist (`fbink-sys`, `fbink-rs`). FBInk is GPLv3+, compatible with this GPL-3.0-or-later app.
- Plato is a native Rust Kobo reader with its own framebuffer/input modules and update modes;
  KOReader/koreader-base document the device matrix and waveform tuning.

Blockers and required work:

1. **E-ink refresh.** Slint's LinuxFB path only memcpy's into `/dev/fb0`; it never issues the
   MXCFB/EPDC update ioctls, so Kobo/Kindle panels will not change. Take the dirty region returned
   by `SoftwareRenderer::render`, blit it, and call FBInk (or the device ioctls) with the right
   waveform. Prefer partial updates and run a periodic full GC16 to clear ghosting.
2. **Input.** The LinuxKMS backend's libinput path uses udev (`new_with_udev`, seat0), which
   e-readers do not run. Add evdev input (or libinput `new_from_path`), identify the touchscreen
   with FBInk's `fbink_input_scan`, handle rotation/coordinate quirks, and map hardware page
   buttons.
3. **UI profile.** A 6" Kobo is ~1072 px wide at scale 1, so the `<900 px` compact breakpoint does
   not fire; force compact mode. Add a DPI/scale pass (15 px text is tiny at 300 dpi), larger touch
   targets, no hover/double-click dependence, and an on-screen keyboard for account setup (or
   provision the token via the CLI/config). Hide the shortcut editor.
4. **E-ink behavior.** Disable animations and live swipe previews, use page-based reader movement,
   force a high-contrast light palette, and cap memory: the image cache can reach ~190 MB worst
   case and the reader cache is desktop-sized. Use Gray8/RGB565 targets, skip Noto Emoji, and
   bundle a text font (fontique otherwise links fontconfig).
5. **Build/runtime.** Gate `arboard` (X11 clipboard) and `open_external`; bundle CA roots
   (`webpki-roots`) because e-readers lack a platform store; test SQLite WAL on FAT32 (or put the
   DB on ext4) and keep the rollback-journal fallback; there is no window manager, clipboard, or
   browser.
6. **Deployment.** Kobo: `/mnt/onboard/.adds/` + KFMon/NickelMenu (which stops Nickel); Kindle:
   `/mnt/us` + KUAL; PocketBook has InkView quirks. Sync on launch; the 15-minute timer only runs
   while the app is open.

### Cross-compiling with koxtoolchain

koxtoolchain is not Rust: it builds GCC/C toolchains with crosstool-NG. Rust supplies the target
std; the toolchain supplies the linker, sysroot, and C compiler for bundled C dependencies
(SQLite, FBInk, TLS). The e-ink platform backend must exist first; cross-compiling the current
winit/X11 build will link libraries the device does not have.

Kobo (ARMv7 hard-float), following Plato's proven settings:

```sh
git clone https://github.com/koreader/koxtoolchain
cd koxtoolchain
./gen-tc.sh kobo
source refs/x-compile.sh kobo env bare   # adds ~/x-tools/arm-kobo-linux-gnueabihf/bin to PATH
rustup target add arm-unknown-linux-gnueabihf
export CC_arm_unknown_linux_gnueabihf=arm-kobo-linux-gnueabihf-gcc
export AR_arm_unknown_linux_gnueabihf=arm-kobo-linux-gnueabihf-ar
export CXX_arm_unknown_linux_gnueabihf=arm-kobo-linux-gnueabihf-g++
cargo build --release -p nieuwser --target arm-unknown-linux-gnueabihf
```

Workspace `.cargo/config.toml`:

```toml
[target.arm-unknown-linux-gnueabihf]
linker = "arm-kobo-linux-gnueabihf-gcc"
rustflags = ["-C", "target-feature=+v7,+vfp3,+neon"]
```

Other families use their own TC prefixes: `kobov4`/`kobov5` →
`arm-kobov4-linux-gnueabihf`/`arm-kobov5-linux-gnueabihf`; `kindlepw2` →
`arm-kindlepw2-linux-gnueabi` (soft-float, so match it with a soft-float Rust target);
`kindlehf` → `arm-kindlehf-linux-gnueabihf`; PocketBook and Cervantes have their own. Use `file`
and `readelf -A`/`readelf -V` to verify the ABI and GLIBC symbols. Rust's prebuilt std needs
glibc >= 2.17, so old Kindles may need a musl target or a std built with the TC sysroot
(`-Z build-std`, nightly).

Cargo snags: `libsqlite3-sys` bundled uses the `cc` crate (the `CC_<target>` variables above);
`reqwest`'s default rustls provider is aws-lc-rs, which may need extra CMake/cross setup—prefer
`rustls-no-provider` + `rustls`/ring if it fights back. Build FBInk as a static library with the
same TC (`make static` with the env sourced, plus the right `KOBO`/`KINDLE` variable) and link it
from a small `-sys` crate. Bundle CA roots. Test the binary with `readelf` before copying it to
the device.

Effort estimate: a weekend proves the framebuffer/refresh/input pipeline on one Kobo; a pleasant
Kobo build is a few weeks; Kindle/PocketBook and polish are longer. Android e-readers are the
shortest path if that device class is acceptable.

## Milestones

- **M0 — scaffold/core:** workspace, API client, store, sync engine, CLI. *(done)*
- **M1 — read-only UI:** Slint three-pane shell backed by the store; refresh and article view. *(done)*
- **M2 — offline writes:** read/star/mark-all, outbox replay, background sync. *(done)*
- **M3 — polish:** keyboard, search, themes, settings/onboarding, cache budget. *(done)*
- **M4 — content:** reader document IR, image cache, feed icons. *(done)*
- **M5 — hardening:** large accounts, retries, packaging. *(substantially done; see Next up)*

## Current status

Everything described above is implemented. `cargo fmt --all --check`,
`cargo clippy --workspace --all-targets --locked -- -D warnings`, and `cargo test --workspace`
pass; GitHub CI runs the same on the test matrix.

Validated:

- Local FreshRSS dev server (9 feeds, 157 items): first sync 1.6 s, incremental sync 29 ms,
  unread/starred backfill, microsecond mark-all cutoff, modified-article pickup via the `ot`
  watermark, read/star round-trips, onboarding, token reuse, expired-token re-prompt, and
  on-demand article restore after cache eviction.
- 10,000-item mock account (5,000 unread): initial sync 3.1 s, then 1,000/sync backfill converged
  after five syncs (~1.8 s each) with a 15 MiB database and an empty outbox.
- Linux packaging locally: AppImage, `.deb`, and `.tar.gz` build; repeated `.tar.gz`/`.deb`
  builds are byte-identical.
- Dead-letter/permanent-4xx is mock-only: the dev server accepts malformed requests.

Known issues:

- Reader layout still needs explicit widths on the body `ReaderText` chunks: a `StyledText`
  without a `width` reports its unwrapped preferred width, which overflows the reading column.
- Text selection in the reader was tried and reverted: Slint 1.19's `selectable` `StyledText`
  grabs the mouse on an ordinary press, so dragging selected text instead of scrolling. Revisit
  if Slint grows a way to select without competing with the Flickable's drag gesture.

Next up:

1. Finish M5: a live permanent-4xx/dead-letter case and an end-to-end release run that
   exercises macOS and Windows packaging in CI.
2. Platform-native styling, fonts, and menu integration.

## How to run

```sh
# build everything
cargo build

# sync against a server (password via env; do not put it in shell history)
FRESHRSS_PASSWORD=... cargo run -p nieuwser-cli -- \
  --base https://freshrss.example.net/api/greader.php \
  --email me@example.net --db ./nieuwser.db sync

# inspect
cargo run -p nieuwser-cli -- --db ./nieuwser.db feeds
cargo run -p nieuwser-cli -- --db ./nieuwser.db items --stream all --limit 20

# UI; first run opens the account dialog. Profiles live under the platform data directory.
# NIEUWSER_DATA_DIR overrides the profile root; NIEUWSER_DB forces one database.
cargo run -p nieuwser
```

## AI coding assistants

The official Slint skill and docs MCP server from
[slint-ui/ai-plugins](https://github.com/slint-ui/ai-plugins) are installed for opencode:

- `opencode.json` registers `.opencode/skills` and the remote `slint-docs` MCP server
  (`https://docs.slint.dev/mcp`) for searching the Slint documentation.
- `.opencode/skills/slint/` holds the vendored skill (`SKILL.md` plus `setup.md`,
  `tools-install.md`, and `reference/`). It is gitignored because it is generated upstream;
  re-copy it from a fresh checkout of `slint-ui/ai-plugins` to update. Restart opencode after
  installing or editing it.
- The skill's runtime-debugging MCP server is opt-in: `make slint-mcp` runs the app with
  `--features slint/mcp`, `SLINT_EMIT_DEBUG_INFO=1`, and `SLINT_MCP_PORT=9315`. It exposes the UI
  tree, properties, screenshots, and synthetic clicks/drags at
  `http://127.0.0.1:9315/mcp` (Streamable HTTP). Add `SLINT_BACKEND=headless` when there is no
  display, e.g. in CI or a container. The `mcp` feature is passed on the command line and is
  deliberately not a `Cargo.toml` feature, so normal builds and CI are unaffected.

## Conventions

- Keep functions straightforward; do not split every step into a helper.
- Comments only where the reason is not obvious.
- Core code must build on Linux, Windows, and macOS; no Linux-only dependencies.
- Commit in small, working increments.

## Open questions

- Final app name.
- Whether to add an optional Blitz/HTML renderer for full fidelity after v1; the block reader
  remains the default and Blitz is explicitly out of scope for now.
- Feed management timing.
- Android support: assessed as feasible but deferred; see the Android section for blockers and a
  resume checklist. Decide whether to pursue it after M5.
- E-ink support: assessed as feasible but deferred; see the E-ink section for blockers and the
  koxtoolchain cross-compile sketch. Decide between a native Kobo build and Android e-readers
  after M5.
