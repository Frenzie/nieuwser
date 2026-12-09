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

## E-ink (Kobo build started)

Status: the app builds for Kobo with `--no-default-features --features eink` and runs in an
emulated reader (see "Developing with the emulator"): it draws through the stock kernel's e-ink
driver and answers touch. The target device is a Kobo Libra 2, which the emulator does not
offer. It has been started on one (see "Seen on a Libra 2"), which turned up two bugs; their
fixes, and everything written after them, have not been back on the device. Kindle is assessed
only.

Android-based e-readers remain the easier route: use the Android section and let the OS handle
refresh. "Swiftly" means low-latency page turns, not animations: partial e-ink updates are
roughly A2 ~120 ms, DU ~260 ms, and GL16/GC16 ~450 ms; full flashes take seconds.

### What exists

- `apps/nieuwser/src/eink/`: a Slint platform in plain Rust, with no C library. `panel.rs` maps
  `/dev/fb0` and sends refresh ioctls, `input.rs` decodes touch and buttons, `mod.rs` is the
  platform and event loop (`poll` on the input devices and a wake-up pipe).
- Cargo features on the app: `desktop` (default; winit, FemtoVG, clipboard) and `eink`. The
  workspace `slint` dependency no longer names a backend.
- Display: `mxc_epdc_fb` with `MXCFB_SEND_UPDATE_V2` (Kobo Mk.7 and later i.MX boards, Libra 2
  included) and `hwtcon` (MediaTek: Clara BW/Colour, Libra Colour), chosen by the framebuffer's
  driver name. Like Plato, it draws in the depth and rotation Nickel left (8, 16, or 32 bpp;
  32-bit pixels are blue-first on i.MX and red-first on hwtcon), so there is no mode to switch
  or restore. Older boards (`MXCFB_SEND_UPDATE_V1_NTX`) and sunxi
  (Elipsa, Sage) are not supported.
- Refresh policy: small changes use the AUTO waveform, changes over 60% of the screen use
  GLR16 (REAGL), every sixth of those and the first frame flash with GC16. A frame is only drawn
  once animations have settled, or after 500 ms. Details taken from KOReader and FBInk: regions
  of 1 px are dropped, hwtcon regions are aligned to 16 px, GLR16 is a full update on hwtcon,
  the panel controller is woken before each update, and nothing waits for completion (the wait
  ioctl is unreliable on the Libra 2).
- Touch: one finger, tolerant of the slot, "snow", and "phoenix" protocols. Nickel turns the
  framebuffer to follow how the reader is held (a Libra 2 reports rotation 1 or 3 in portrait,
  depending on which side the buttons are), so the swap and mirroring of the touch axes, and
  which page button is "back", are derived from the rotation with Plato's scheme. `panel.rs`
  has a table keyed on the model number from `/mnt/onboard/.kobo/version` with one row for
  the Libra 2 and a default.
- A profile copied from a desktop carries that window's size; the e-ink build ignores it.
- Auto-rotation: Kobo's motion sensors report how the reader is held as `EV_MSC`/`MSC_RAW`
  values (0x17 to 0x1a), which a per-model table turns into a rotation (the Libra 2's is
  Plato's). The framebuffer's rotation is never changed, since the kernels differ in how they
  take that; the window is drawn turned with the software renderer's `RenderingRotation`, and
  the touch layout and page buttons are recomputed. `NIEUWSER_EINK_ROTATION=0..3` fixes the
  rotation instead. Turned drawing and touch were tried in the emulator by forcing a rotation;
  the sensor itself needs a real reader.
- Buttons: power and sleep cover quit, page buttons send PageUp/PageDown, home sends Escape.
- On-screen keyboard: `ui/virtual_keyboard.slint`, adapted from Slint's `virtual_keyboard`
  example (MIT). The `on-screen-keyboard` window property, set in the e-ink build, shows it
  while a text field has the focus; its keys become key events for that field. The settings
  dialog shrinks above it and scrolls the focused field into view. The text cursor does not
  blink on e-ink (`cursor_flash_cycle`).
- Look: `Theme.eink`, set in the e-ink build, makes the palette black on white with one light
  gray for the selection, and removes shadows, the dimming behind dialogs and drawers, and the
  scroll fades. The build uses Slint's `material` widget style, whose fields have solid dark
  outlines (chosen in `build.rs`; the default style's outlines are pale gray). Settings with
  no use on a reader are hidden: theme, external program, keyboard shortcuts.
- Fonts come from `fonts/` next to the binary (`NIEUWSER_FONT_DIR` overrides).
- `getauxval` is defined in the binary on ARM, because the `kobo` toolchain's glibc lacks it.
- `packaging/kobo/nieuwser.sh` is the launcher: it stops Nickel (asking first, then killing
  what is left after five seconds, since Nickel does not always go), runs the app with its
  data in `.adds/nieuwser/data` and its output in `.adds/nieuwser/nieuwser.log`, and reboots
  afterwards to get Nickel back. It flushes the log to storage ten seconds after the start, so
  that a forced restart does not lose it.
- An account can be typed in on the reader, or copied from a desktop: with the desktop app
  closed, copy its data directory's `accounts` folder and `active-account` file into
  `.adds/nieuwser/data/`. A copied profile has not been seen working on a reader yet.
- Environment: `NIEUWSER_SCALE` overrides the scale factor (default dpi/150, so 2 at 300 dpi);
  `NIEUWSER_EINK_SIZE=1264x1680` or `NIEUWSER_EINK_DUMP=frame.pgm` replaces the framebuffer by a
  screen in memory, which runs on a desktop; `NIEUWSER_EINK_LOG=1` prints the input devices,
  every input event with what it was decoded to, and each update. An empty file
  `.adds/nieuwser/debug` makes the launcher set it and flush the log every ten seconds.

### Seen on a Libra 2 (2026-12-08)

From the log of a first run of the release archive on a real reader:

- The model is recognised, and the framebuffer is `mxc_epdc_fb`, 1264x1680 at 32 bpp with
  1280 pixels per row. No refresh call failed, so `MXCFB_SEND_UPDATE_V2` is accepted.
- The rotation was 3, not the 1 that FBInk and Plato give for upright: Nickel had turned the
  screen for the way the reader was held. Touch assumed rotation 1 and was off. Fixed since
  by deriving the layout from the rotation; not confirmed on the device.
- Input devices: `event0` "Elan Touchscreen" (range 1680x1264), `event1` "kx122-accel" (the
  motion sensor), `event2` "P15USB30216C", `event3` "gpio-keys", `event4` "bd71828-pwrkey".
- With a profile copied from a desktop the app panicked in the renderer, because it restored
  the desktop window's size. Fixed since; not confirmed on the device.

### Known gaps

- Changing or adding an account restarts the app by starting a second copy and exiting. Under
  the launcher that exit reboots the reader. Signing in on the reader therefore probably ends
  in a reboot, after which the account should be there; not tried. The launcher or the app
  needs a restart that stays inside one launcher run.
- The touch decoder treats a touch size or pressure of 0 as the finger lifting on every
  reader. KOReader does that only on the models that mean it; if a Libra 2 sends 0 during a
  touch, taps are lost. The debug log would show it.
- Auto-rotation has a table row for the Libra 2 only, taken from Plato and never seen
  working. Forma, Libra H2O, Sage, Elipsa and Libra Colour have a sensor and no row. There is
  no setting to lock the rotation, only the environment variable.
- Key presses on the on-screen keyboard use the ordinary partial update. `Update::Fast` (DU)
  exists and is unused; whether typing lags can only be judged on a panel.
- Still gray in the e-ink look: button fills, the checkbox, placeholder text, and the globe
  icon in the reader toolbar. They come from the widget style and the icons.
- Quitting reboots. There is no suspend: the power button and the sleep cover quit.
- Wi-Fi has to be on before starting; nothing brings it up or shows its state.
- `open_external` and the "open in browser" actions are still there and do nothing useful.
- Only `MXCFB_SEND_UPDATE_V2` and hwtcon readers are supported.

### Developing with the emulator

`packaging/kobo/dev.sh` wraps [eink-emulator](https://github.com/katadelos/eink-emulator), a
QEMU fork that boots stock reader firmware. Everything it fetches goes to `.eink/` (ignored).

```sh
packaging/kobo/dev.sh setup   # emulator (builds QEMU) and firmware download; ~3 GB
packaging/kobo/dev.sh boot    # headless; returns when SSH answers (a minute or two)
packaging/kobo/dev.sh run     # package (fetches the toolchain once), copy over, start
packaging/kobo/dev.sh shot /tmp/screen.png
packaging/kobo/dev.sh tap 156 385
packaging/kobo/dev.sh shell cat /mnt/onboard/.adds/nieuwser/nieuwser.log
packaging/kobo/dev.sh off
```

- The emulated model is a Tolino Shine 5, which is a Kobo Clara BW inside (MediaTek, hwtcon,
  1072x1448, firmware 5). It is the only Kobo-family model the emulator can set up without a
  dump from a real device; its other Kobo models (Clara 2E, Clara Colour, Libra Colour) need
  one, and there is no Libra 2. So the emulator exercises the shared code and the hwtcon path,
  not the Libra 2's `mxc_epdc_fb` path, its touch orientation, or its page buttons.
- Without GTK or SDL development files QEMU builds headless only; with them, drop `--headless`
  in `dev.sh` for a window (`P` is the power button).
- The scripts need `zstd`, `zip`, `python3`, and QEMU's build dependencies, and take the
  fonts from `/usr/share/fonts/truetype/noto` (`NIEUWSER_FONTS` overrides).
- Typing on the on-screen keyboard was tried here with injected taps: an address into the
  server field, with shift and the symbols page.
- The emulated reader makes outbound connections and its firmware has a CA bundle at
  `/etc/ssl/certs/ca-certificates.crt`; a sync from inside it has not been tried.

`packaging/kobo/package.sh` makes `nieuwser-<version>-kobo.zip` (`dev.sh` uses it too): the
app in `.adds/nieuwser/` and a NickelMenu entry in `.adds/nm/nieuwser`, to extract at the top of
a reader's storage. CI builds it on every push and the release workflow attaches it.
NickelMenu does not support firmware 5, so the emulated reader cannot test the menu entry.

### Verified (2026-12-08)

With the prebuilt koxtoolchain 2026.08 toolchains, Rust 1.100.1, and `qemu-arm-static`:

- `nieuwser-cli` (core, bundled SQLite, reqwest/rustls with aws-lc) builds for Kobo
  (`armv7-unknown-linux-gnueabihf`, `kobo` TC) and for pre-5.16.3 Kindles
  (`armv7-unknown-linux-gnueabi`, `kindlepw2` TC, soft-float ABI). Both run under emulation:
  they create and query the database and complete an HTTPS request. aws-lc-sys and SQLite
  cross-compile without extra setup; the ring fallback is not needed.
- The binaries reference no glibc symbol newer than 2.12, with one exception: Rust's std calls
  `getauxval` (glibc 2.16), which the `kobo` (2.15) and `kindlepw2` (2.12) sysroots lack, so the
  link fails until something provides it (below). `kobov4`, `kobov5`, and `kindlehf` have it.
- The real `ui/app.slint` renders from a Kobo-ABI binary with only Slint's software renderer:
  1072x1448 at scale factor 2 into an 8-bit gray buffer through a custom `TargetPixel`. That
  binary needs only glibc, libgcc_s, and libdl. With `RepaintBufferType::ReusedBuffer`, moving
  the list selection repainted a 1032x512 region instead of the screen. A full frame took 4 ms
  on the x86 host; device speed is unmeasured.
- At scale factor 2 a 1072 px panel is 536 logical px wide, so the existing `<900 px` compact
  layout applies by itself and text is a readable size.
- Without a CA store the HTTP client fails to build ("No CA certificates were loaded from the
  system"). Pointing `SSL_CERT_FILE` at a PEM bundle works, so the launcher can ship one.

- In the emulated Tolino Shine 5 the `eink` build of the app draws the account dialog through
  hwtcon at 8 and at 32 bpp, and a tap injected at a checkbox toggles it, also with the
  picture turned to landscape. The binary's newest glibc symbol version is 2.15.

Not verified: Wi-Fi and a sync on any reader, and on a real panel anything beyond what "Seen
on a Libra 2" lists. The lifecycle notes below are from KOReader's source, not from
experiments.

### Targets

| Toolchain | Devices | glibc | Rust target | Notes |
|---|---|---|---|---|
| `kobo` | every Kobo before firmware 5 | 2.15 | `armv7-unknown-linux-gnueabihf` | needs the `getauxval` shim; KOReader ships one build from this TC |
| `kobov5` | Kobo/Tolino on firmware 5.x | 2.35 | same | different install layout and Nickel restart |
| `kindlepw2` | Kindle PW2 and later, firmware < 5.16.3 | 2.12 | `armv7-unknown-linux-gnueabi` | soft-float ABI; needs the shim |
| `kindlehf` | any Kindle on firmware >= 5.16.3 | 2.20 | `armv7-unknown-linux-gnueabihf` | detect by `/lib/ld-linux-armhf.so.3` |

All are 32-bit ARMv7 with NEON (Cortex-A7/A8/A9/A53). `kobov4` (glibc 2.19) is a variant KOReader
does not ship. Older Kindles (`kindle5`, `kindle`) and PocketBook have glibc 2.5–2.12 and are
out of scope.

### Architecture

- Slint features `std`, `renderer-software`, `compat-1-2`, `unstable-fontique-012` and no
  backend. Two features that the winit backend normally switches on must be requested from the
  internal crates at the exact Slint version: `i-slint-core/image-decoders` + `svg` (the embedded
  SVG icons do not compile without them) and `i-slint-common/fontconfig-dlopen` (otherwise the
  binary links `libfontconfig.so`, which e-readers lack; with it, a missing library is harmless).
- Fonts are registered through `fontique_012::shared_collection()` and set as the sans-serif
  and system-ui generic families.
- The platform owns one `MinimalSoftwareWindow(ReusedBuffer)`, sends
  `WindowEvent::ScaleFactorChanged`, renders into the mapped framebuffer with a `TargetPixel`
  for the panel format, and refreshes the bounding box of the dirty rectangles.
- `arboard` is gated out. `directories` and `open_external` are still compiled in; the launcher
  sets `NIEUWSER_DATA_DIR`.

### Display

The refresh ioctls are called directly, as Plato and KOReader do; an earlier draft linked FBInk
(GPLv3+), which worked but brought a C library for what is one struct per driver. KOReader
needs four Kobo paths and five Kindle paths, chosen from a per-model table:

- Kobo: `MXCFB_SEND_UPDATE_V1_NTX` (devices before Mk.7), `MXCFB_SEND_UPDATE_V2` (Mk.7: Clara HD,
  Forma, Libra, Nia, Libra 2, Clara 2E), `HWTCON_SEND_UPDATE` (MediaTek: Elipsa 2E, Libra Colour,
  Clara BW/Colour), and sunxi (Elipsa, Sage), where pixels do not go to `/dev/fb0` at all: an ION
  buffer is passed to `/dev/disp` with `DISP_EINK_UPDATE2`.
- Kindle: einkfb (K2–K4), mxcfb (Touch–Basic 2), Zelda (Oasis 2/3), Rex (PW4, Basic 3), and
  MediaTek (PW5 and later, Scribe, Colorsoft).

What a backend must get right, from `ffi/framebuffer_mxcfb.lua` and `platform/kobo/koreader.sh`:

- On Kobo the framebuffer is in whatever state Nickel left it. KOReader switches to 8 bpp
  portrait with FBInk's `fbdepth -d 8 -R UR` and restores it on exit; Nieuwser leaves the mode
  alone instead, because the kernels' rotation quirks differ per board and cannot be tested
  here. 8 bpp would save memory traffic and is worth trying on a device. Kindles are not
  switched.
- Stride is `line_length`, not `xres * bytes`. Update rectangles are in panel coordinates, are
  dropped when a side is 1 px or less (some kernels crash), and are aligned to 16 px on Kobo
  MediaTek.
- Waveforms: A2/DU for fast feedback such as the selection highlight, AUTO or GL16 for interface
  changes, REAGL/GLR16 for a page of text, GC16 with a flash for a full refresh. KOReader promotes
  every sixth page refresh to a flashing one and merges overlapping queued rectangles.
- Wait for completion after a full update and before the next GC16/REAGL one. On Libra, Libra 2,
  Clara 2E, and Nia the wait ioctl is unreliable and KOReader sleeps briefly instead.
- MediaTek Kindles need `MXCFB_SET_UPDATE_FLAGS_MTK` fast mode at startup or the driver promotes
  updates to REAGL; colour panels only use their colour waveforms on request.

### Input

- Find devices with FBInk's input scan (`libfbink_input`); KOReader falls back to
  `/dev/input/event0` (keys) and `event1` (touch) on Kobo and a per-model path on Kindle.
- Kobo touch has four protocols: standard multitouch slots, "snow" (no slots, lift is
  `BTN_TOUCH 0`: Clara HD, Forma, Libra, Clara BW/Colour), "phoenix" (lift is
  `ABS_MT_TOUCH_MAJOR 0`: Aura family, Glo HD, Nia), and single-touch on the oldest models.
  Coordinates default to swapped axes with X mirrored, with per-model exceptions, and only hold
  in portrait, which is why the framebuffer is forced to `UR`.
- Kobo keys: 116 power, 59 (35 on Elipsa) sleep cover, 193/194 page back/forward, 102 home.
- On Kindle the vendor framework keeps running, so grab the devices with `EVIOCGRAB`. There is
  no power key event; `lipc-wait-event com.lab126.powerd goingToScreenSaver,outOfScreenSaver,…`
  reports sleep and wake.

### Lifecycle

These were missing from the first assessment and are most of the work after pixels and touch.

Kobo (the app replaces Nickel while it runs):

- Launch from KFMon or NickelMenu into `/mnt/onboard/.adds/nieuwser/`. The script copies itself
  to `/tmp`, copies `WIFI_MODULE`, `INTERFACE`, `LANG`, and `NICKEL_HOME` from Nickel's
  `/proc/<pid>/environ`, runs `sync`, kills Nickel and its helpers (the list is in
  `platform/kobo/koreader.sh`), and removes `/tmp/nickel-hardware-status`.
- Wi-Fi: Nickel's connection survives the launch, because only its DHCP client is killed, so the
  first version can require Wi-Fi to be on before launch and sync on that lease. Bringing Wi-Fi
  up without Nickel means loading the right kernel module per chipset, `wpa_supplicant` with
  Nickel's config, and DHCP (`enable-wifi.sh`, `obtain-ip.sh`).
- Power: nothing handles the power button or sleep cover once Nickel is gone. Suspending is
  Wi-Fi off, `1 > /sys/power/state-extended`, wait 2 s, `sync`, `mem > /sys/power/state`; with
  Wi-Fi on it can deadlock, and MediaTek devices must not suspend while charging. The cheap first
  version treats the power button and cover as "quit to Nickel".
- Exit: restore depth and rotation, tear Wi-Fi down, unmount the SD card, and restart Nickel as
  `nickel.sh` does (firmware 5 uses its init scripts instead), or reboot.

Kindle (the app runs over the vendor framework):

- Launch from a KUAL extension into `/mnt/us/nieuwser/`. Stop `awesome` with `SIGSTOP` on
  firmware >= 5.7.2, disable pillow, pause `volumd` so USB storage cannot start, and undo all of
  it on exit.
- Wi-Fi stays with Amazon's daemons: `lipc-set-prop com.lab126.cmd wirelessEnable 1` and
  `com.lab126.wifid`. Sleep stays with `powerd`; draw nothing while the screensaver is up.

### UI profile

- Scale factor about 2 at 300 dpi; the compact layout then applies unchanged.
  `MinimalSoftwareWindow` ignores the window's minimum size.
- Still needed: no animations or live swipe previews, page-based reader movement instead of
  pixel scrolling, larger touch targets, and nothing that depends on hover or double-click.
- The on-screen keyboard has one Latin layout. Signing in from the reader has not been tried
  against a server.
- Cap memory: the image cache can reach ~190 MB worst case and the reader cache is
  desktop-sized. Skip Noto Emoji.
- Test SQLite WAL on the FAT32 user partition and keep the rollback-journal fallback.

### Cross-compiling

Prebuilt toolchains are attached to koxtoolchain's GitHub releases (`kobo.tar.zst`,
`kindlepw2.tar.zst`, …, about 100 MB each), so `gen-tc.sh` is not needed. `package.sh` downloads
the `kobo` one and does the following with it on `PATH`:

```sh
rustup target add armv7-unknown-linux-gnueabihf
TC=arm-kobo-linux-gnueabihf
export CC_armv7_unknown_linux_gnueabihf=$TC-gcc
export CXX_armv7_unknown_linux_gnueabihf=$TC-g++
export AR_armv7_unknown_linux_gnueabihf=$TC-ar
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=$TC-gcc
cargo build --release -p nieuwser --no-default-features --features eink \
  --target armv7-unknown-linux-gnueabihf
```

For `kindlepw2` use `arm-kindlepw2-linux-gnueabi` and `armv7-unknown-linux-gnueabi` (variable
names change to `…_gnueabi`). `nieuwser-cli` has no `getauxval` of its own, so with a glibc
older than 2.16 it still needs one linked in: a C or Rust function that looks the value up in
`/proc/self/auxv`, as the one at the end of `eink/mod.rs` does.

Check the result with `$TC-readelf -V` (highest `GLIBC_` version), `-d` (needed libraries), and
`-A` (`Tag_ABI_VFP_args` present only for hard-float). To run a binary on the build machine
without the emulator use `qemu-arm-static -L <root>` with a root made from Debian's `libc6` and
`libgcc-s1` packages for `armhf` or `armel`: the dynamic loaders inside the `kobo` and `kobov4`
toolchains abort under qemu even for a C hello-world, which says nothing about the device.

### Order of work

1. Done: e-ink platform, Kobo display paths for Mk.7+ and MediaTek, touch and buttons, launcher,
   emulator workflow, release archive, on-screen keyboard, black-on-white look, rotation.
2. On the Libra 2, with the `debug` file: confirm touch at both portrait rotations, the page
   buttons, the motion sensor's four positions, and a copied profile.
3. A restart that does not reboot the reader, then sign in and sync on a reader, with Wi-Fi
   surviving the launch.
4. The rest of "Known gaps" and the UI profile; memory caps.
5. Restart Nickel instead of rebooting; suspend handling; Wi-Fi bring-up; Kindle.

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
- E-ink support: assessed as feasible but deferred; the core and the UI rendering are verified
  to cross-compile and run under emulation, see the E-ink section. Decide which device to target
  first, and between a native Kobo build and Android e-readers
  after M5.
