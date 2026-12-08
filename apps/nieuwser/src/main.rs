slint::include_modules!();

mod accounts;
#[cfg(feature = "eink")]
mod eink;

#[cfg(not(any(feature = "desktop", feature = "eink")))]
compile_error!("enable the `desktop` or the `eink` feature");

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use nieuwser_core::media::fetch_image;
use nieuwser_core::models::Stream;
use nieuwser_core::reader::{Block, BlockKind, html_to_blocks, html_to_text, is_web_url};
use nieuwser_core::store::ItemSummary;
use nieuwser_core::{Client, Store, SyncEngine, SyncReport};
use slint::{ComponentHandle, Model, ModelRc, StyledText, VecModel};

#[derive(Clone, PartialEq, Eq)]
struct ViewKey {
    stream: Stream,
    read: Option<bool>,
    query: String,
}

struct UiState {
    streams: Vec<Stream>,
    expanded_folders: HashSet<String>,
    items: Vec<ItemSummary>,
    loaded: usize,
    selected: HashSet<String>,
    anchor: Option<String>,
    view: Option<ViewKey>,
    handle: tokio::runtime::Handle,
    push_generation: u64,
    pending_icons: HashSet<String>,
    pending_media: HashSet<String>,
    undo: VecDeque<UndoAction>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flag {
    Read,
    Starred,
}

impl Flag {
    fn get(self, item: &ItemSummary) -> bool {
        match self {
            Self::Read => item.read,
            Self::Starred => item.starred,
        }
    }

    fn set(self, item: &mut ItemSummary, value: bool) {
        match self {
            Self::Read => item.read = value,
            Self::Starred => item.starred = value,
        }
    }
}

#[derive(Debug)]
struct Change {
    id: String,
    was: bool,
}

#[derive(Debug)]
struct UndoAction {
    flag: Flag,
    changes: Vec<Change>,
}

static RESTART_REQUESTED: AtomicBool = AtomicBool::new(false);

const ARTICLE_PAGE: i64 = 300;
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);
const PUSH_DEBOUNCE: Duration = Duration::from_secs(2);
const ICON_IMAGE_SIZE: u32 = 64;
const READER_IMAGE_SIZE: u32 = 1024;
const IMAGE_CACHE_LIMIT: usize = 48;
const READER_CACHE_LIMIT: usize = 24;
const UNDO_LIMIT: usize = 20;
const PREVIEW_HTML_BYTES: usize = 16 * 1024;
const MIN_WINDOW_WIDTH: f32 = 560.0;
const MIN_WINDOW_HEIGHT: f32 = 480.0;
const SHORTCUTS: [(ShortcutAction, &str, &str); 5] = [
    (ShortcutAction::Next, "shortcut_next", "j"),
    (ShortcutAction::Prev, "shortcut_prev", "k"),
    (ShortcutAction::Read, "shortcut_read", "r"),
    (ShortcutAction::Star, "shortcut_star", "f"),
    (ShortcutAction::Open, "shortcut_open", "o"),
];

static IMAGE_FETCH_SLOTS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(4));

static REMOTE_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

thread_local! {
    // HashMap::new is not const on the supported Rust version.
    #[allow(clippy::missing_const_for_thread_local)]
    static IMAGE_CACHE: RefCell<HashMap<(String, u32), slint::Image>> = RefCell::new(HashMap::new());
    static READER_CACHE: RefCell<VecDeque<(String, ModelRc<ReaderBlock>)>> =
        const { RefCell::new(VecDeque::new()) };
}

fn main() -> Result<()> {
    #[cfg(feature = "eink")]
    eink::install()?;
    configure_fonts()?;
    let db_path = db_path()?;
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    accounts::make_private(&db_path);
    let store = Arc::new(Store::open(&db_path)?);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let ui = MainWindow::new()?;
    connect_on_screen_keyboard(&ui);
    ui.set_on_screen_keyboard(cfg!(feature = "eink"));
    ui.global::<Theme>().set_eink(cfg!(feature = "eink"));
    // An e-reader's window is its screen; a size saved by a desktop must not apply.
    if cfg!(feature = "desktop") {
        apply_window_geometry(&store, &ui);
    }
    apply_shortcuts(&ui, &store);
    ui.set_article_filter(saved_article_filter(&store));
    ui.set_feed_width(saved_length(&store, "feed_width", 260.0).max(160.0));
    ui.set_list_width(saved_length(&store, "list_width", 400.0).max(240.0));
    let state = Arc::new(Mutex::new(UiState {
        streams: Vec::new(),
        expanded_folders: HashSet::new(),
        items: Vec::new(),
        loaded: 0,
        selected: HashSet::new(),
        anchor: None,
        view: None,
        handle: runtime.handle().clone(),
        push_generation: 0,
        pending_icons: HashSet::new(),
        pending_media: HashSet::new(),
        undo: VecDeque::new(),
    }));

    refresh_feeds(&ui, &store, &state)?;
    load_stream(&ui, &store, &state, 0)?;
    bind_callbacks(&ui, &store, &state, &runtime);

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        ui.window().on_close_requested(move || {
            if let Some(ui) = ui_weak.upgrade() {
                save_window_geometry(&store, ui.window());
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    if let Some((base, email)) = store.account()? {
        ui.set_settings_url(base.into());
        ui.set_settings_email(email.into());
        ui.set_settings_has_account(true);
    }
    ui.set_last_synced(last_synced_text(&store).into());
    let open_with = saved_open_with_command(&store);
    ui.set_open_with_program(command_program(&open_with).unwrap_or_default().into());
    ui.set_open_with_command(open_with.into());
    ui.set_mark_read_on_open(store.state("mark_read_on_open")?.as_deref() != Some("0"));
    ui.set_mark_read_on_open_browser(
        store.state("mark_read_on_open_browser")?.as_deref() != Some("0"),
    );
    ui.set_color_mode(saved_color_mode(&store));
    ui.set_text_size(saved_text_size(&store));
    ui.set_reader_zoom(saved_length(&store, "reader_zoom", 1.0).clamp(0.5, 3.0));
    let has_token = store.auth_token()?.is_some();
    if !has_token {
        ui.set_settings_open(true);
        ui.set_status("Connect your FreshRSS account to sync.".into());
    } else {
        ui.set_status(format!("Ready. DB: {}", db_path.display()).into());
    }

    if has_token {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        let handle = runtime.handle().clone();
        slint::Timer::single_shot(Duration::from_secs(1), move || {
            if let Some(ui) = ui_weak.upgrade() {
                start_sync_if_configured(&ui, &store, &state, &handle);
            }
        });
    }

    let timer_ui = ui.as_weak();
    let timer_store = store.clone();
    let timer_state = state.clone();
    let timer_handle = runtime.handle().clone();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(15 * 60),
        move || {
            if let Some(ui) = timer_ui.upgrade()
                && !ui.get_settings_open()
            {
                start_sync_if_configured(&ui, &timer_store, &timer_state, &timer_handle);
            }
        },
    );

    let synced_ui = ui.as_weak();
    let synced_store = store.clone();
    let synced_timer = slint::Timer::default();
    synced_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(15),
        move || {
            if let Some(ui) = synced_ui.upgrade() {
                ui.set_last_synced(last_synced_text(&synced_store).into());
            }
        },
    );

    ui.run()?;
    save_pane_widths(&store, ui.get_feed_width(), ui.get_list_width());
    let restart = RESTART_REQUESTED.swap(false, Ordering::SeqCst);
    drop(synced_timer);
    drop(timer);
    drop(ui);
    drop(state);
    drop(store);
    runtime.shutdown_timeout(Duration::from_millis(100));
    if restart {
        relaunch()?;
    }
    Ok(())
}

enum SaveOutcome {
    Synced(SyncReport),
    Restart,
}

// Whether logging in to `url` would cross the network unencrypted.
fn is_cleartext_remote(url: &str) -> bool {
    let url = url.to_ascii_lowercase();
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    !["localhost", "127.0.0.1", "[::1]"].iter().any(|local| {
        rest.strip_prefix(local)
            .is_some_and(|after| after.is_empty() || after.starts_with(['/', ':']))
    })
}

async fn save_account(
    store: Arc<Store>,
    url: &str,
    email: &str,
    password: &str,
) -> Result<SaveOutcome> {
    let client = Client::login(url, email, password).await?;
    let base = client.base_url().to_string();
    let key = accounts::account_key(&base, email);
    let current = store.account()?;
    let current_key = current
        .as_ref()
        .map(|(base, email)| accounts::account_key(base, email));
    let override_db = std::env::var_os("NIEUWSER_DB").is_some();

    if current_key.as_deref() == Some(key.as_str()) || (override_db && current.is_none()) {
        store.set_account(&base, email)?;
        store.set_auth_token(Some(client.auth_token()))?;
        let mut engine = SyncEngine::with_auth(store, &base, client.auth_token())?;
        let report = engine.sync().await?;
        return Ok(SaveOutcome::Synced(report));
    }

    if override_db {
        anyhow::bail!("NIEUWSER_DB overrides account storage; unset it to switch accounts");
    }

    let root = accounts::data_root();
    let path = accounts::account_db_path(&root, &key);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    accounts::make_private(&path);
    let target = Store::open(&path)?;
    if let Some((existing_base, existing_email)) = target.account()?
        && (existing_base != base || existing_email != email)
    {
        anyhow::bail!(
            "account database {} belongs to another account",
            path.display()
        );
    }
    target.set_account(&base, email)?;
    target.set_auth_token(Some(client.auth_token()))?;
    drop(target);
    accounts::write_active_key(&root, &key)?;
    Ok(SaveOutcome::Restart)
}

fn bind_callbacks(
    ui: &MainWindow,
    store: &Arc<Store>,
    state: &Arc<Mutex<UiState>>,
    runtime: &tokio::runtime::Runtime,
) {
    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        ui.on_save_pane_widths(move |feed_width, list_width| {
            save_pane_widths(&store, feed_width, list_width);
            if let Some(ui) = ui_weak.upgrade() {
                resize_sidebar_titles(&ui);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        ui.on_open_settings(move || {
            if let Some(ui) = ui_weak.upgrade() {
                match store.account() {
                    Ok(Some((base, email))) => {
                        ui.set_settings_url(base.into());
                        ui.set_settings_email(email.into());
                        ui.set_settings_has_account(true);
                    }
                    _ => ui.set_settings_has_account(false),
                }
                ui.set_settings_status("".into());
                ui.set_settings_open(true);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        ui.on_close_settings(move || {
            if let Some(ui) = ui_weak.upgrade()
                && ui.get_settings_has_account()
            {
                ui.set_settings_open(false);
                ui.set_settings_password("".into());
                ui.set_settings_status("".into());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        let handle = runtime.handle().clone();
        let warned_url = RefCell::new(String::new());
        ui.on_save_settings(move |url, email, password| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let url = url.trim().to_string();
            let email = email.trim().to_string();
            let password = password.to_string();
            if url.is_empty() || email.is_empty() || password.is_empty() {
                ui.set_settings_status("Fill in the server URL, username, and password.".into());
                return;
            }
            if is_cleartext_remote(&url) && *warned_url.borrow() != url {
                *warned_url.borrow_mut() = url;
                ui.set_settings_status(
                    "http:// sends your password unencrypted. Connect again to continue anyway."
                        .into(),
                );
                return;
            }
            ui.set_settings_busy(true);
            ui.set_settings_status("Connecting…".into());

            let ui_weak = ui.as_weak();
            let store = store.clone();
            let state = state.clone();
            handle.spawn(async move {
                let result = save_account(store.clone(), &url, &email, &password).await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_settings_busy(false);
                        match result {
                            Ok(SaveOutcome::Synced(report)) => {
                                ui.set_settings_open(false);
                                ui.set_settings_password("".into());
                                ui.set_settings_status("".into());
                                ui.set_settings_has_account(true);
                                ui.set_status(format!("{report}").into());
                                ui.set_last_synced(last_synced_text(&store).into());
                                let _ = refresh_feeds(&ui, &store, &state);
                                let _ = refresh_list_preserving_view(
                                    &ui,
                                    &store,
                                    &state,
                                    ui.get_feed_index(),
                                );
                            }
                            Ok(SaveOutcome::Restart) => {
                                ui.set_settings_open(false);
                                ui.set_settings_password("".into());
                                ui.set_settings_status("".into());
                                ui.set_status("Account switched. Restarting…".into());
                                RESTART_REQUESTED.store(true, Ordering::SeqCst);
                                if let Err(error) = slint::quit_event_loop() {
                                    RESTART_REQUESTED.store(false, Ordering::SeqCst);
                                    ui.set_settings_status(
                                        format!(
                                            "Restart failed: {error}. Restart Nieuwser manually."
                                        )
                                        .into(),
                                    );
                                }
                            }
                            Err(error) => {
                                if store.account().ok().flatten().is_some() {
                                    ui.set_settings_has_account(true);
                                }
                                ui.set_settings_status(
                                    format!("Connection failed: {error}").into(),
                                );
                            }
                        }
                    }
                });
            });
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        ui.on_set_mark_read_on_open(move |value| {
            if let Some(ui) = ui_weak.upgrade() {
                save_flag(&ui, &store, "mark_read_on_open", value);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        ui.on_set_mark_read_on_open_browser(move |value| {
            if let Some(ui) = ui_weak.upgrade() {
                save_flag(&ui, &store, "mark_read_on_open_browser", value);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        ui.on_set_color_mode(move |mode| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_color_mode(mode);
                if let Err(error) = store.set_state("color_mode", color_mode_name(mode)) {
                    ui.set_status(format!("Settings failed: {error}").into());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        ui.on_set_reader_zoom(move |zoom| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_reader_zoom(zoom);
                let _ = store.set_state("reader_zoom", &format!("{zoom:.1}"));
                ui.set_status(format!("Article zoom {:.0}%", zoom * 100.0).into());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        ui.on_set_text_size(move |step| {
            if let Some(ui) = ui_weak.upgrade()
                && let Some(name) = TEXT_SIZES.get(step as usize)
            {
                ui.set_text_size(step);
                if let Err(error) = store.set_state("text_size", name) {
                    ui.set_status(format!("Settings failed: {error}").into());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        ui.on_set_shortcut(move |action, value| {
            if let Some(ui) = ui_weak.upgrade() {
                set_shortcut(&store, &ui, action, value.as_str());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        ui.on_reset_shortcuts(move || {
            if let Some(ui) = ui_weak.upgrade() {
                for (_, key, default) in SHORTCUTS {
                    let _ = store.set_state(key, default);
                }
                apply_shortcuts(&ui, &store);
                ui.set_shortcuts_status("".into());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_set_article_filter(move |filter| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_article_filter(filter);
                let _ = store.set_state("article_filter", article_filter_name(filter));
                if let Err(error) = refresh_feeds(&ui, &store, &state) {
                    ui.set_status(format!("Load failed: {error}").into());
                    return;
                }
                if let Err(error) = load_stream(&ui, &store, &state, ui.get_feed_index()) {
                    ui.set_status(format!("Load failed: {error}").into());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_return_to_list(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_article_filter() == ArticleFilter::All {
                    ui.set_compact_page(CompactPage::List);
                } else if let Err(error) = load_stream(&ui, &store, &state, ui.get_feed_index()) {
                    ui.set_status(format!("Load failed: {error}").into());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_next_article(move || {
            if let Some(ui) = ui_weak.upgrade() {
                move_article(&ui, &store, &state, 1);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_prev_article(move || {
            if let Some(ui) = ui_weak.upgrade() {
                move_article(&ui, &store, &state, -1);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        ui.on_open_link(move |link| {
            if let Err(error) = open_external(link.as_str())
                && let Some(ui) = ui_weak.upgrade()
            {
                ui.set_status(format!("Could not open link: {error}").into());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        let generation = Rc::new(Cell::new(0u64));
        ui.on_search(move |_query| {
            let current = generation.get() + 1;
            generation.set(current);
            let generation = generation.clone();
            let ui_weak = ui_weak.clone();
            let store = store.clone();
            let state = state.clone();
            slint::Timer::single_shot(SEARCH_DEBOUNCE, move || {
                if generation.get() != current {
                    return;
                }
                let Some(ui) = ui_weak.upgrade() else { return };
                ui.set_article_content_y(0.0);
                if let Err(error) = refresh_feeds(&ui, &store, &state) {
                    ui.set_status(format!("Search failed: {error}").into());
                    return;
                }
                if let Err(error) = load_stream(&ui, &store, &state, ui.get_feed_index()) {
                    ui.set_status(format!("Search failed: {error}").into());
                }
            });
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_select_feed(move |index| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_article_content_y(0.0);
                ui.set_compact_page(CompactPage::List);
                ui.set_feed_drawer_open(false);
                if let Some(folder_id) = folder_at(&state, index) {
                    set_folder_expanded(&ui, &state, &folder_id, true);
                }
                if let Err(error) = load_stream(&ui, &store, &state, index) {
                    ui.set_status(format!("Load failed: {error}").into());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_toggle_folder(move |index| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Some(folder_id) = folder_at(&state, index) else {
                return;
            };
            let expand = {
                let state = state.lock().unwrap();
                !state.expanded_folders.contains(&folder_id)
            };
            set_folder_expanded(&ui, &state, &folder_id, expand);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_select_article(move |index, ctrl, shift| {
            if let Some(ui) = ui_weak.upgrade() {
                if !apply_selection(&state, index, ctrl, shift) {
                    return;
                }
                ui.set_article_index(index);
                ui.set_compact_page(CompactPage::Reader);
                sync_article_rows(&ui, &state);
                let mark_read = !ctrl && !shift;
                let _ = select_article(&ui, &store, &state, index, mark_read, mark_read);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_context_article(move |index| {
            if let Some(ui) = ui_weak.upgrade() {
                if !context_selection(&state, index) {
                    return;
                }
                ui.set_article_index(index);
                sync_article_rows(&ui, &state);
                let _ = select_article(&ui, &store, &state, index, false, false);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_set_selection_read(move |read| {
            if let Some(ui) = ui_weak.upgrade() {
                mark_selected(&ui, &store, &state, Flag::Read, read);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_set_selection_starred(move |starred| {
            if let Some(ui) = ui_weak.upgrade() {
                mark_selected(&ui, &store, &state, Flag::Starred, starred);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_open_selection(move || {
            if let Some(ui) = ui_weak.upgrade() {
                open_selected(&ui, &store, &state, ui.get_mark_read_on_open_browser());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_open_selection_with(move || {
            if let Some(ui) = ui_weak.upgrade() {
                open_selected_with_command(&ui, &store, &state, ui.get_mark_read_on_open_browser());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        ui.on_set_open_with_command(move |command| {
            if let Some(ui) = ui_weak.upgrade() {
                let command = command.trim().to_string();
                match store.set_state("open_with_command", &command) {
                    Ok(()) => {
                        ui.set_open_with_program(
                            command_program(&command).unwrap_or_default().into(),
                        );
                        ui.set_open_with_command(command.into());
                    }
                    Err(error) => {
                        ui.set_status(format!("Settings failed: {error}").into());
                    }
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_copy_selection_links(move || {
            if let Some(ui) = ui_weak.upgrade() {
                copy_selected_links(&ui, &state);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_select_all(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let count = select_all_in_view(&state);
                sync_article_rows(&ui, &state);
                ui.set_status(
                    if count == 0 {
                        "No articles to select.".to_string()
                    } else {
                        format!("Selected {count} article(s)")
                    }
                    .into(),
                );
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_move_list_selection(move |delta| {
            if let Some(ui) = ui_weak.upgrade() {
                move_list_selection(&ui, &state, delta);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_load_more(move || {
            if let Some(ui) = ui_weak.upgrade()
                && let Err(error) = load_more(&ui, &store, &state)
            {
                ui.set_status(format!("Could not load more articles: {error}").into());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_toggle_read(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Some(item) = selected_item_or_first(&state, ui.get_article_index()) else {
                return;
            };
            mark_selected(&ui, &store, &state, Flag::Read, !item.read);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_toggle_star(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Some(item) = selected_item_or_first(&state, ui.get_article_index()) else {
                return;
            };
            mark_selected(&ui, &store, &state, Flag::Starred, !item.starred);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_undo(move || {
            if let Some(ui) = ui_weak.upgrade() {
                undo_last(&ui, &store, &state);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        ui.on_mark_all_read(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let feed_index = ui.get_feed_index();
            let stream = current_stream(&state, feed_index);
            // FreshRSS compares mark-all-read timestamps with microsecond entry IDs.
            let ts_us = since_epoch().as_micros() as i64;
            if let Err(error) = store.mark_all_read(&stream, ts_us) {
                ui.set_status(format!("Update failed: {error}").into());
                return;
            }
            state.lock().unwrap().undo.clear();
            ui.set_undo_toast("".into());
            let _ = refresh_feeds(&ui, &store, &state);
            let _ = load_stream(&ui, &store, &state, ui.get_feed_index());
            schedule_push(&ui, &store, &state);
            ui.set_status("Queued mark-all-read".into());
        });
    }

    {
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        let handle = runtime.handle().clone();
        ui.on_refresh(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Some((base, token)) = store.credentials().ok().flatten() else {
                ui.invoke_open_settings();
                ui.set_settings_status("Enter your FreshRSS details to sync.".into());
                return;
            };
            spawn_sync(&ui, &store, &state, &handle, base, token);
        });
    }
}

fn start_sync_if_configured(
    ui: &MainWindow,
    store: &Arc<Store>,
    state: &Arc<Mutex<UiState>>,
    handle: &tokio::runtime::Handle,
) {
    if let Some((base, token)) = store.credentials().ok().flatten() {
        spawn_sync(ui, store, state, handle, base, token);
    }
}

fn spawn_sync(
    ui: &MainWindow,
    store: &Arc<Store>,
    state: &Arc<Mutex<UiState>>,
    handle: &tokio::runtime::Handle,
    base: String,
    token: String,
) {
    if ui.get_syncing() {
        return;
    }
    ui.set_syncing(true);
    ui.set_status("Syncing…".into());

    let ui_weak = ui.as_weak();
    let store = store.clone();
    let state = state.clone();
    handle.spawn(async move {
        let result = {
            let _guard = REMOTE_LOCK.lock().await;
            match SyncEngine::with_auth(store.clone(), &base, &token) {
                Ok(mut engine) => engine.sync().await,
                Err(error) => Err(error),
            }
        };
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_syncing(false);
                match result {
                    Ok(report) => {
                        ui.set_status(format!("{report}").into());
                        ui.set_last_synced(last_synced_text(&store).into());
                        let _ = refresh_feeds(&ui, &store, &state);
                        let refresh_result =
                            refresh_list_preserving_view(&ui, &store, &state, ui.get_feed_index());
                        if let Err(error) = refresh_result {
                            ui.set_status(format!("Refresh failed: {error}").into());
                        }
                    }
                    Err(error) => {
                        if error.is_auth_error() {
                            let _ = store.set_auth_token(None);
                            ui.invoke_open_settings();
                            ui.set_settings_status(
                                "Session expired. Enter your password again.".into(),
                            );
                        }
                        ui.set_status(format!("Sync failed: {error}").into());
                    }
                }
            }
        });
    });
}

fn schedule_push(ui: &MainWindow, store: &Arc<Store>, state: &Arc<Mutex<UiState>>) {
    let (generation, handle) = {
        let mut state = state.lock().unwrap();
        state.push_generation = state.push_generation.wrapping_add(1);
        (state.push_generation, state.handle.clone())
    };

    let ui_weak = ui.as_weak();
    let store = store.clone();
    let state = state.clone();
    handle.spawn(async move {
        tokio::time::sleep(PUSH_DEBOUNCE).await;
        {
            let state = state.lock().unwrap();
            if state.push_generation != generation {
                return;
            }
        }
        if store.outbox(1).map(|ops| ops.is_empty()).unwrap_or(true) {
            return;
        }
        let Some((base, token)) = store.credentials().ok().flatten() else {
            return;
        };

        let pushed = {
            let _guard = REMOTE_LOCK.lock().await;
            let Ok(mut engine) = SyncEngine::with_auth(store.clone(), &base, &token) else {
                return;
            };
            match engine.push_pending().await {
                Ok(pushed) => pushed,
                Err(error) => {
                    if error.is_auth_error() {
                        let _ = store.set_auth_token(None);
                        let ui_weak = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_status("Session expired while syncing read state.".into());
                            }
                        });
                    }
                    return;
                }
            }
        };
        if pushed == 0 {
            return;
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_last_synced(last_synced_text(&store).into());
            }
        });
    });
}

fn saved_length(store: &Store, key: &str, default: f32) -> f32 {
    store
        .state(key)
        .ok()
        .flatten()
        .and_then(|value| value.parse().ok())
        .filter(|value: &f32| value.is_finite())
        .unwrap_or(default)
}

fn saved_i32(store: &Store, key: &str) -> Option<i32> {
    store.state(key).ok().flatten()?.parse().ok()
}

// Wayland does not expose window positions; saving the fallback (0, 0) would move the next
// X11 launch to the top-left corner.
fn wayland_position_unavailable() -> bool {
    cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some()
}

fn apply_window_geometry(store: &Store, ui: &MainWindow) {
    let width = saved_length(store, "window_width", 0.0);
    let height = saved_length(store, "window_height", 0.0);
    if width >= MIN_WINDOW_WIDTH && height >= MIN_WINDOW_HEIGHT {
        ui.window().set_size(slint::PhysicalSize::new(
            width.round() as u32,
            height.round() as u32,
        ));
    }

    if !wayland_position_unavailable()
        && let (Some(x), Some(y)) = (saved_i32(store, "window_x"), saved_i32(store, "window_y"))
    {
        ui.window().set_position(slint::PhysicalPosition::new(x, y));
    }
}

fn save_window_geometry(store: &Store, window: &slint::Window) {
    let size = window.size();
    let _ = store.set_state("window_width", &size.width.to_string());
    let _ = store.set_state("window_height", &size.height.to_string());
    if !wayland_position_unavailable() {
        let position = window.position();
        let _ = store.set_state("window_x", &position.x.to_string());
        let _ = store.set_state("window_y", &position.y.to_string());
    }
}

fn normalize_shortcut(value: &str) -> Option<String> {
    let mut chars = value.chars();
    let key = chars.next()?;
    if chars.next().is_some() || !key.is_ascii() || key.is_whitespace() || key == '?' {
        return None;
    }
    Some(key.to_ascii_lowercase().to_string())
}

// The name the filter is stored under in `sync_state`.
fn article_filter_name(filter: ArticleFilter) -> &'static str {
    match filter {
        ArticleFilter::All => "all",
        ArticleFilter::Unread => "unread",
        ArticleFilter::Read => "read",
    }
}

fn saved_article_filter(store: &Store) -> ArticleFilter {
    match store.state("article_filter").ok().flatten().as_deref() {
        Some("unread") => ArticleFilter::Unread,
        Some("read") => ArticleFilter::Read,
        _ => ArticleFilter::All,
    }
}

// Interface text size steps, in the order of the settings list; each is 10% apart.
const TEXT_SIZES: [&str; 5] = ["smaller", "default", "large", "larger", "largest"];

fn saved_text_size(store: &Store) -> i32 {
    let saved = store.state("text_size").ok().flatten();
    TEXT_SIZES
        .iter()
        .position(|name| Some(*name) == saved.as_deref())
        .unwrap_or(1) as i32
}

fn color_mode_name(mode: ColorMode) -> &'static str {
    match mode {
        ColorMode::System => "system",
        ColorMode::Light => "light",
        ColorMode::Dark => "dark",
    }
}

// Before the theme could follow the system, `dark_mode` held a plain flag. Only an explicit
// dark choice is carried over; everyone else starts out following the system.
fn saved_color_mode(store: &Store) -> ColorMode {
    match store.state("color_mode").ok().flatten().as_deref() {
        Some("light") => ColorMode::Light,
        Some("dark") => ColorMode::Dark,
        Some(_) => ColorMode::System,
        None if store.state("dark_mode").ok().flatten().as_deref() == Some("1") => ColorMode::Dark,
        None => ColorMode::System,
    }
}

fn article_read_filter(filter: ArticleFilter) -> Option<bool> {
    match filter {
        ArticleFilter::All => None,
        ArticleFilter::Unread => Some(false),
        ArticleFilter::Read => Some(true),
    }
}

fn shortcut_value(store: &Store, key: &str, default: &str) -> String {
    store
        .state(key)
        .ok()
        .flatten()
        .and_then(|value| normalize_shortcut(&value))
        .unwrap_or_else(|| default.into())
}

fn apply_shortcuts(ui: &MainWindow, store: &Store) {
    for (action, key, default) in SHORTCUTS {
        let value = shortcut_value(store, key, default);
        match action {
            ShortcutAction::Next => ui.set_shortcut_next(value.into()),
            ShortcutAction::Prev => ui.set_shortcut_prev(value.into()),
            ShortcutAction::Read => ui.set_shortcut_read(value.into()),
            ShortcutAction::Star => ui.set_shortcut_star(value.into()),
            ShortcutAction::Open => ui.set_shortcut_open(value.into()),
            ShortcutAction::None => {}
        }
    }
}

fn set_shortcut(store: &Store, ui: &MainWindow, action: ShortcutAction, raw_value: &str) {
    let Some(index) = SHORTCUTS.iter().position(|(name, _, _)| *name == action) else {
        return;
    };
    let Some(value) = normalize_shortcut(raw_value) else {
        ui.set_shortcuts_status("Use a single printable key (not ?).".into());
        apply_shortcuts(ui, store);
        return;
    };

    let values: Vec<String> = SHORTCUTS
        .iter()
        .map(|(_, key, default)| shortcut_value(store, key, default))
        .collect();
    if values
        .iter()
        .enumerate()
        .any(|(other, existing)| other != index && existing == &value)
    {
        ui.set_shortcuts_status("That key is already in use.".into());
        apply_shortcuts(ui, store);
        return;
    }

    match store.set_state(SHORTCUTS[index].1, &value) {
        Ok(()) => {
            apply_shortcuts(ui, store);
            ui.set_shortcuts_status("".into());
        }
        Err(error) => {
            ui.set_shortcuts_status(format!("Could not save shortcut: {error}").into());
            apply_shortcuts(ui, store);
        }
    }
}

fn save_pane_widths(store: &Store, feed_width: f32, list_width: f32) {
    let _ = store.set_state("feed_width", &format!("{feed_width:.0}"));
    let _ = store.set_state("list_width", &format!("{list_width:.0}"));
}

fn last_synced_text(store: &Store) -> String {
    let timestamp = store
        .state("last_contact_at")
        .ok()
        .flatten()
        .or_else(|| store.state("last_sync_at").ok().flatten())
        .and_then(|value| value.parse::<i64>().ok());
    match timestamp {
        Some(ts) => format!("Synced {}", sync_age(ts)),
        None => "Never synced".into(),
    }
}

fn sync_age(secs: i64) -> String {
    sync_age_at(secs, since_epoch().as_secs() as i64)
}

fn sync_age_at(secs: i64, now: i64) -> String {
    if secs <= 0 {
        return "just now".into();
    }
    match short_age(secs, now).as_str() {
        "now" => "just now".into(),
        age => format!("{age} ago"),
    }
}

fn since_epoch() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

// "now", "5m", "3h", "2d".
fn short_age(secs: i64, now: i64) -> String {
    let delta = (now - secs).max(0);
    if delta < 60 {
        "now".into()
    } else if delta < 3_600 {
        format!("{}m", delta / 60)
    } else if delta < 86_400 {
        format!("{}h", delta / 3_600)
    } else {
        format!("{}d", delta / 86_400)
    }
}

fn save_flag(ui: &MainWindow, store: &Store, key: &str, value: bool) {
    if let Err(error) = store.set_state(key, if value { "1" } else { "0" }) {
        ui.set_status(format!("Settings failed: {error}").into());
    }
}

struct SidebarRow {
    id: String,
    title: String,
    folder: String,
    folder_id: String,
    count: i64,
    icon_url: Option<String>,
    kind: FeedKind,
    indent: i32,
    collapsed: bool,
    shown: bool,
}

fn build_sidebar(
    feeds: Vec<nieuwser_core::store::FeedRow>,
    counts: &HashMap<String, i64>,
    selected: &Stream,
    expanded: &HashSet<String>,
    total: i64,
    starred: i64,
) -> (Vec<SidebarRow>, Vec<Stream>) {
    let selected_folder = match selected {
        Stream::Folder(id) => Some(id.as_str()),
        _ => None,
    };
    let selected_folder_name = selected_folder.and_then(|folder_id| {
        feeds
            .iter()
            .find(|feed| feed.folder_id.as_deref() == Some(folder_id))
            .and_then(|feed| feed.folder_name.clone())
            .or_else(|| {
                Some(
                    folder_id
                        .rsplit('/')
                        .next()
                        .unwrap_or(folder_id)
                        .to_string(),
                )
            })
    });

    let mut rows = vec![
        SidebarRow {
            id: "all".into(),
            title: "All items".into(),
            folder: String::new(),
            folder_id: String::new(),
            count: total,
            icon_url: None,
            kind: FeedKind::All,
            indent: 0,
            collapsed: false,
            shown: true,
        },
        SidebarRow {
            id: "starred".into(),
            title: "Starred".into(),
            folder: String::new(),
            folder_id: String::new(),
            count: starred,
            icon_url: None,
            kind: FeedKind::Starred,
            indent: 0,
            collapsed: false,
            shown: true,
        },
    ];
    let mut streams = vec![Stream::All, Stream::Starred];

    let mut groups: Vec<(String, String, Vec<SidebarRow>)> = Vec::new();
    let mut ungrouped = Vec::new();
    for feed in feeds {
        if feed.id == "feed/unknown" {
            continue;
        }
        let count = counts.get(&feed.id).copied().unwrap_or(0);
        let selected_feed = matches!(selected, Stream::Feed(id) if id == &feed.id);
        if count == 0 && !selected_feed {
            continue;
        }
        let shown = feed
            .folder_id
            .as_deref()
            .is_none_or(|folder_id| expanded.contains(folder_id));
        let row = SidebarRow {
            id: feed.id.clone(),
            title: feed.title,
            folder: feed.folder_name.clone().unwrap_or_default(),
            folder_id: feed.folder_id.clone().unwrap_or_default(),
            count,
            icon_url: feed.icon_url,
            kind: FeedKind::Feed,
            indent: 1,
            collapsed: false,
            shown,
        };
        match feed.folder_id {
            Some(folder_id) => {
                let name = feed
                    .folder_name
                    .unwrap_or_else(|| folder_id.rsplit('/').next().unwrap_or(&folder_id).into());
                match groups.iter_mut().find(|group| group.0 == folder_id) {
                    Some(group) => group.2.push(row),
                    None => groups.push((folder_id, name, vec![row])),
                }
            }
            None => {
                let mut row = row;
                row.indent = 0;
                ungrouped.push(row);
            }
        }
    }

    if let Some(folder_id) = selected_folder
        && !groups.iter().any(|group| group.0 == folder_id)
    {
        let name = selected_folder_name.unwrap_or_else(|| {
            folder_id
                .rsplit('/')
                .next()
                .unwrap_or(folder_id)
                .to_string()
        });
        groups.push((folder_id.to_string(), name, Vec::new()));
    }

    for (folder_id, name, feeds) in groups {
        let count = feeds.iter().map(|feed| feed.count).sum();
        let is_collapsed = !expanded.contains(&folder_id);
        rows.push(SidebarRow {
            id: folder_id.clone(),
            title: name,
            folder: String::new(),
            folder_id: folder_id.clone(),
            count,
            icon_url: None,
            kind: FeedKind::Folder,
            indent: 0,
            collapsed: is_collapsed,
            shown: true,
        });
        streams.push(Stream::Folder(folder_id));
        for feed in feeds {
            streams.push(Stream::Feed(feed.id.clone()));
            rows.push(feed);
        }
    }
    for feed in ungrouped {
        streams.push(Stream::Feed(feed.id.clone()));
        rows.push(feed);
    }

    (rows, streams)
}

fn folder_at(state: &Arc<Mutex<UiState>>, index: i32) -> Option<String> {
    let state = state.lock().unwrap();
    match state.streams.get(index.max(0) as usize) {
        Some(Stream::Folder(id)) => Some(id.clone()),
        _ => None,
    }
}

fn set_folder_expanded(
    ui: &MainWindow,
    state: &Arc<Mutex<UiState>>,
    folder_id: &str,
    expanded: bool,
) {
    {
        let mut state = state.lock().unwrap();
        if expanded {
            state.expanded_folders.insert(folder_id.to_string());
        } else {
            state.expanded_folders.remove(folder_id);
        }
    }

    let model = ui.get_feeds();
    for row_index in 0..model.row_count() {
        let Some(mut row) = model.row_data(row_index) else {
            continue;
        };
        if row.folder_id.as_str() != folder_id {
            continue;
        }
        match row.kind {
            FeedKind::Folder => row.collapsed = !expanded,
            FeedKind::Feed => row.shown = expanded,
            FeedKind::All | FeedKind::Starred => continue,
        }
        model.set_row_data(row_index, row);
    }
}

fn sidebar_title_budget(feed_width: f32) -> usize {
    (((feed_width.max(160.0) - 118.0) / 7.0).floor() as usize).clamp(8, 64)
}

fn shorten_title(title: &str, max_chars: usize) -> String {
    let chars: Vec<char> = title.chars().collect();
    if chars.len() <= max_chars {
        return title.into();
    }
    let keep = max_chars.saturating_sub(1);
    let left = (keep * 3 / 5).max(1);
    let right = keep - left;
    let mut shortened = String::with_capacity(max_chars * 4);
    shortened.extend(&chars[..left]);
    shortened.push('…');
    shortened.extend(&chars[chars.len() - right..]);
    shortened
}

fn resize_sidebar_titles(ui: &MainWindow) {
    let budget = sidebar_title_budget(ui.get_feed_width());
    let model = ui.get_feeds();
    for index in 0..model.row_count() {
        let Some(mut row) = model.row_data(index) else {
            continue;
        };
        if !matches!(row.kind, FeedKind::Feed | FeedKind::Folder) {
            continue;
        }
        let title = shorten_title(row.full_title.as_str(), budget);
        if row.title.as_str() != title {
            row.title = title.into();
            model.set_row_data(index, row);
        }
    }
}

fn refresh_feeds(ui: &MainWindow, store: &Arc<Store>, state: &Arc<Mutex<UiState>>) -> Result<()> {
    let selected = current_stream(state, ui.get_feed_index());
    let read = article_read_filter(ui.get_article_filter());
    let query = ui.get_search_query();
    let search = Some(query.as_str());

    let feeds = store.feeds()?;
    let counts = store.feed_counts(read, search)?;
    let total = store.count_items(&Stream::All, read, search)?;
    let starred = store.count_items(&Stream::Starred, read, search)?;
    let expanded = state.lock().unwrap().expanded_folders.clone();
    let (sidebar, streams) = build_sidebar(feeds, &counts, &selected, &expanded, total, starred);
    let title_budget = sidebar_title_budget(ui.get_feed_width());

    let mut rows = Vec::with_capacity(sidebar.len());
    for row in sidebar {
        let icon = match row.icon_url.as_deref() {
            Some(url) => {
                let icon = cached_image(url, ICON_IMAGE_SIZE);
                if icon.is_none() {
                    spawn_icon_fetch(ui, store, state, &row.id, url);
                }
                icon.unwrap_or_default()
            }
            None => slint::Image::default(),
        };
        let full_title = row.title;
        let title = if matches!(row.kind, FeedKind::Feed | FeedKind::Folder) {
            shorten_title(&full_title, title_budget)
        } else {
            full_title.clone()
        };
        rows.push(FeedRow {
            id: row.id.into(),
            title: title.into(),
            full_title: full_title.into(),
            folder: row.folder.into(),
            folder_id: row.folder_id.into(),
            unread: row.count.clamp(0, i32::MAX as i64) as i32,
            icon,
            kind: row.kind,
            indent: row.indent,
            collapsed: row.collapsed,
            shown: row.shown,
        });
    }

    let index = streams
        .iter()
        .position(|stream| *stream == selected)
        .unwrap_or(0);
    state.lock().unwrap().streams = streams;
    if let Some(model) = ui.get_feeds().as_any().downcast_ref::<VecModel<FeedRow>>() {
        model.set_vec(rows);
    } else {
        ui.set_feeds(ModelRc::new(VecModel::from(rows)));
    }
    ui.set_feed_index(index as i32);
    Ok(())
}

fn cached_image(url: &str, max_size: u32) -> Option<slint::Image> {
    IMAGE_CACHE.with(|cache| cache.borrow().get(&(url.to_string(), max_size)).cloned())
}

fn remember_image(url: &str, max_size: u32, image: slint::Image) -> slint::Image {
    IMAGE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= IMAGE_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert((url.to_string(), max_size), image.clone());
        image
    })
}

type PixelBuffer = slint::SharedPixelBuffer<slint::Rgba8Pixel>;

// Runs off the UI thread, so the pixel buffer is built here rather than copied there.
fn decode_image(data: &[u8], max_size: u32) -> Option<PixelBuffer> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(nieuwser_core::media::MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(nieuwser_core::media::MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(nieuwser_core::media::MAX_IMAGE_PIXELS * 4);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let image = if image.width() > max_size || image.height() > max_size {
        image.resize(max_size, max_size, image::imageops::FilterType::Triangle)
    } else {
        image
    };
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(PixelBuffer::clone_from_slice(&rgba, width, height))
}

async fn decoded_image(store: Arc<Store>, url: String, max_size: u32) -> Option<PixelBuffer> {
    let data = fetch_image(&store, &url).await.ok()?;
    tokio::task::spawn_blocking(move || decode_image(&data, max_size))
        .await
        .ok()
        .flatten()
}

fn spawn_icon_fetch(
    ui: &MainWindow,
    store: &Arc<Store>,
    state: &Arc<Mutex<UiState>>,
    feed_id: &str,
    url: &str,
) {
    let url = url.to_string();
    if !state.lock().unwrap().pending_icons.insert(url.clone()) {
        return;
    }
    let ui_weak = ui.as_weak();
    let store = store.clone();
    let state = state.clone();
    let feed_id = feed_id.to_string();
    let handle = state.lock().unwrap().handle.clone();
    handle.spawn(async move {
        let decoded = decoded_image(store, url.clone(), ICON_IMAGE_SIZE).await;
        let _ = slint::invoke_from_event_loop(move || {
            state.lock().unwrap().pending_icons.remove(&url);
            let Some(ui) = ui_weak.upgrade() else { return };
            let Some(buffer) = decoded else {
                return;
            };
            let image = remember_image(&url, ICON_IMAGE_SIZE, slint::Image::from_rgba8(buffer));
            let model = ui.get_feeds();
            for index in 0..model.row_count() {
                let Some(mut row) = model.row_data(index) else {
                    continue;
                };
                if row.id.as_str() == feed_id {
                    row.icon = image;
                    model.set_row_data(index, row);
                    break;
                }
            }
        });
    });
}

// The stream at `index` with the current read filter and search query.
fn view_key(ui: &MainWindow, state: &Arc<Mutex<UiState>>, index: i32) -> Option<ViewKey> {
    let stream = state
        .lock()
        .unwrap()
        .streams
        .get(index.max(0) as usize)
        .cloned()?;
    Some(ViewKey {
        stream,
        read: article_read_filter(ui.get_article_filter()),
        query: ui.get_search_query().to_string(),
    })
}

fn load_stream(
    ui: &MainWindow,
    store: &Store,
    state: &Arc<Mutex<UiState>>,
    index: i32,
) -> Result<()> {
    let Some(view) = view_key(ui, state, index) else {
        return Ok(());
    };
    let items =
        store.items_filtered(&view.stream, ARTICLE_PAGE, 0, view.read, Some(&view.query))?;
    let has_more = items.len() as i64 == ARTICLE_PAGE;

    {
        let mut state = state.lock().unwrap();
        state.items = items;
        state.loaded = state.items.len();
        state.selected.clear();
        state.anchor = None;
        state.view = Some(view);
    }
    sync_article_rows(ui, state);
    ui.set_has_more_articles(has_more);
    ui.set_article_index(-1);
    update_adjacent_previews(ui, store, state, -1);
    ui.set_compact_page(CompactPage::List);
    ui.set_reader_title("".into());
    ui.set_reader_meta("".into());
    let rows = make_reader_rows("", "", Vec::new());
    ui.set_reader_blocks(ModelRc::new(VecModel::from(rows)));
    ui.set_reader_loading(false);
    Ok(())
}

fn article_row(item: &ItemSummary, selected: bool) -> ArticleRow {
    ArticleRow {
        id: item.id.clone().into(),
        title: display_title(&item.title).into(),
        feed: item.feed_title.clone().into(),
        time: relative_time(item.published).into(),
        read: item.read,
        starred: item.starred,
        selected,
    }
}

fn article_rows(items: &[ItemSummary], selected: &HashSet<String>) -> Vec<ArticleRow> {
    items
        .iter()
        .map(|item| article_row(item, selected.contains(&item.id)))
        .collect()
}

fn sync_article_rows(ui: &MainWindow, state: &Arc<Mutex<UiState>>) {
    let rows = {
        let state = state.lock().unwrap();
        article_rows(&state.items, &state.selected)
    };
    reconcile_articles(ui, rows);
}

fn reconcile_articles(ui: &MainWindow, rows: Vec<ArticleRow>) {
    let model = ui.get_articles();
    if let Some(model) = model.as_any().downcast_ref::<VecModel<ArticleRow>>() {
        reconcile_article_model(model, rows);
    } else {
        ui.set_articles(ModelRc::new(VecModel::from(rows)));
    }
}

fn reconcile_article_model(model: &VecModel<ArticleRow>, rows: Vec<ArticleRow>) {
    let old_len = model.row_count();
    let overlap = old_len.min(rows.len());
    let prefix = (0..overlap)
        .take_while(|&index| {
            model
                .row_data(index)
                .is_some_and(|old| old.id == rows[index].id)
        })
        .count();
    let suffix = (0..overlap - prefix)
        .take_while(|&offset| {
            let old_index = old_len - 1 - offset;
            let new_index = rows.len() - 1 - offset;
            model
                .row_data(old_index)
                .is_some_and(|old| old.id == rows[new_index].id)
        })
        .count();

    for index in (prefix..old_len - suffix).rev() {
        model.remove(index);
    }
    for (offset, row) in rows[prefix..rows.len() - suffix]
        .iter()
        .cloned()
        .enumerate()
    {
        model.insert(prefix + offset, row);
    }
    for (index, row) in rows.iter().enumerate() {
        if index >= prefix && index < rows.len() - suffix {
            continue;
        }
        if model
            .row_data(index)
            .is_none_or(|old| !same_article_row(&old, row))
        {
            model.set_row_data(index, row.clone());
        }
    }
}

fn same_article_row(a: &ArticleRow, b: &ArticleRow) -> bool {
    a.id == b.id
        && a.title == b.title
        && a.feed == b.feed
        && a.time == b.time
        && a.read == b.read
        && a.starred == b.starred
        && a.selected == b.selected
}

// Keep feed, folder, and "All items" badges in sync without re-reading feeds.
fn filtered_read_delta(ui: &MainWindow, unread_delta: i32) -> i32 {
    match ui.get_article_filter() {
        ArticleFilter::Unread => unread_delta,
        ArticleFilter::Read => -unread_delta,
        ArticleFilter::All => 0,
    }
}

fn adjust_unread(ui: &MainWindow, feed_id: &str, unread_delta: i32) {
    let delta = filtered_read_delta(ui, unread_delta);
    if delta == 0 {
        return;
    }
    let model = ui.get_feeds();
    let folder_id = (0..model.row_count()).find_map(|index| {
        let row = model.row_data(index)?;
        (row.id.as_str() == feed_id && row.kind == FeedKind::Feed)
            .then(|| row.folder_id.to_string())
    });
    for index in 0..model.row_count() {
        let Some(mut row) = model.row_data(index) else {
            continue;
        };
        let in_folder = !row.folder_id.is_empty()
            && folder_id.as_deref() == Some(row.folder_id.as_str())
            && row.kind == FeedKind::Folder;
        if row.kind == FeedKind::All || row.id.as_str() == feed_id || in_folder {
            row.unread = (row.unread + delta).max(0);
            model.set_row_data(index, row);
        }
    }
}

fn adjust_starred(ui: &MainWindow, delta: i32) {
    if delta == 0 {
        return;
    }
    let model = ui.get_feeds();
    for index in 0..model.row_count() {
        let Some(mut row) = model.row_data(index) else {
            continue;
        };
        if row.kind == FeedKind::Starred {
            row.unread = (row.unread + delta).max(0);
            model.set_row_data(index, row);
        }
    }
}

fn adjust_starred_read(ui: &MainWindow, unread_delta: i32) {
    adjust_starred(ui, filtered_read_delta(ui, unread_delta));
}

fn load_more(ui: &MainWindow, store: &Store, state: &Arc<Mutex<UiState>>) -> Result<()> {
    let Some(view) = view_key(ui, state, ui.get_feed_index()) else {
        return Ok(());
    };
    let offset = state.lock().unwrap().loaded;
    let items = store.items_filtered(
        &view.stream,
        ARTICLE_PAGE,
        offset as i64,
        view.read,
        Some(&view.query),
    )?;
    if items.is_empty() {
        ui.set_has_more_articles(false);
        return Ok(());
    }
    // A refresh retains rows that no longer match the filter, so the next page can overlap.
    let page_full = items.len() as i64 == ARTICLE_PAGE;
    let (mut state, mut seen) = {
        let state = state.lock().unwrap();
        let seen: HashSet<String> = state.items.iter().map(|item| item.id.clone()).collect();
        (state, seen)
    };
    let added: Vec<ItemSummary> = items
        .into_iter()
        .filter(|item| seen.insert(item.id.clone()))
        .collect();
    if added.is_empty() {
        ui.set_has_more_articles(false);
        return Ok(());
    }
    ui.set_has_more_articles(page_full);
    state.loaded += added.len();
    let model = ui.get_articles();
    for item in added {
        let row = article_row(&item, state.selected.contains(&item.id));
        state.items.push(item);
        let _ = model.push_row(row);
    }
    Ok(())
}

fn merge_refreshed_items(
    fetched: Vec<ItemSummary>,
    previous: Vec<ItemSummary>,
) -> Vec<ItemSummary> {
    let mut items = fetched;
    let mut seen: HashSet<String> = items.iter().map(|item| item.id.clone()).collect();
    for item in previous {
        if seen.insert(item.id.clone()) {
            items.push(item);
        }
    }
    items.sort_by(|a, b| {
        b.timestamp_usec
            .cmp(&a.timestamp_usec)
            .then_with(|| b.id.cmp(&a.id))
    });
    items
}

fn refresh_list_preserving_view(
    ui: &MainWindow,
    store: &Arc<Store>,
    state: &Arc<Mutex<UiState>>,
    stream_index: i32,
) -> Result<()> {
    let Some(view) = view_key(ui, state, stream_index) else {
        return Ok(());
    };
    if state.lock().unwrap().view.as_ref() != Some(&view) {
        return load_stream(ui, store, state, stream_index);
    }

    let (lead_id, selected, anchor, previous, loaded) = {
        let state = state.lock().unwrap();
        let index = ui.get_article_index();
        let lead_id = if index >= 0 {
            state.items.get(index as usize).map(|item| item.id.clone())
        } else {
            None
        };
        (
            lead_id,
            state.selected.clone(),
            state.anchor.clone(),
            state.items.clone(),
            state.loaded,
        )
    };

    let limit = loaded.max(ARTICLE_PAGE as usize).min(1000) as i64;
    let fetched = store.items_filtered(&view.stream, limit, 0, view.read, Some(&view.query))?;
    let fetched_count = fetched.len();
    let has_more = fetched_count as i64 == limit;
    let items = merge_refreshed_items(fetched, previous);
    {
        let mut state = state.lock().unwrap();
        state.items = items;
        state.loaded = fetched_count;
        let items = &state.items;
        state.selected = selected
            .into_iter()
            .filter(|id| items.iter().any(|item| &item.id == id))
            .collect();
        state.anchor = anchor.filter(|id| state.selected.contains(id));
    }
    sync_article_rows(ui, state);
    ui.set_has_more_articles(has_more);
    if let Some(lead_id) = lead_id {
        let found = state
            .lock()
            .unwrap()
            .items
            .iter()
            .position(|item| item.id == lead_id);
        if let Some(found) = found {
            let found = found as i32;
            ui.set_article_index(found);
            ui.invoke_reveal_article(found);
            update_adjacent_previews(ui, store, state, found);
        }
    }
    Ok(())
}

fn update_adjacent_previews(
    ui: &MainWindow,
    store: &Store,
    state: &Arc<Mutex<UiState>>,
    index: i32,
) {
    if index < 0 {
        set_adjacent_preview(ui, store, true, None);
        set_adjacent_preview(ui, store, false, None);
        return;
    }
    let (previous, next) = {
        let state = state.lock().unwrap();
        let index = index as usize;
        (
            index
                .checked_sub(1)
                .and_then(|i| state.items.get(i))
                .cloned(),
            state.items.get(index + 1).cloned(),
        )
    };
    set_adjacent_preview(ui, store, true, previous.as_ref());
    set_adjacent_preview(ui, store, false, next.as_ref());
}

fn set_adjacent_preview(
    ui: &MainWindow,
    store: &Store,
    previous: bool,
    item: Option<&ItemSummary>,
) {
    let (title, meta, excerpt) = match item {
        Some(item) => (
            display_title(&item.title),
            summary_meta(item),
            preview_excerpt(store, &item.id),
        ),
        None => (String::new(), String::new(), String::new()),
    };
    if previous {
        ui.set_reader_prev_title(title.into());
        ui.set_reader_prev_meta(meta.into());
        ui.set_reader_prev_excerpt(excerpt.into());
    } else {
        ui.set_reader_next_title(title.into());
        ui.set_reader_next_meta(meta.into());
        ui.set_reader_next_excerpt(excerpt.into());
    }
}

fn item_meta(feed_title: &str, author: Option<&str>, published: i64) -> String {
    let mut meta = feed_title.to_string();
    if let Some(author) = author.filter(|author| !author.trim().is_empty()) {
        meta.push_str(" · ");
        meta.push_str(author);
    }
    if let Some(date) = absolute_date(published) {
        meta.push_str(" · ");
        meta.push_str(&date);
    }
    meta
}

fn summary_meta(item: &ItemSummary) -> String {
    item_meta(&item.feed_title, item.author.as_deref(), item.published)
}

fn preview_excerpt(store: &Store, id: &str) -> String {
    match store.item(id) {
        Ok(Some(item)) => preview_text(item.body_html()),
        _ => String::new(),
    }
}

// A preview shows at most 80 words, so parsing a whole long article wastes
// milliseconds on every adjacent-article update; 16 KB is far more than 80 words.
fn preview_text(html: &str) -> String {
    let mut end = html.len().min(PREVIEW_HTML_BYTES);
    while !html.is_char_boundary(end) {
        end -= 1;
    }
    html_to_text(&html[..end])
        .split_whitespace()
        .take(80)
        .collect::<Vec<_>>()
        .join(" ")
}

fn select_article(
    ui: &MainWindow,
    store: &Arc<Store>,
    state: &Arc<Mutex<UiState>>,
    index: i32,
    mark_read: bool,
    allow_fetch: bool,
) -> Result<()> {
    let Some(summary) = selected_item(state, index) else {
        update_adjacent_previews(ui, store, state, -1);
        return Ok(());
    };
    update_adjacent_previews(ui, store, state, index);
    let id = summary.id.clone();
    ui.invoke_scroll_reader_to_top();
    ui.set_reader_loading(false);

    let title = display_title(&summary.title);
    let meta = summary_meta(&summary);
    ui.set_reader_title(title.as_str().into());
    ui.set_reader_meta(meta.as_str().into());
    let mark_read = mark_read && ui.get_mark_read_on_open() && !summary.read;

    if let Some(blocks) = cached_reader(&id) {
        hydrate_reader_images(ui, store, state, &blocks);
        ui.set_reader_blocks(blocks);
        if mark_read {
            set_items_flag(
                ui,
                store,
                state,
                Flag::Read,
                std::slice::from_ref(&id),
                true,
            )?;
        }
        return Ok(());
    }

    let Some(item) = store.item(&id)? else {
        return Ok(());
    };
    let html = item.body_html();
    let needs_fetch = html.trim().is_empty();

    if needs_fetch {
        if allow_fetch {
            ui.set_reader_loading(true);
            let rows = make_reader_rows(&title, &meta, Vec::new());
            ui.set_reader_blocks(ModelRc::new(VecModel::from(rows)));
        } else {
            set_reader_message(ui, "No cached content.");
        }
    } else {
        ui.set_reader_loading(true);
        let blocks = html_to_blocks(html, item.href.as_deref());
        let mut image_urls = Vec::new();
        let rows: Vec<ReaderBlock> = blocks
            .into_iter()
            .map(|block| {
                let image = block
                    .url
                    .as_deref()
                    .and_then(|url| cached_image(url, READER_IMAGE_SIZE));
                if block.url.is_some() && image.is_none() {
                    image_urls.push(block.url.clone().unwrap_or_default());
                }
                to_reader_block(block, image)
            })
            .collect();
        if rows.is_empty() {
            set_reader_message(ui, "No readable content in this article.");
        } else {
            let rows = make_reader_rows(&title, &meta, rows);
            let blocks = ModelRc::new(VecModel::from(rows));
            ui.set_reader_blocks(blocks.clone());
            ui.set_reader_loading(false);
            spawn_reader_images(ui, store, state, image_urls);
            remember_reader(id.clone(), blocks);
        }
    }

    if mark_read {
        set_items_flag(
            ui,
            store,
            state,
            Flag::Read,
            std::slice::from_ref(&id),
            true,
        )?;
    }

    if allow_fetch && needs_fetch {
        if let Some((base, token)) = store.credentials().ok().flatten() {
            let ui_weak = ui.as_weak();
            let store = store.clone();
            let state = state.clone();
            let handle = state.lock().unwrap().handle.clone();
            handle.spawn(async move {
                let result = match Client::with_auth(&base, token) {
                    Ok(client) => client.item_contents(std::slice::from_ref(&id)).await,
                    Err(error) => Err(error),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    let still_selected = selected_item(&state, ui.get_article_index())
                        .is_some_and(|item| item.id == id);
                    if !still_selected {
                        return;
                    }
                    match result {
                        Ok(items) if !items.is_empty() => {
                            let _ = store.upsert_items(&items);
                            let loaded = store
                                .item(&id)
                                .ok()
                                .flatten()
                                .is_some_and(|item| !item.body_html().trim().is_empty());
                            if loaded {
                                let _ = select_article(&ui, &store, &state, index, false, false);
                            } else {
                                set_reader_message(&ui, "No content available from the server.");
                            }
                        }
                        Ok(_) => set_reader_message(&ui, "No content available from the server."),
                        Err(error) => {
                            set_reader_message(&ui, &format!("Could not load article: {error}"))
                        }
                    }
                });
            });
        } else {
            set_reader_message(
                ui,
                "No cached content. Connect an account to fetch this article.",
            );
        }
    }
    Ok(())
}

// Keep each text item small: Slint starves input on very large blocks.
fn text_chunks(text: &str) -> Vec<String> {
    const MAX_CHARS: usize = 4000;
    const MAX_LINES: usize = 200;
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut lines = 0;
    for line in text.lines() {
        let mut rest = line;
        loop {
            let cut = rest
                .char_indices()
                .nth(MAX_CHARS)
                .map_or(rest.len(), |(i, _)| {
                    rest[..i]
                        .rfind(char::is_whitespace)
                        .filter(|&i| i > 0)
                        .unwrap_or(i)
                });
            current.push_str(&rest[..cut]);
            current.push('\n');
            lines += 1;
            if lines >= MAX_LINES || current.len() >= MAX_CHARS {
                chunks.push(std::mem::take(&mut current));
                lines = 0;
            }
            rest = rest[cut..].trim_start_matches(char::is_whitespace);
            if rest.is_empty() {
                break;
            }
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn to_reader_block(block: Block, image: Option<slint::Image>) -> ReaderBlock {
    let kind = match block.kind {
        BlockKind::Heading(1) => ReaderKind::H1,
        BlockKind::Heading(2) => ReaderKind::H2,
        BlockKind::Heading(3) => ReaderKind::H3,
        BlockKind::Heading(4) => ReaderKind::H4,
        BlockKind::Heading(5) => ReaderKind::H5,
        BlockKind::Heading(_) => ReaderKind::H6,
        BlockKind::Paragraph => ReaderKind::P,
        BlockKind::ListItem { .. } => ReaderKind::Li,
        BlockKind::Quote => ReaderKind::Quote,
        BlockKind::Code => ReaderKind::Code,
        BlockKind::Rule => ReaderKind::Rule,
        BlockKind::Image => ReaderKind::Image,
        BlockKind::Table => ReaderKind::Table,
    };
    let text = if block.kind == BlockKind::Image {
        StyledText::from_markdown(&block.text)
            .unwrap_or_else(|_| StyledText::from_plain_text(&block.text))
    } else {
        StyledText::default()
    };
    let chunks = if matches!(block.kind, BlockKind::Rule | BlockKind::Image) {
        Vec::new()
    } else {
        text_chunks(&block.text)
            .into_iter()
            .map(|chunk| {
                if block.kind == BlockKind::Code {
                    StyledText::from_plain_text(&chunk)
                } else {
                    let markdown = if matches!(block.kind, BlockKind::Heading(_)) {
                        format!("**{}**", chunk.trim())
                    } else {
                        chunk
                    };
                    StyledText::from_markdown(&markdown)
                        .unwrap_or_else(|_| StyledText::from_plain_text(&markdown))
                }
            })
            .collect()
    };
    let source = block.url.unwrap_or_default();
    let has_image = image.is_some();
    ReaderBlock {
        kind,
        label: block.label.into(),
        text,
        chunks: ModelRc::new(VecModel::from(chunks)),
        indent: match block.kind {
            BlockKind::ListItem { depth } => depth as i32,
            _ => 0,
        },
        source: source.into(),
        has_image,
        image: image.unwrap_or_default(),
    }
}

fn spawn_reader_images(
    ui: &MainWindow,
    store: &Arc<Store>,
    state: &Arc<Mutex<UiState>>,
    urls: Vec<String>,
) {
    for url in urls {
        if !state.lock().unwrap().pending_media.insert(url.clone()) {
            continue;
        }
        let ui_weak = ui.as_weak();
        let store = store.clone();
        let state = state.clone();
        let handle = state.lock().unwrap().handle.clone();
        handle.spawn(async move {
            let permit = IMAGE_FETCH_SLOTS.acquire().await;
            let decoded = match permit {
                Ok(_permit) => decoded_image(store, url.clone(), READER_IMAGE_SIZE).await,
                Err(_) => None,
            };
            let _ = slint::invoke_from_event_loop(move || {
                state.lock().unwrap().pending_media.remove(&url);
                let Some(ui) = ui_weak.upgrade() else { return };
                let Some(buffer) = decoded else {
                    return;
                };
                let image =
                    remember_image(&url, READER_IMAGE_SIZE, slint::Image::from_rgba8(buffer));
                let model = ui.get_reader_blocks();
                for index in 0..model.row_count() {
                    let Some(mut row) = model.row_data(index) else {
                        continue;
                    };
                    if row.source.as_str() == url.as_str() {
                        row.image = image.clone();
                        row.has_image = true;
                        model.set_row_data(index, row);
                    }
                }
            });
        });
    }
}

fn text_reader_block(kind: ReaderKind, text: &str) -> ReaderBlock {
    ReaderBlock {
        kind,
        label: text.into(),
        text: StyledText::default(),
        chunks: ModelRc::new(VecModel::from(Vec::<StyledText>::new())),
        indent: 0,
        source: "".into(),
        image: slint::Image::default(),
        has_image: false,
    }
}

fn make_reader_rows(title: &str, meta: &str, content: Vec<ReaderBlock>) -> Vec<ReaderBlock> {
    let mut rows = Vec::with_capacity(content.len() + 3);
    if title.is_empty() {
        if content.is_empty() {
            rows.push(text_reader_block(ReaderKind::Empty, "No article selected"));
        }
    } else {
        rows.push(text_reader_block(ReaderKind::Title, title));
        if !meta.is_empty() {
            rows.push(text_reader_block(ReaderKind::Meta, meta));
        }
        rows.push(text_reader_block(ReaderKind::Rule, ""));
    }
    rows.extend(content);
    rows
}

fn set_reader_message(ui: &MainWindow, message: &str) {
    let block = ReaderBlock {
        kind: ReaderKind::P,
        label: "".into(),
        text: StyledText::from_plain_text(message),
        chunks: ModelRc::new(VecModel::from(Vec::<StyledText>::new())),
        indent: 0,
        source: "".into(),
        image: slint::Image::default(),
        has_image: false,
    };
    let rows = make_reader_rows(
        ui.get_reader_title().as_str(),
        ui.get_reader_meta().as_str(),
        vec![block],
    );
    ui.set_reader_blocks(ModelRc::new(VecModel::from(rows)));
    ui.set_reader_loading(false);
}

fn open_external(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    };
    #[cfg(target_os = "windows")]
    let mut command = {
        // Not `cmd /C start`: cmd would treat `&` in the URL as a command separator.
        let mut command = std::process::Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", url]);
        command
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    command.spawn().map(|_| ())
}

fn move_article(ui: &MainWindow, store: &Arc<Store>, state: &Arc<Mutex<UiState>>, delta: i32) {
    let len = state.lock().unwrap().items.len() as i32;
    if len == 0 {
        return;
    }
    let current = ui.get_article_index();
    let next = if current < 0 {
        0
    } else {
        (current + delta).clamp(0, len - 1)
    };
    ui.set_article_index(next);
    ui.set_compact_page(CompactPage::Reader);
    ui.invoke_reveal_article(next);
    apply_selection(state, next, false, false);
    sync_article_rows(ui, state);
    let _ = select_article(ui, store, state, next, true, true);
}

fn apply_selection(state: &Arc<Mutex<UiState>>, index: i32, ctrl: bool, shift: bool) -> bool {
    let mut state = state.lock().unwrap();
    let Some(item) = state.items.get(index.max(0) as usize) else {
        return false;
    };
    let id = item.id.clone();
    if shift {
        let anchor = state.anchor.clone();
        let anchor_index = anchor
            .and_then(|anchor| state.items.iter().position(|item| item.id == anchor))
            .unwrap_or(index.max(0) as usize);
        let (first, last) = (
            anchor_index.min(index.max(0) as usize),
            anchor_index.max(index.max(0) as usize),
        );
        if !ctrl {
            state.selected.clear();
        }
        let ids: Vec<String> = state.items[first..=last]
            .iter()
            .map(|item| item.id.clone())
            .collect();
        state.selected.extend(ids);
    } else if ctrl {
        if !state.selected.remove(&id) {
            state.selected.insert(id.clone());
        }
        state.anchor = Some(id);
    } else {
        state.selected.clear();
        state.selected.insert(id.clone());
        state.anchor = Some(id);
    }
    true
}

fn move_list_selection(ui: &MainWindow, state: &Arc<Mutex<UiState>>, delta: i32) {
    let Some(next) = shift_select_in_view(state, ui.get_article_index(), delta) else {
        return;
    };
    ui.set_article_index(next);
    ui.invoke_reveal_article(next);
    sync_article_rows(ui, state);
}

fn shift_select_in_view(state: &Arc<Mutex<UiState>>, current: i32, delta: i32) -> Option<i32> {
    if delta == 0 {
        return None;
    }
    let (start, len) = {
        let state = state.lock().unwrap();
        let len = state.items.len();
        if len == 0 {
            return None;
        }
        let start = if current < 0 {
            if delta > 0 { 0 } else { len as i32 - 1 }
        } else {
            current.min(len as i32 - 1)
        };
        (start, len)
    };
    if current < 0 {
        apply_selection(state, start, false, false);
        return Some(start);
    }

    {
        let mut state = state.lock().unwrap();
        let anchor_is_valid = state
            .anchor
            .as_ref()
            .is_some_and(|anchor| state.items.iter().any(|item| &item.id == anchor));
        if !anchor_is_valid {
            state.anchor = Some(state.items[start as usize].id.clone());
        }
    }
    let next = (start + delta).clamp(0, len as i32 - 1);
    apply_selection(state, next, false, true);
    Some(next)
}

fn select_all_in_view(state: &Arc<Mutex<UiState>>) -> usize {
    let mut state = state.lock().unwrap();
    state.selected = state.items.iter().map(|item| item.id.clone()).collect();
    state.anchor = state.items.first().map(|item| item.id.clone());
    state.items.len()
}

fn context_selection(state: &Arc<Mutex<UiState>>, index: i32) -> bool {
    let mut state = state.lock().unwrap();
    let Some(item) = state.items.get(index.max(0) as usize) else {
        return false;
    };
    let id = item.id.clone();
    if !state.selected.contains(&id) {
        state.selected.clear();
        state.selected.insert(id.clone());
        state.anchor = Some(id);
    }
    true
}

fn cached_reader(id: &str) -> Option<ModelRc<ReaderBlock>> {
    READER_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let index = cache.iter().position(|(key, _)| key == id)?;
        let entry = cache.remove(index)?;
        let blocks = entry.1.clone();
        cache.push_back(entry);
        Some(blocks)
    })
}

fn remember_reader(id: String, blocks: ModelRc<ReaderBlock>) {
    READER_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(index) = cache.iter().position(|(key, _)| *key == id) {
            cache.remove(index);
        }
        cache.push_back((id, blocks));
        while cache.len() > READER_CACHE_LIMIT {
            cache.pop_front();
        }
    });
}

// Images may have finished loading while another article was open. Apply anything
// already decoded and retry the rest for the cached model.
fn hydrate_reader_images(
    ui: &MainWindow,
    store: &Arc<Store>,
    state: &Arc<Mutex<UiState>>,
    blocks: &ModelRc<ReaderBlock>,
) {
    let mut missing = Vec::new();
    for index in 0..blocks.row_count() {
        let Some(mut row) = blocks.row_data(index) else {
            continue;
        };
        if row.source.is_empty() || row.has_image {
            continue;
        }
        let url = row.source.to_string();
        if let Some(image) = cached_image(&url, READER_IMAGE_SIZE) {
            row.image = image;
            row.has_image = true;
            blocks.set_row_data(index, row);
        } else {
            missing.push(url);
        }
    }
    if !missing.is_empty() {
        spawn_reader_images(ui, store, state, missing);
    }
}

// The loaded items among `ids` whose flag differs from `value`, with their current value.
fn flag_changes(
    state: &Arc<Mutex<UiState>>,
    ids: &[String],
    flag: Flag,
    value: bool,
) -> Vec<Change> {
    let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    state
        .lock()
        .unwrap()
        .items
        .iter()
        .filter(|item| ids.contains(item.id.as_str()) && flag.get(item) != value)
        .map(|item| Change {
            id: item.id.clone(),
            was: flag.get(item),
        })
        .collect()
}

fn record_undo(state: &Arc<Mutex<UiState>>, action: UndoAction) {
    if action.changes.is_empty() {
        return;
    }
    let mut state = state.lock().unwrap();
    state.undo.push_back(action);
    while state.undo.len() > UNDO_LIMIT {
        state.undo.pop_front();
    }
}

fn undo_last(ui: &MainWindow, store: &Arc<Store>, state: &Arc<Mutex<UiState>>) {
    ui.set_undo_toast("".into());
    let action = state.lock().unwrap().undo.pop_back();
    let Some(action) = action else {
        ui.set_status("Nothing to undo.".into());
        return;
    };
    let (on, off): (Vec<&Change>, Vec<&Change>) =
        action.changes.iter().partition(|change| change.was);
    let ids = |changes: Vec<&Change>| -> Vec<String> {
        changes
            .into_iter()
            .map(|change| change.id.clone())
            .collect()
    };
    let result = set_items_flag(ui, store, state, action.flag, &ids(on), true)
        .and_then(|()| set_items_flag(ui, store, state, action.flag, &ids(off), false));
    match result {
        Ok(()) => {
            let remaining = state.lock().unwrap().undo.len();
            let hint = if remaining > 0 {
                " Ctrl+Z for more."
            } else {
                ""
            };
            ui.set_status(
                format!(
                    "Undid last change for {} article(s).{hint}",
                    action.changes.len()
                )
                .into(),
            );
        }
        Err(error) => {
            state.lock().unwrap().undo.push_back(action);
            ui.set_status(format!("Undo failed: {error}").into());
        }
    }
}

fn mark_selected(
    ui: &MainWindow,
    store: &Arc<Store>,
    state: &Arc<Mutex<UiState>>,
    flag: Flag,
    value: bool,
) {
    let changes = flag_changes(state, &selected_ids(state), flag, value);
    if changes.is_empty() {
        return;
    }
    let ids: Vec<String> = changes.iter().map(|change| change.id.clone()).collect();
    if let Err(error) = set_items_flag(ui, store, state, flag, &ids, value) {
        ui.set_status(format!("Update failed: {error}").into());
        return;
    }
    record_undo(state, UndoAction { flag, changes });
    let count = ids.len();
    let done = match (flag, value) {
        (Flag::Read, true) => format!("Marked {count} article(s) read"),
        (Flag::Read, false) => format!("Marked {count} article(s) unread"),
        (Flag::Starred, true) => format!("Starred {count} article(s)"),
        (Flag::Starred, false) => format!("Unstarred {count} article(s)"),
    };
    ui.set_undo_toast_count(count as i32);
    ui.set_undo_toast(done.as_str().into());
    ui.set_status(format!("{done} (queued) — Ctrl+Z to undo").into());
}

// Sets the flag locally, then updates the list rows and sidebar badges and queues a push.
fn set_items_flag(
    ui: &MainWindow,
    store: &Arc<Store>,
    state: &Arc<Mutex<UiState>>,
    flag: Flag,
    ids: &[String],
    value: bool,
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let changed = write_flag(store, state, flag, ids, value)?;
    sync_article_rows(ui, state);
    let step = if value { 1 } else { -1 };
    match flag {
        Flag::Read => {
            let mut unread: HashMap<&str, i32> = HashMap::new();
            for item in &changed {
                *unread.entry(item.feed_id.as_str()).or_default() -= step;
            }
            for (feed_id, delta) in unread {
                adjust_unread(ui, feed_id, delta);
            }
            let starred = changed.iter().filter(|item| item.starred).count() as i32;
            adjust_starred_read(ui, -step * starred);
        }
        Flag::Starred => adjust_starred(ui, step * changed.len() as i32),
    }
    schedule_push(ui, store, state);
    Ok(())
}

// Writes the flag to the store and the loaded items. Returns the loaded items it changed, as
// they were before.
fn write_flag(
    store: &Store,
    state: &Arc<Mutex<UiState>>,
    flag: Flag,
    ids: &[String],
    value: bool,
) -> Result<Vec<ItemSummary>> {
    match flag {
        Flag::Read => store.set_read(ids, value)?,
        Flag::Starred => store.set_starred(ids, value)?,
    }
    let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut changed = Vec::new();
    for item in &mut state.lock().unwrap().items {
        if ids.contains(item.id.as_str()) && flag.get(item) != value {
            changed.push(item.clone());
            flag.set(item, value);
        }
    }
    Ok(changed)
}

fn selected_ids(state: &Arc<Mutex<UiState>>) -> Vec<String> {
    state.lock().unwrap().selected.iter().cloned().collect()
}

fn selected_links(state: &Arc<Mutex<UiState>>) -> Vec<String> {
    let state = state.lock().unwrap();
    let mut seen = HashSet::new();
    state
        .items
        .iter()
        .filter(|item| state.selected.contains(&item.id))
        .filter_map(|item| item.href.as_deref())
        .filter(|href| is_web_url(href))
        .filter(|href| seen.insert(href.to_string()))
        .map(ToString::to_string)
        .collect()
}

fn open_selected(
    ui: &MainWindow,
    store: &Arc<Store>,
    state: &Arc<Mutex<UiState>>,
    mark_read: bool,
) {
    open_selected_with(ui, store, state, mark_read, open_external, "Opened");
}

// Opens the selected article links with the configured external program.
fn open_selected_with_command(
    ui: &MainWindow,
    store: &Arc<Store>,
    state: &Arc<Mutex<UiState>>,
    mark_read: bool,
) {
    let template = ui.get_open_with_command().to_string();
    let Some(program) = command_program(&template) else {
        ui.set_status("Set an external program in Settings first.".into());
        return;
    };
    if selected_links(state).is_empty() {
        ui.set_status("No link for the selected article(s).".into());
        return;
    }
    let result = open_selected_with(
        ui,
        store,
        state,
        mark_read,
        |link| {
            split_command(&template, link)
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty command")
                })
                .and_then(|parts| launch_command(&parts))
        },
        &format!("Opened with {program}"),
    );
    if let Some(error) = result {
        ui.set_status(format!("Could not run {program}: {error}").into());
    }
}

// Runs the browser opener or the configured program, then marks what actually opened as read.
fn open_selected_with(
    ui: &MainWindow,
    store: &Arc<Store>,
    state: &Arc<Mutex<UiState>>,
    mark_read: bool,
    open: impl Fn(&str) -> std::io::Result<()>,
    status_prefix: &str,
) -> Option<std::io::Error> {
    let links = selected_links(state);
    if links.is_empty() {
        ui.set_status("No link for the selected article(s).".into());
        return None;
    }
    let mut opened_links = HashSet::new();
    let mut last_error = None;
    for link in &links {
        match open(link) {
            Ok(()) => {
                opened_links.insert(link.as_str());
            }
            Err(error) => last_error = Some(error),
        }
    }
    let opened = opened_links.len();
    if opened == 0
        && let Some(error) = last_error.take()
    {
        return Some(error);
    }
    if mark_read && opened > 0 {
        let ids: Vec<String> = {
            let state = state.lock().unwrap();
            state
                .items
                .iter()
                .filter(|item| state.selected.contains(&item.id))
                .filter(|item| {
                    item.href
                        .as_deref()
                        .is_some_and(|href| opened_links.contains(href))
                })
                .map(|item| item.id.clone())
                .collect()
        };
        if let Err(error) = set_items_flag(ui, store, state, Flag::Read, &ids, true) {
            ui.set_status(
                format!("Opened {opened} link(s), but marking read failed: {error}").into(),
            );
            return None;
        }
    }
    let suffix = if opened == 1 { "" } else { "s" };
    ui.set_status(format!("{status_prefix} {opened} link{suffix}.").into());
    last_error
}

// The default for the "open with" command, and a visible example of the `{}` placeholder.
const OPEN_WITH_DEFAULT: &str = "mpv --force-window=yes {}";

fn saved_open_with_command(store: &Store) -> String {
    store
        .state("open_with_command")
        .ok()
        .flatten()
        .unwrap_or_else(|| OPEN_WITH_DEFAULT.into())
}

// Splits a command template into arguments the way a POSIX shell would, without running one.
// `{}` in any argument is replaced by the URL; without a placeholder the URL is appended.
fn split_command(template: &str, url: &str) -> Option<Vec<String>> {
    let template = template.trim();
    if template.is_empty() {
        return None;
    }
    let mut parts = shell_words::split(template).ok()?;
    if parts.is_empty() {
        return None;
    }
    let mut substituted = false;
    for part in &mut parts {
        if part.contains("{}") {
            *part = part.replace("{}", url);
            substituted = true;
        }
    }
    if !substituted {
        parts.push(url.to_string());
    }
    Some(parts)
}

// The program name for status messages: the first argument's file name, without a path.
fn command_program(template: &str) -> Option<String> {
    let first = shell_words::split(template.trim())
        .ok()?
        .into_iter()
        .next()?;
    let name = first.rsplit(['/', '\\']).next().unwrap_or(&first);
    let name = name.strip_suffix(".exe").unwrap_or(name);
    (!name.is_empty()).then(|| name.to_string())
}

fn launch_command(parts: &[String]) -> std::io::Result<()> {
    let (program, args) = parts
        .split_first()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty command"))?;
    std::process::Command::new(program)
        .args(args)
        .spawn()
        .map(|_| ())
}

fn copy_selected_links(ui: &MainWindow, state: &Arc<Mutex<UiState>>) {
    let links = selected_links(state);
    if links.is_empty() {
        ui.set_status("No link for the selected article(s).".into());
        return;
    }
    let result = set_clipboard_text(links.join("\n"));
    match result {
        Ok(()) => ui.set_status(format!("Copied {} link(s).", links.len()).into()),
        Err(error) => ui.set_status(format!("Could not copy link: {error}").into()),
    }
}

/// Types what is tapped on the on-screen keyboard into the focused text field.
fn connect_on_screen_keyboard(ui: &MainWindow) {
    let weak = ui.as_weak();
    ui.global::<VirtualKeyboardHandler>()
        .on_key_pressed(move |text| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let pressed = slint::platform::WindowEvent::KeyPressed { text: text.clone() };
            ui.window().dispatch_event(pressed);
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
        });
}

// Keep the clipboard alive so X11 keeps serving after this call.
#[cfg(feature = "desktop")]
static CLIPBOARD: std::sync::OnceLock<Mutex<Option<arboard::Clipboard>>> =
    std::sync::OnceLock::new();

#[cfg(feature = "desktop")]
fn set_clipboard_text(text: String) -> Result<(), arboard::Error> {
    let slot = CLIPBOARD.get_or_init(|| Mutex::new(None));
    let mut slot = slot.lock().unwrap();
    if slot.is_none() {
        *slot = Some(arboard::Clipboard::new()?);
    }
    slot.as_mut().unwrap().set_text(text)
}

#[cfg(not(feature = "desktop"))]
fn set_clipboard_text(_text: String) -> Result<(), &'static str> {
    Err("this device has no clipboard")
}

fn selected_item(state: &Arc<Mutex<UiState>>, index: i32) -> Option<ItemSummary> {
    if index < 0 {
        return None;
    }
    state.lock().unwrap().items.get(index as usize).cloned()
}

fn selected_item_or_first(state: &Arc<Mutex<UiState>>, index: i32) -> Option<ItemSummary> {
    selected_item(state, index).or_else(|| {
        let state = state.lock().unwrap();
        state
            .items
            .iter()
            .find(|item| state.selected.contains(&item.id))
            .cloned()
    })
}

fn current_stream(state: &Arc<Mutex<UiState>>, index: i32) -> Stream {
    state
        .lock()
        .unwrap()
        .streams
        .get(index.max(0) as usize)
        .cloned()
        .unwrap_or(Stream::All)
}

fn display_title(title: &str) -> String {
    if title.trim().is_empty() {
        "(untitled)".into()
    } else {
        title.to_string()
    }
}

// "18 Mar 2024" — UTC, since the app stores UTC seconds and has no timezone database.
fn absolute_date(secs: i64) -> Option<String> {
    if secs <= 0 {
        return None;
    }
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = secs.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let month = *MONTHS.get(month as usize - 1)?;
    Some(format!("{day} {month} {year}"))
}

// Howard Hinnant's days-to-civil algorithm, shifted to the 0000-03-01 era.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn relative_time(secs: i64) -> String {
    if secs <= 0 {
        return String::new();
    }
    short_age(secs, since_epoch().as_secs() as i64)
}

const READER_FONT_FAMILY: &str = "Nieuwser Reader";
const READER_LINE_HEIGHT: f32 = 1.625;
const NOTO_EMOJI: &[u8] = include_bytes!("../assets/fonts/NotoEmoji-VariableFont_wght.ttf");

fn configure_fonts() -> Result<()> {
    use slint::fontique_012::fontique::{Blob, GenericFamily};

    let mut fonts = slint::fontique_012::shared_collection();
    let family = fonts
        .register_fonts(Blob::new(Arc::new(NOTO_EMOJI)), None)
        .first()
        .map(|(family, _)| *family)
        .ok_or_else(|| anyhow::anyhow!("bundled Noto Emoji font is invalid"))?;
    fonts.set_generic_families(GenericFamily::Emoji, std::iter::once(family));
    #[cfg(feature = "eink")]
    eink::register_fonts(&mut fonts);
    register_reader_font(&mut fonts);
    Ok(())
}

/// Registers a copy of the system sans font under our own family, with its line
/// metrics rewritten so that StyledText (which has no line-height property)
/// still lays out with a fixed reading line height.
fn register_reader_font(fonts: &mut slint::fontique_012::fontique::Collection) {
    use slint::fontique_012::fontique::{
        Attributes, Blob, FontInfoOverride, FontStyle, FontWeight, GenericFamily, QueryFamily,
        QueryStatus, SourceCache,
    };

    let mut source_cache = SourceCache::default();
    for (weight, style) in [
        (FontWeight::NORMAL, FontStyle::Normal),
        (FontWeight::BOLD, FontStyle::Normal),
        (FontWeight::NORMAL, FontStyle::Italic),
    ] {
        let mut query = fonts.query(&mut source_cache);
        query.set_families([
            QueryFamily::Named("Noto Sans"),
            QueryFamily::Generic(GenericFamily::SansSerif),
        ]);
        query.set_attributes(Attributes {
            weight,
            style,
            ..Default::default()
        });
        let mut found = None;
        query.matches_with(|font| {
            found = Some(font.blob.data().to_vec());
            QueryStatus::Stop
        });
        drop(query);

        let Some(mut data) = found else { continue };
        if !retune_line_metrics(&mut data, READER_LINE_HEIGHT) {
            continue;
        }
        fonts.register_fonts(
            Blob::new(Arc::new(data)),
            Some(FontInfoOverride {
                family_name: Some(READER_FONT_FAMILY),
                ..Default::default()
            }),
        );
    }
}

fn retune_line_metrics(data: &mut [u8], target: f32) -> bool {
    let mut tuned = false;
    for directory in sfnt_directories(data) {
        let Some(tables) = sfnt_tables(data, directory) else {
            continue;
        };
        let Some(head) = tables.head else { continue };
        let Some(hhea) = tables.hhea else { continue };
        let Some(upm) = head
            .checked_add(18)
            .and_then(|offset| read_u16(data, offset))
            .filter(|&upm| upm > 0)
        else {
            continue;
        };
        let target_units = (target * f32::from(upm)).round() as i32;

        if let (Some(ascender), Some(descender)) = (
            hhea.checked_add(4)
                .and_then(|offset| read_i16(data, offset)),
            hhea.checked_add(6)
                .and_then(|offset| read_i16(data, offset)),
        ) {
            let gap = target_units - (i32::from(ascender) - i32::from(descender));
            if let Some(offset) = hhea.checked_add(8) {
                tuned |= write_i16(data, offset, gap);
            }
        }

        if let Some(os2) = tables.os2
            && let (Some(ascender), Some(descender)) = (
                os2.checked_add(68)
                    .and_then(|offset| read_i16(data, offset)),
                os2.checked_add(70)
                    .and_then(|offset| read_i16(data, offset)),
            )
        {
            let gap = target_units - (i32::from(ascender) - i32::from(descender));
            if let Some(offset) = os2.checked_add(72) {
                tuned |= write_i16(data, offset, gap);
            }
        }
    }
    tuned
}

struct SfntTables {
    head: Option<usize>,
    hhea: Option<usize>,
    os2: Option<usize>,
}

fn sfnt_directories(data: &[u8]) -> Vec<usize> {
    if data.get(..4) == Some(b"ttcf") {
        let count = read_u32(data, 8).unwrap_or(0).min(64) as usize;
        (0..count)
            .filter_map(|index| 12usize.checked_add(index.checked_mul(4)?))
            .filter_map(|offset| read_u32(data, offset))
            .map(|offset| offset as usize)
            .filter(|&offset| offset.checked_add(12).is_some_and(|end| end <= data.len()))
            .collect()
    } else if data.len() >= 12 {
        vec![0]
    } else {
        Vec::new()
    }
}

fn sfnt_tables(data: &[u8], directory: usize) -> Option<SfntTables> {
    let count = directory
        .checked_add(4)
        .and_then(|offset| read_u16(data, offset))? as usize;
    let mut tables = SfntTables {
        head: None,
        hhea: None,
        os2: None,
    };
    for index in 0..count {
        let record = directory
            .checked_add(12)?
            .checked_add(index.checked_mul(16)?)?;
        let tag = data.get(record..record.checked_add(4)?)?;
        let offset = record
            .checked_add(8)
            .and_then(|offset| read_u32(data, offset))? as usize;
        match tag {
            b"head" => tables.head = Some(offset),
            b"hhea" => tables.hhea = Some(offset),
            b"OS/2" => tables.os2 = Some(offset),
            _ => {}
        }
    }
    Some(tables)
}

fn read_u16(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        data.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn read_i16(data: &[u8], offset: usize) -> Option<i16> {
    read_u16(data, offset).map(|value| value as i16)
}

fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        data.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn write_i16(data: &mut [u8], offset: usize, value: i32) -> bool {
    let Ok(value) = i16::try_from(value) else {
        return false;
    };
    let Some(end) = offset.checked_add(2) else {
        return false;
    };
    let Some(slot) = data.get_mut(offset..end) else {
        return false;
    };
    slot.copy_from_slice(&value.to_be_bytes());
    true
}

fn db_path() -> Result<PathBuf> {
    accounts::resolve_db_path(&accounts::data_root())
}

fn relaunch() -> Result<()> {
    let exe = match std::env::var_os("APPIMAGE").filter(|path| !path.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()
            .map_err(|error| anyhow::anyhow!("could not determine the executable path: {error}"))?,
    };
    let mut command = std::process::Command::new(exe);
    command.args(std::env::args_os().skip(1));
    command
        .spawn()
        .map_err(|error| anyhow::anyhow!("could not restart Nieuwser: {error}"))?;
    Ok(())
}

#[cfg(test)]
mod article_model_tests {
    use super::*;

    fn article(id: &str) -> ArticleRow {
        ArticleRow {
            id: id.into(),
            title: format!("Article {id}").into(),
            feed: "Feed".into(),
            time: "now".into(),
            read: false,
            starred: false,
            selected: false,
        }
    }

    #[test]
    fn reconciles_insertions_removals_and_updates_in_place() {
        let model = VecModel::from(vec![article("a"), article("b"), article("c")]);
        reconcile_article_model(&model, vec![article("a"), article("c"), article("d")]);
        assert_eq!(model.row_count(), 3);
        assert_eq!(model.row_data(0).unwrap().id, "a");
        assert_eq!(model.row_data(1).unwrap().id, "c");
        assert_eq!(model.row_data(2).unwrap().id, "d");

        let mut changed = article("a");
        changed.read = true;
        reconcile_article_model(&model, vec![changed.clone(), article("c"), article("d")]);
        assert!(model.row_data(0).unwrap().read);
        assert_eq!(model.row_data(0).unwrap().id, "a");
        assert_eq!(model.row_data(1).unwrap().id, "c");
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    #[test]
    fn preview_text_reads_only_the_start_of_long_articles() {
        let html = format!("<p>{}</p>", "é ".repeat(20_000));
        let text = preview_text(&html);
        assert_eq!(text.split_whitespace().count(), 80);
    }
}

#[cfg(test)]
mod shortcut_tests {
    use super::*;

    #[test]
    fn warns_only_about_remote_cleartext_servers() {
        assert!(is_cleartext_remote(
            "http://rss.example.net/api/greader.php"
        ));
        assert!(is_cleartext_remote("HTTP://localhost.example.net"));
        for safe in [
            "https://rss.example.net",
            "http://localhost:8080/api",
            "http://127.0.0.1/",
            "http://[::1]",
        ] {
            assert!(!is_cleartext_remote(safe), "{safe}");
        }
    }

    #[test]
    fn text_size_defaults_to_the_middle_step() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(saved_text_size(&store), 1);
        store.set_state("text_size", "largest").unwrap();
        assert_eq!(saved_text_size(&store), 4);
        store.set_state("text_size", "huge").unwrap();
        assert_eq!(saved_text_size(&store), 1);
    }

    #[test]
    fn normalizes_editable_shortcuts() {
        assert_eq!(normalize_shortcut("J"), Some("j".into()));
        assert_eq!(normalize_shortcut(","), Some(",".into()));
        assert_eq!(normalize_shortcut("jk"), None);
        assert_eq!(normalize_shortcut("?"), None);
        assert_eq!(normalize_shortcut(" "), None);
        assert_eq!(normalize_shortcut("é"), None);
    }

    #[test]
    fn color_mode_defaults_to_the_system_and_keeps_an_old_dark_choice() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(saved_color_mode(&store), ColorMode::System);
        store.set_state("dark_mode", "0").unwrap();
        assert_eq!(saved_color_mode(&store), ColorMode::System);
        store.set_state("dark_mode", "1").unwrap();
        assert_eq!(saved_color_mode(&store), ColorMode::Dark);
        for mode in [ColorMode::Light, ColorMode::System, ColorMode::Dark] {
            store
                .set_state("color_mode", color_mode_name(mode))
                .unwrap();
            assert_eq!(saved_color_mode(&store), mode);
        }
    }

    #[test]
    fn uses_freshrss_action_defaults_where_keys_do_not_conflict() {
        let defaults: Vec<_> = SHORTCUTS.iter().map(|(_, _, default)| *default).collect();
        assert_eq!(defaults, ["j", "k", "r", "f", "o"]);
    }
}

#[cfg(test)]
mod reader_layout_tests {
    use super::*;
    use slint::platform::{
        Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    };

    struct Headless;

    impl Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
        }
    }

    // Slint keeps the installed platform for the whole test process, so tests that render run
    // one at a time; winit initializes on the first window and then the headless platform can
    // no longer be installed.
    fn init_headless() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        slint::platform::set_platform(Box::new(Headless)).unwrap();
        guard
    }

    #[test]
    fn retunes_font_line_metrics() {
        let mut data = NOTO_EMOJI.to_vec();
        assert!(retune_line_metrics(&mut data, READER_LINE_HEIGHT));
        let directory = sfnt_directories(&data)[0];
        let tables = sfnt_tables(&data, directory).unwrap();
        let upm = read_u16(&data, tables.head.unwrap() + 18).unwrap();
        let hhea = tables.hhea.unwrap();
        let ascender = read_i16(&data, hhea + 4).unwrap();
        let descender = read_i16(&data, hhea + 6).unwrap();
        let gap = read_i16(&data, hhea + 8).unwrap();
        let ratio = (f32::from(ascender) - f32::from(descender) + f32::from(gap)) / f32::from(upm);
        assert!((ratio - READER_LINE_HEIGHT).abs() < 0.002);
    }

    #[test]
    fn color_mode_switches_the_theme() {
        let _guard = init_headless();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1000, 800));
        ui.show().unwrap();
        ui.set_color_mode(ColorMode::Dark);
        slint::platform::update_timers_and_animations();
        assert!(ui.global::<Theme>().get_dark());
        let dark = ui.window().take_snapshot().unwrap();
        ui.set_color_mode(ColorMode::Light);
        slint::platform::update_timers_and_animations();
        assert!(!ui.global::<Theme>().get_dark());
        let light = ui.window().take_snapshot().unwrap();
        assert_ne!(dark.as_bytes(), light.as_bytes());
        // Headless there is no system preference to follow, which leaves the light default.
        ui.set_color_mode(ColorMode::System);
        slint::platform::update_timers_and_animations();
        assert!(!ui.global::<Theme>().get_dark());
    }

    #[test]
    fn headings_render_bold() {
        let block = to_reader_block(
            Block {
                kind: BlockKind::Heading(2),
                label: String::new(),
                text: "Section".into(),
                url: None,
            },
            None,
        );
        let expected = StyledText::from_markdown("**Section**").unwrap();
        assert_eq!(block.chunks.row_data(0), Some(expected));
    }

    #[test]
    fn long_reader_renders_and_scrolls() {
        let _guard = init_headless();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1000, 800));

        let mut blocks: Vec<ReaderBlock> = vec![ReaderBlock {
            kind: ReaderKind::Image,
            label: "Image".into(),
            text: StyledText::default(),
            chunks: ModelRc::new(VecModel::from(Vec::<StyledText>::new())),
            indent: 0,
            source: "".into(),
            image: slint::Image::from_rgba8(PixelBuffer::clone_from_slice(&[255, 0, 0, 255], 1, 1)),
            has_image: true,
        }];
        blocks.extend((0..300).map(|index| {
            let text = StyledText::from_plain_text(&format!(
                "Paragraph {index}: Lorem ipsum dolor sit amet, consectetur adipiscing elit."
            ));
            ReaderBlock {
                kind: ReaderKind::P,
                label: "".into(),
                text: text.clone(),
                chunks: ModelRc::new(VecModel::from(vec![text])),
                indent: 0,
                source: "".into(),
                image: slint::Image::default(),
                has_image: false,
            }
        }));
        let rows = make_reader_rows("A long article", "Example feed", blocks);
        ui.set_reader_blocks(ModelRc::new(VecModel::from(rows)));
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();

        let started = std::time::Instant::now();
        let first = ui.window().take_snapshot().unwrap();
        eprintln!("long reader first frame: {:?}", started.elapsed());
        ui.invoke_scroll_reader(-500.0);
        slint::platform::update_timers_and_animations();
        let second = ui.window().take_snapshot().unwrap();

        assert_eq!(first.width(), second.width());
        assert_eq!(first.height(), second.height());
        assert_ne!(first.as_bytes(), second.as_bytes());

        let articles: Vec<ArticleRow> = (0..100)
            .map(|index| ArticleRow {
                id: format!("{index}").into(),
                title: format!("Article {index}").into(),
                feed: "Feed".into(),
                time: "now".into(),
                read: false,
                starred: false,
                selected: index == 50,
            })
            .collect();
        ui.set_articles(ModelRc::new(VecModel::from(articles)));
        slint::platform::update_timers_and_animations();
        let list_before = ui.window().take_snapshot().unwrap();
        ui.set_article_index(50);
        ui.invoke_reveal_article(50);
        slint::platform::update_timers_and_animations();
        let list_after = ui.window().take_snapshot().unwrap();
        assert_ne!(list_before.as_bytes(), list_after.as_bytes());
        ui.window().set_size(slint::PhysicalSize::new(600, 700));
        ui.set_compact_page(CompactPage::List);
        slint::platform::update_timers_and_animations();
        let compact_list = ui.window().take_snapshot().unwrap();
        ui.set_compact_page(CompactPage::Reader);
        slint::platform::update_timers_and_animations();
        let compact_reader = ui.window().take_snapshot().unwrap();
        assert_ne!(compact_list.as_bytes(), compact_reader.as_bytes());

        let next_calls = Rc::new(Cell::new(0));
        ui.on_next_article({
            let next_calls = next_calls.clone();
            move || next_calls.set(next_calls.get() + 1)
        });
        let prev_calls = Rc::new(Cell::new(0));
        ui.on_prev_article({
            let prev_calls = prev_calls.clone();
            move || prev_calls.set(prev_calls.get() + 1)
        });
        let list_calls = Rc::new(Cell::new(0));
        ui.on_return_to_list({
            let list_calls = list_calls.clone();
            move || list_calls.set(list_calls.get() + 1)
        });
        let key = |key: slint::platform::Key| slint::platform::WindowEvent::KeyPressed {
            text: key.into(),
        };
        ui.set_article_index(50);
        // Row heights are estimated until rendered, so the end keeps moving while scrolling to it.
        let scroll_to_end = || {
            for _ in 0..4 {
                ui.invoke_scroll_reader(-100_000.0);
                slint::platform::update_timers_and_animations();
                let _ = ui.window().take_snapshot();
            }
        };
        scroll_to_end();
        ui.window()
            .dispatch_event(key(slint::platform::Key::DownArrow));
        slint::platform::update_timers_and_animations();
        ui.window()
            .dispatch_event(key(slint::platform::Key::DownArrow));
        slint::platform::update_timers_and_animations();
        assert_eq!(next_calls.get(), 0);
        ui.window()
            .dispatch_event(key(slint::platform::Key::DownArrow));
        slint::platform::update_timers_and_animations();
        assert_eq!(next_calls.get(), 1);

        ui.set_article_index(50);
        ui.invoke_scroll_reader(100_000.0);
        slint::platform::update_timers_and_animations();
        let _ = ui.window().take_snapshot();
        ui.window()
            .dispatch_event(key(slint::platform::Key::UpArrow));
        slint::platform::update_timers_and_animations();
        ui.window()
            .dispatch_event(key(slint::platform::Key::UpArrow));
        slint::platform::update_timers_and_animations();
        assert_eq!(prev_calls.get(), 0);
        ui.window()
            .dispatch_event(key(slint::platform::Key::UpArrow));
        slint::platform::update_timers_and_animations();
        assert_eq!(prev_calls.get(), 1);

        // Away from the matching edge, the same presses only scroll.
        for _ in 0..3 {
            ui.window()
                .dispatch_event(key(slint::platform::Key::DownArrow));
            slint::platform::update_timers_and_animations();
        }
        assert_eq!(next_calls.get(), 1);

        // The regular layout responds even when compact-page still says "list".
        ui.window().set_size(slint::PhysicalSize::new(1000, 800));
        ui.set_compact_page(CompactPage::List);
        ui.set_article_index(50);
        scroll_to_end();
        for _ in 0..3 {
            ui.window()
                .dispatch_event(key(slint::platform::Key::PageDown));
            slint::platform::update_timers_and_animations();
        }
        assert_eq!(next_calls.get(), 2);

        let drag = |from: (f32, f32), to: (f32, f32)| {
            let pos = |p: (f32, f32)| slint::LogicalPosition::new(p.0, p.1);
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerPressed {
                    position: pos(from),
                    button: slint::platform::PointerEventButton::Left,
                });
            for step in 1..=4 {
                let progress = step as f32 / 4.0;
                let x = from.0 + (to.0 - from.0) * progress;
                let y = from.1 + (to.1 - from.1) * progress;
                ui.window()
                    .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                        position: pos((x, y)),
                    });
                slint::platform::update_timers_and_animations();
            }
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerReleased {
                    position: pos(to),
                    button: slint::platform::PointerEventButton::Left,
                });
            slint::platform::update_timers_and_animations();
        };

        let touch_drag = |from: (f32, f32), to: (f32, f32)| {
            use i_slint_core::input::TouchPhase;
            let pos = |p: (f32, f32)| i_slint_core::lengths::LogicalPoint::new(p.0, p.1);
            let touch = |point, phase| {
                slint::platform::WindowEvent::internal(slint::platform::InternalEvent::Touch {
                    id: 0,
                    position: point,
                    phase,
                    event_time: None,
                    history: Default::default(),
                })
            };
            ui.window()
                .dispatch_event(touch(pos(from), TouchPhase::Started));
            for step in 1..=4 {
                let progress = step as f32 / 4.0;
                let x = from.0 + (to.0 - from.0) * progress;
                let y = from.1 + (to.1 - from.1) * progress;
                ui.window()
                    .dispatch_event(touch(pos((x, y)), TouchPhase::Moved));
                slint::platform::update_timers_and_animations();
            }
            ui.window()
                .dispatch_event(touch(pos(to), TouchPhase::Ended));
            slint::platform::update_timers_and_animations();
        };

        ui.window().set_size(slint::PhysicalSize::new(600, 700));
        ui.set_compact_page(CompactPage::Reader);
        ui.set_article_index(50);

        // Dragging upward over the image at the top scrolls instead of navigating.
        ui.invoke_scroll_reader(100_000.0);
        let _ = ui.window().take_snapshot();
        // The compact reader's touch drag pans the content itself, so check the scroll offset
        // rather than a rendered frame.
        touch_drag((300.0, 400.0), (300.0, 260.0));
        assert!(
            ui.get_reader_content_y() < 0.0,
            "dragging up at the top should scroll; content-y was {}",
            ui.get_reader_content_y()
        );

        // A downward swipe at the top goes to the previous article.
        ui.invoke_scroll_reader(100_000.0);
        let _ = ui.window().take_snapshot();
        let previous = prev_calls.get();
        drag((300.0, 200.0), (300.0, 340.0));
        assert_eq!(prev_calls.get(), previous + 1);

        // An upward swipe at the bottom goes to the next article.
        ui.invoke_scroll_reader(-100_000.0);
        let _ = ui.window().take_snapshot();
        ui.invoke_scroll_reader(-100_000.0);
        let _ = ui.window().take_snapshot();
        let upcoming = next_calls.get();
        drag((300.0, 400.0), (300.0, 260.0));
        assert_eq!(next_calls.get(), upcoming + 1);

        // Away from the edges, the same drags scroll the reader instead.
        ui.invoke_scroll_reader(100_000.0);
        let _ = ui.window().take_snapshot();
        ui.invoke_scroll_reader(-300.0);
        let _ = ui.window().take_snapshot();
        let before = ui.window().take_snapshot().unwrap();
        let previous = prev_calls.get();
        let upcoming = next_calls.get();
        drag((300.0, 200.0), (300.0, 340.0));
        let after = ui.window().take_snapshot().unwrap();
        assert_ne!(before.as_bytes(), after.as_bytes());
        drag((300.0, 400.0), (300.0, 260.0));
        assert_eq!(prev_calls.get(), previous);
        assert_eq!(next_calls.get(), upcoming);

        // A diagonal up-flick still scrolls instead of being taken as a right swipe back to
        // the list. Slint starts the vertical swipe at 2:1 dominance; the app must not classify
        // the same gesture as horizontal just because dx is slightly larger than dy.
        ui.invoke_scroll_reader(100_000.0);
        let _ = ui.window().take_snapshot();
        let lists = list_calls.get();
        drag((250.0, 400.0), (370.0, 330.0));
        assert!(
            ui.get_reader_content_y() < 0.0,
            "diagonal up-flick should scroll; content-y was {}",
            ui.get_reader_content_y()
        );
        assert_eq!(list_calls.get(), lists);

        // A right swipe returns to the list from anywhere in the reader.
        let lists = list_calls.get();
        drag((100.0, 400.0), (320.0, 400.0));
        assert_eq!(list_calls.get(), lists + 1);

        let before_confirm = ui.window().take_snapshot().unwrap();
        ui.invoke_open_mark_all_confirm();
        slint::platform::update_timers_and_animations();
        let confirm = ui.window().take_snapshot().unwrap();
        assert_ne!(before_confirm.as_bytes(), confirm.as_bytes());
        ui.invoke_close_mark_all_confirm();

        // A fast touch flick delivered as a burst must scroll 1:1 instead of flinging to the
        // end. winit gives touch events no sample time, so Slint's native Flickable derived a
        // huge velocity from the near-zero spacing between queued moves.
        ui.window().set_size(slint::PhysicalSize::new(1000, 800));
        ui.set_compact_page(CompactPage::List);
        ui.invoke_scroll_reader(100_000.0);
        let _ = ui.window().take_snapshot();
        use i_slint_core::input::TouchPhase;
        let touch_at = |point: (f32, f32), phase, nanos: u64| {
            slint::platform::WindowEvent::internal(slint::platform::InternalEvent::Touch {
                id: 0,
                position: i_slint_core::lengths::LogicalPoint::new(point.0, point.1),
                phase,
                event_time: Some(i_slint_core::animations::Instant::from_nanos(nanos)),
                history: Default::default(),
            })
        };
        ui.window()
            .dispatch_event(touch_at((850.0, 600.0), TouchPhase::Started, 0));
        for step in 1..=4u64 {
            ui.window().dispatch_event(touch_at(
                (850.0, 600.0 - 10.0 * step as f32),
                TouchPhase::Moved,
                step * 1_000_000,
            ));
            slint::platform::update_timers_and_animations();
        }
        ui.window()
            .dispatch_event(touch_at((850.0, 560.0), TouchPhase::Ended, 5_000_000));
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(17));
            slint::platform::update_timers_and_animations();
            let _ = ui.window().take_snapshot();
        }
        assert!(
            ui.get_reader_content_y() < -60.0,
            "a touch flick should glide past the drag distance; content-y was {}",
            ui.get_reader_content_y()
        );
        assert!(
            ui.get_reader_content_y() > -600.0,
            "a 40px touch flick should not fling to the end; content-y was {}",
            ui.get_reader_content_y()
        );

        // Wheel scrolling still goes through the Flickable even though it no longer pans drags.
        ui.invoke_scroll_reader(100_000.0);
        let before = ui.get_reader_content_y();
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(850.0, 400.0),
                delta_x: 0.0,
                delta_y: -100.0,
            });
        slint::platform::update_timers_and_animations();
        assert!(
            ui.get_reader_content_y() < before - 50.0,
            "wheel scrolling should still move the reader; content-y was {}",
            ui.get_reader_content_y()
        );
    }

    fn list_rows(count: usize) -> Vec<ArticleRow> {
        (0..count)
            .map(|index| ArticleRow {
                id: format!("{index}").into(),
                title: format!("Article {index}").into(),
                feed: "Feed".into(),
                time: "now".into(),
                read: false,
                starred: false,
                selected: false,
            })
            .collect()
    }

    #[test]
    fn eink_theme_is_black_on_white_whatever_the_color_mode() {
        let _guard = init_headless();
        let ui = MainWindow::new().unwrap();
        ui.show().unwrap();
        let theme = ui.global::<Theme>();
        theme.set_eink(true);
        ui.set_color_mode(ColorMode::Dark);
        slint::platform::update_timers_and_animations();
        assert!(!theme.get_dark());
        let (black, white) = (
            slint::Color::from_rgb_u8(0, 0, 0),
            slint::Color::from_rgb_u8(255, 255, 255),
        );
        assert_eq!(theme.get_text(), black);
        assert_eq!(theme.get_text_muted(), black);
        assert_eq!(theme.get_surface(), white);
        assert_eq!(theme.get_overlay(), white);
    }

    #[test]
    fn text_size_scales_the_interface_but_not_the_reader() {
        let _guard = init_headless();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1200, 800));
        ui.set_articles(ModelRc::new(VecModel::from(list_rows(5))));
        let text = StyledText::from_plain_text("Lorem ipsum dolor sit amet.");
        let blocks = vec![ReaderBlock {
            kind: ReaderKind::P,
            label: "".into(),
            text: text.clone(),
            chunks: ModelRc::new(VecModel::from(vec![text])),
            indent: 0,
            source: "".into(),
            image: slint::Image::default(),
            has_image: false,
        }];
        let rows = make_reader_rows("An article", "Example feed", blocks);
        ui.set_reader_blocks(ModelRc::new(VecModel::from(rows)));
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();

        // The list sits left of the second divider and the reader body below its toolbar. A
        // taller toolbar moves the body down, so compare the outline of the article's last
        // lines (the extent of the ink in each row) instead of fixed pixels.
        let regions = |snapshot: &slint::SharedPixelBuffer<slint::Rgba8Pixel>| {
            let width = snapshot.width() as usize;
            let (mut list, mut outline) = (Vec::new(), Vec::new());
            for pixels in snapshot.as_slice().chunks(width).skip(130) {
                list.extend_from_slice(&pixels[280..660]);
                let row = &pixels[690..1180];
                let inked = |pixel: &slint::Rgba8Pixel| *pixel != row[0];
                if let Some(first) = row.iter().position(inked) {
                    outline.push((first, row.iter().rposition(inked).unwrap()));
                }
            }
            (list, outline.split_off(outline.len().saturating_sub(30)))
        };
        let (list, reader) = regions(&ui.window().take_snapshot().unwrap());
        ui.set_text_size(4);
        slint::platform::update_timers_and_animations();
        let (large_list, large_reader) = regions(&ui.window().take_snapshot().unwrap());
        assert_eq!(reader.len(), 30);
        assert!(list != large_list, "list text should grow");
        assert_eq!(reader, large_reader, "article text keeps its own size");
    }

    #[test]
    fn article_list_loads_more_near_its_end() {
        let _guard = init_headless();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1000, 800));
        let model = Rc::new(VecModel::from(list_rows(100)));
        ui.set_articles(ModelRc::from(model.clone()));
        ui.set_has_more_articles(true);
        let calls = Rc::new(Cell::new(0));
        // The first page request fails (adds nothing); later ones append a page.
        ui.on_load_more({
            let calls = calls.clone();
            let model = model.clone();
            move || {
                calls.set(calls.get() + 1);
                if calls.get() > 1 {
                    model.extend(list_rows(100));
                }
            }
        });
        ui.show().unwrap();
        let settle = || {
            for _ in 0..3 {
                slint::platform::update_timers_and_animations();
                let _ = ui.window().take_snapshot();
            }
        };
        settle();
        assert_eq!(calls.get(), 0, "the top of a long list must not load more");

        ui.set_article_content_y(-100.0 * 64.0);
        settle();
        assert_eq!(calls.get(), 1, "scrolling near the end loads the next page");
        settle();
        assert_eq!(
            calls.get(),
            1,
            "a page that added nothing is not retried by itself"
        );

        ui.set_article_content_y(-100.0 * 64.0 + 10.0);
        settle();
        assert_eq!(calls.get(), 2, "scrolling again retries");
        assert_eq!(model.row_count(), 200);
        settle();
        assert_eq!(calls.get(), 2, "the longer list is no longer near its end");

        ui.set_has_more_articles(false);
        ui.set_article_content_y(-200.0 * 64.0);
        settle();
        assert_eq!(calls.get(), 2, "nothing loads once the list is complete");
    }

    #[test]
    fn on_screen_keyboard_types_into_the_focused_field() {
        let _guard = init_headless();
        let ui = MainWindow::new().unwrap();
        connect_on_screen_keyboard(&ui);
        ui.set_on_screen_keyboard(true);
        ui.window().set_size(slint::PhysicalSize::new(536, 724));
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        let without_keyboard = ui.window().take_snapshot().unwrap();

        // Tapping the search field brings the keyboard up.
        let position = slint::LogicalPosition::new(250.0, 79.0);
        let button = slint::platform::PointerEventButton::Left;
        let window = ui.window();
        window.dispatch_event(slint::platform::WindowEvent::PointerPressed { position, button });
        window.dispatch_event(slint::platform::WindowEvent::PointerReleased { position, button });
        slint::platform::update_timers_and_animations();
        let with_keyboard = ui.window().take_snapshot().unwrap();
        assert_ne!(without_keyboard.as_bytes(), with_keyboard.as_bytes());

        let keys = ui.global::<VirtualKeyboardHandler>();
        for key in ["r", "s", "s", ":", "x"] {
            keys.invoke_key_pressed(key.into());
        }
        keys.invoke_key_pressed(slint::platform::Key::Backspace.into());
        assert_eq!(ui.get_search_query(), "rss:");
    }

    #[test]
    fn splitter_resizes_by_drag_keyboard_and_double_click() {
        let _guard = init_headless();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1200, 800));
        ui.set_feed_width(260.0);
        ui.set_list_width(400.0);
        let saves = Rc::new(Cell::new(0));
        ui.on_save_pane_widths({
            let saves = saves.clone();
            move |_, _| saves.set(saves.get() + 1)
        });
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        let _ = ui.window().take_snapshot();

        let pos = |x: f32| slint::LogicalPosition::new(x, 400.0);
        let pointer = |event| {
            ui.window().dispatch_event(event);
            slint::platform::update_timers_and_animations();
        };
        let left = slint::platform::PointerEventButton::Left;
        let press = |x: f32| {
            pointer(slint::platform::WindowEvent::PointerPressed {
                position: pos(x),
                button: left,
            })
        };
        let release = |x: f32| {
            pointer(slint::platform::WindowEvent::PointerReleased {
                position: pos(x),
                button: left,
            })
        };
        let move_to =
            |x: f32| pointer(slint::platform::WindowEvent::PointerMoved { position: pos(x) });

        // Drag the feed divider 40px right, then far left to hit the minimum.
        press(263.0);
        move_to(303.0);
        assert_eq!(ui.get_feed_width(), 300.0);
        move_to(20.0);
        assert_eq!(ui.get_feed_width(), 160.0);
        release(20.0);
        assert_eq!(saves.get(), 1);

        // Double-click restores the default width.
        slint::platform::update_timers_and_animations();
        press(163.0);
        release(163.0);
        press(163.0);
        release(163.0);
        assert_eq!(ui.get_feed_width(), 260.0);

        // Tab from the window's root reaches the feed divider first; arrows resize it.
        let saved = saves.get();
        let key = |text: slint::SharedString, pressed: bool| {
            ui.window().dispatch_event(if pressed {
                slint::platform::WindowEvent::KeyPressed { text }
            } else {
                slint::platform::WindowEvent::KeyReleased { text }
            });
            slint::platform::update_timers_and_animations();
        };
        let right: slint::SharedString = slint::platform::Key::RightArrow.into();
        let mut reached = false;
        for _ in 0..12 {
            key(slint::platform::Key::Tab.into(), true);
            key(slint::platform::Key::Tab.into(), false);
            let before = ui.get_feed_width() + ui.get_list_width();
            key(right.clone(), true);
            key(right.clone(), false);
            if ui.get_feed_width() + ui.get_list_width() != before {
                reached = true;
                break;
            }
        }
        assert!(reached, "Tab should reach a pane divider");
        assert_eq!(ui.get_feed_width() + ui.get_list_width(), 676.0);
        assert_eq!(saves.get(), saved + 1);
    }

    #[test]
    fn filter_chips_are_reachable_with_tab() {
        let _guard = init_headless();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1200, 800));
        let chosen = Rc::new(RefCell::new(Vec::new()));
        ui.on_set_article_filter({
            let chosen = chosen.clone();
            move |filter| chosen.borrow_mut().push(filter)
        });
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();

        let key = |key: slint::platform::Key| {
            let text: slint::SharedString = key.into();
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
            slint::platform::update_timers_and_animations();
        };
        let unfocused = ui.window().take_snapshot().unwrap();
        for _ in 0..12 {
            key(slint::platform::Key::Tab);
            key(slint::platform::Key::Return);
            if chosen.borrow().len() == 3 {
                break;
            }
        }
        assert_eq!(
            *chosen.borrow(),
            [
                ArticleFilter::All,
                ArticleFilter::Unread,
                ArticleFilter::Read
            ]
        );
        // The focused chip shows a ring.
        let focused = ui.window().take_snapshot().unwrap();
        assert_ne!(unfocused.as_bytes(), focused.as_bytes());
    }

    fn test_item(
        id: &str,
        timestamp_usec: i64,
        title: &str,
        html: &str,
    ) -> nieuwser_core::models::Item {
        nieuwser_core::models::Item {
            id: id.into(),
            title: title.into(),
            timestamp_usec: Some(timestamp_usec),
            content: Some(nieuwser_core::models::Content {
                content: html.into(),
            }),
            origin: Some(nieuwser_core::models::Origin {
                stream_id: "feed/1".into(),
                title: Some("Feed".into()),
                html_url: None,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn control_plus_minus_and_zero_zoom_the_article() {
        let _guard = init_headless();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1200, 800));
        let blocks: Vec<ReaderBlock> = (0..60)
            .map(|index| {
                let text = StyledText::from_plain_text(&format!(
                    "Paragraph {index}: Lorem ipsum dolor sit amet, consectetur adipiscing elit."
                ));
                ReaderBlock {
                    kind: ReaderKind::P,
                    label: "".into(),
                    text: text.clone(),
                    chunks: ModelRc::new(VecModel::from(vec![text])),
                    indent: 0,
                    source: "".into(),
                    image: slint::Image::default(),
                    has_image: false,
                }
            })
            .collect();
        let rows = make_reader_rows("An article", "Example feed", blocks);
        ui.set_reader_blocks(ModelRc::new(VecModel::from(rows)));
        ui.on_set_reader_zoom({
            let ui = ui.as_weak();
            move |zoom| ui.unwrap().set_reader_zoom(zoom)
        });
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        let _ = ui.window().take_snapshot();

        let press = |text: slint::SharedString| {
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
            slint::platform::update_timers_and_animations();
            let _ = ui.window().take_snapshot();
        };
        let end_of_article = || {
            ui.invoke_scroll_reader(-1_000_000.0);
            let _ = ui.window().take_snapshot();
            ui.get_reader_content_y()
        };
        let normal_end = end_of_article();

        let control: slint::SharedString = slint::platform::Key::Control.into();
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: control.clone(),
            });
        press("+".into());
        press("=".into());
        assert!((ui.get_reader_zoom() - 1.2).abs() < 0.001);
        let zoomed_end = end_of_article();
        assert!(
            zoomed_end < normal_end,
            "larger text makes a longer article"
        );

        // Zooming out from the end must not leave the reader scrolled past its content.
        press("0".into());
        assert_eq!(ui.get_reader_zoom(), 1.0);
        assert!(ui.get_reader_content_y() >= normal_end - 1.0);

        for _ in 0..10 {
            press("-".into());
        }
        assert_eq!(ui.get_reader_zoom(), 0.5, "zoom stops at its lower bound");
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::KeyReleased { text: control });

        // Without Control the same keys leave the zoom alone.
        press("+".into());
        assert_eq!(ui.get_reader_zoom(), 0.5);
    }

    // Drives the real callback end to end: a bogus program must surface an error status and
    // must not mark the article read.
    #[test]
    fn undo_toast_shows_for_bulk_changes_and_undoes_on_click() {
        let _guard = init_headless();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1200, 800));
        let undone = Rc::new(Cell::new(0));
        ui.on_undo({
            let undone = undone.clone();
            move || undone.set(undone.get() + 1)
        });
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        let plain = ui.window().take_snapshot().unwrap();

        // One change in the wide layout is announced by the status line alone.
        ui.set_undo_toast_count(1);
        ui.set_undo_toast("Marked 1 article(s) read".into());
        let single = ui.window().take_snapshot().unwrap();
        assert_eq!(plain.as_bytes(), single.as_bytes());

        ui.set_undo_toast_count(3);
        ui.set_undo_toast("Marked 3 article(s) read".into());
        let bulk = ui.window().take_snapshot().unwrap();
        assert_ne!(plain.as_bytes(), bulk.as_bytes());

        // The Undo button sits at the right end of the centered toast.
        let click = |x: f32| {
            let position = slint::LogicalPosition::new(x, 724.0);
            let button = slint::platform::PointerEventButton::Left;
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerPressed { position, button });
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerReleased { position, button });
            slint::platform::update_timers_and_animations();
        };
        let mut x = 600.0;
        while undone.get() == 0 && x < 900.0 {
            click(x);
            x += 10.0;
        }
        assert_eq!(undone.get(), 1);
        assert_eq!(ui.get_undo_toast(), "");
        let after = ui.window().take_snapshot().unwrap();
        assert_eq!(plain.as_bytes(), after.as_bytes());
    }

    #[test]
    fn open_with_command_reports_failures_and_leaves_the_article_unread() {
        let _guard = init_headless();
        let ui = MainWindow::new().unwrap();
        ui.set_open_with_command("nieuwser-missing-program-test {}".into());
        let store = Arc::new(Store::open_in_memory().unwrap());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut item = nieuwser_core::store::ItemSummary {
            id: "a".into(),
            feed_id: "feed/1".into(),
            feed_title: "Feed".into(),
            title: "Article".into(),
            author: None,
            published: 1_700_000_000,
            href: None,
            read: false,
            starred: false,
            timestamp_usec: 1_700_000_000_000_000,
        };
        item.href = Some("https://example.com/v".into());
        let state = Arc::new(Mutex::new(UiState {
            streams: vec![Stream::All],
            expanded_folders: HashSet::new(),
            items: vec![item],
            loaded: 1,
            selected: HashSet::from(["a".to_string()]),
            anchor: None,
            view: None,
            handle: runtime.handle().clone(),
            push_generation: 0,
            pending_icons: HashSet::new(),
            pending_media: HashSet::new(),
            undo: VecDeque::new(),
        }));

        open_selected_with_command(&ui, &store, &state, true);

        let status = ui.get_status().to_string();
        assert!(
            status.starts_with("Could not run nieuwser-missing-program-test:"),
            "unexpected status: {status}"
        );
        assert!(!state.lock().unwrap().items[0].read);
    }

    #[test]
    fn pulling_the_article_list_down_from_its_top_refreshes() {
        let _guard = init_headless();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1200, 800));
        ui.set_articles(ModelRc::new(VecModel::from(list_rows(100))));
        let refreshes = Rc::new(Cell::new(0));
        ui.on_refresh({
            let refreshes = refreshes.clone();
            move || refreshes.set(refreshes.get() + 1)
        });
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        let _ = ui.window().take_snapshot();

        let drag = |from: f32, to: f32| {
            let pos = |y: f32| slint::LogicalPosition::new(460.0, y);
            let button = slint::platform::PointerEventButton::Left;
            let pointer = |event| {
                ui.window().dispatch_event(event);
                slint::platform::update_timers_and_animations();
            };
            pointer(slint::platform::WindowEvent::PointerPressed {
                position: pos(from),
                button,
            });
            for step in 1..=10 {
                let y = from + (to - from) * step as f32 / 10.0;
                pointer(slint::platform::WindowEvent::PointerMoved { position: pos(y) });
            }
            pointer(slint::platform::WindowEvent::PointerReleased {
                position: pos(to),
                button,
            });
        };

        // Too short a pull does nothing.
        drag(200.0, 260.0);
        assert_eq!(refreshes.get(), 0);
        drag(200.0, 400.0);
        assert_eq!(refreshes.get(), 1);
        assert_eq!(ui.get_article_content_y(), 0.0);

        // Away from the top the same drag belongs to the list.
        ui.set_article_content_y(-600.0);
        slint::platform::update_timers_and_animations();
        drag(200.0, 400.0);
        assert_eq!(refreshes.get(), 1);

        // Nor does a pull refresh while a sync is already running.
        ui.set_article_content_y(0.0);
        ui.set_syncing(true);
        slint::platform::update_timers_and_animations();
        drag(200.0, 400.0);
        assert_eq!(refreshes.get(), 1);
    }

    #[test]
    fn refresh_keeps_reader_position_and_read_items() {
        let _guard = init_headless();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1000, 800));
        ui.set_article_filter(ArticleFilter::Unread);

        let store = Arc::new(Store::open_in_memory().unwrap());
        store
            .reconcile_feeds(
                &[nieuwser_core::models::Subscription {
                    id: "feed/1".into(),
                    title: "Feed".into(),
                    ..Default::default()
                }],
                &[],
            )
            .unwrap();
        let long = (0..300)
            .map(|index| format!("<p>Paragraph {index}: Lorem ipsum dolor sit amet.</p>"))
            .collect::<String>();
        store
            .upsert_items(&[
                test_item("a", 2_000_000, "Article a", &long),
                test_item("b", 1_000_000, "Article b", "<p>Short.</p>"),
            ])
            .unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let state = Arc::new(Mutex::new(UiState {
            streams: vec![Stream::All],
            expanded_folders: HashSet::new(),
            items: Vec::new(),
            loaded: 0,
            selected: HashSet::new(),
            anchor: None,
            view: None,
            handle: runtime.handle().clone(),
            push_generation: 0,
            pending_icons: HashSet::new(),
            pending_media: HashSet::new(),
            undo: VecDeque::new(),
        }));
        load_stream(&ui, &store, &state, 0).unwrap();
        ui.set_article_index(0);
        select_article(&ui, &store, &state, 0, false, false).unwrap();
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        let _ = ui.window().take_snapshot();

        ui.invoke_scroll_reader(-300.0);
        slint::platform::update_timers_and_animations();
        let _ = ui.window().take_snapshot();
        let reader_y = ui.get_reader_content_y();
        assert!(
            reader_y < 0.0,
            "reader should scroll before refresh; content-y was {reader_y}"
        );

        store.set_read(&["a".to_string()], true).unwrap();
        store
            .upsert_items(&[test_item("c", 3_000_000, "Article c", "<p>New.</p>")])
            .unwrap();
        refresh_list_preserving_view(&ui, &store, &state, 0).unwrap();
        slint::platform::update_timers_and_animations();

        assert_eq!(ui.get_reader_title().as_str(), "Article a");
        assert!(
            (ui.get_reader_content_y() - reader_y).abs() < 0.01,
            "refresh moved the reader from {reader_y} to {}",
            ui.get_reader_content_y()
        );
        let state = state.lock().unwrap();
        let ids: Vec<&str> = state.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["c", "a", "b"]);
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;
    use nieuwser_core::store::ItemSummary;

    fn summary(id: &str) -> ItemSummary {
        ItemSummary {
            id: id.into(),
            feed_id: "feed/1".into(),
            feed_title: "Feed".into(),
            title: format!("Article {id}"),
            author: None,
            published: 1_700_000_000,
            href: None,
            read: false,
            starred: false,
            timestamp_usec: 1_700_000_000_000_000,
        }
    }

    #[test]
    fn selects_every_loaded_item_in_the_current_view() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let state = Arc::new(Mutex::new(UiState {
            streams: Vec::new(),
            expanded_folders: HashSet::new(),
            items: vec![summary("a"), summary("b"), summary("c")],
            loaded: 0,
            selected: HashSet::from(["old".to_string()]),
            anchor: None,
            view: None,
            handle: runtime.handle().clone(),
            push_generation: 0,
            pending_icons: HashSet::new(),
            pending_media: HashSet::new(),
            undo: VecDeque::new(),
        }));

        assert_eq!(select_all_in_view(&state), 3);
        let state = state.lock().unwrap();
        assert_eq!(
            state.selected,
            HashSet::from(["a".to_string(), "b".to_string(), "c".to_string()])
        );
        assert_eq!(state.anchor.as_deref(), Some("a"));
    }

    #[test]
    fn shift_arrows_extend_the_selection_from_its_anchor() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let state = Arc::new(Mutex::new(UiState {
            streams: Vec::new(),
            expanded_folders: HashSet::new(),
            items: vec![summary("a"), summary("b"), summary("c"), summary("d")],
            loaded: 0,
            selected: HashSet::from(["b".to_string()]),
            anchor: Some("b".to_string()),
            view: None,
            handle: runtime.handle().clone(),
            push_generation: 0,
            pending_icons: HashSet::new(),
            pending_media: HashSet::new(),
            undo: VecDeque::new(),
        }));

        assert_eq!(shift_select_in_view(&state, 1, 1), Some(2));
        assert_eq!(
            state.lock().unwrap().selected,
            HashSet::from(["b".to_string(), "c".to_string()])
        );
        assert_eq!(shift_select_in_view(&state, 2, 1), Some(3));
        assert_eq!(
            state.lock().unwrap().selected,
            HashSet::from(["b".to_string(), "c".to_string(), "d".to_string()])
        );
        assert_eq!(shift_select_in_view(&state, 3, -1), Some(2));
        assert_eq!(
            state.lock().unwrap().selected,
            HashSet::from(["b".to_string(), "c".to_string()])
        );
    }

    #[test]
    fn shift_arrows_start_at_the_edge_when_no_row_is_active() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let state = Arc::new(Mutex::new(UiState {
            streams: Vec::new(),
            expanded_folders: HashSet::new(),
            items: vec![summary("a"), summary("b")],
            loaded: 0,
            selected: HashSet::new(),
            anchor: None,
            view: None,
            handle: runtime.handle().clone(),
            push_generation: 0,
            pending_icons: HashSet::new(),
            pending_media: HashSet::new(),
            undo: VecDeque::new(),
        }));

        assert_eq!(shift_select_in_view(&state, -1, 1), Some(0));
        assert_eq!(
            state.lock().unwrap().selected,
            HashSet::from(["a".to_string()])
        );
        assert_eq!(shift_select_in_view(&state, 0, -1), Some(0));
        assert_eq!(shift_select_in_view(&state, 1, 1), Some(1));
    }

    #[test]
    fn toggle_actions_fall_back_to_the_first_selected_item() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let state = Arc::new(Mutex::new(UiState {
            streams: Vec::new(),
            expanded_folders: HashSet::new(),
            items: vec![summary("a"), summary("b")],
            loaded: 0,
            selected: HashSet::from(["b".to_string()]),
            anchor: Some("b".to_string()),
            view: None,
            handle: runtime.handle().clone(),
            push_generation: 0,
            pending_icons: HashSet::new(),
            pending_media: HashSet::new(),
            undo: VecDeque::new(),
        }));

        assert_eq!(selected_item_or_first(&state, -1).unwrap().id, "b");
        assert_eq!(selected_item_or_first(&state, 1).unwrap().id, "b");
    }

    #[test]
    fn refresh_merges_new_rows_with_retained_ones() {
        let mut fetched = vec![summary("new"), summary("kept")];
        fetched[0].timestamp_usec = 30;
        fetched[1].timestamp_usec = 20;
        let mut retained = vec![summary("read"), summary("kept")];
        retained[0].timestamp_usec = 10;
        retained[0].read = true;
        retained[1].timestamp_usec = 20;
        retained[1].read = true;

        let merged = merge_refreshed_items(fetched, retained);
        let ids: Vec<&str> = merged.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["new", "kept", "read"]);
        assert!(!merged[1].read);
    }

    #[test]
    fn refresh_merge_orders_equal_timestamps_by_id() {
        let mut a = summary("aaa");
        a.timestamp_usec = 20;
        let mut b = summary("bbb");
        b.timestamp_usec = 20;
        let mut c = summary("ccc");
        c.timestamp_usec = 30;

        let merged = merge_refreshed_items(vec![a], vec![c, b]);
        let ids: Vec<&str> = merged.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["ccc", "bbb", "aaa"]);
    }
}

#[cfg(test)]
mod undo_tests {
    use super::*;
    use nieuwser_core::models::{Item, Subscription};
    use nieuwser_core::store::ItemSummary;

    fn summary(id: &str, read: bool, starred: bool) -> ItemSummary {
        ItemSummary {
            id: id.into(),
            feed_id: "feed/1".into(),
            feed_title: "Feed".into(),
            title: format!("Article {id}"),
            author: None,
            published: 1_700_000_000,
            href: None,
            read,
            starred,
            timestamp_usec: 1_700_000_000_000_000,
        }
    }

    fn state_with(items: Vec<ItemSummary>) -> Arc<Mutex<UiState>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        Arc::new(Mutex::new(UiState {
            streams: Vec::new(),
            expanded_folders: HashSet::new(),
            items,
            loaded: 0,
            selected: HashSet::new(),
            anchor: None,
            view: None,
            handle: runtime.handle().clone(),
            push_generation: 0,
            pending_icons: HashSet::new(),
            pending_media: HashSet::new(),
            undo: VecDeque::new(),
        }))
    }

    #[test]
    fn snapshots_only_items_whose_state_changes() {
        let state = state_with(vec![summary("a", false, false), summary("b", true, true)]);
        let ids = vec!["a".to_string(), "b".to_string(), "missing".to_string()];

        for flag in [Flag::Read, Flag::Starred] {
            let changes = flag_changes(&state, &ids, flag, true);
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0].id, "a");
            assert!(!changes[0].was);
            assert!(flag_changes(&state, &["b".to_string()], flag, true).is_empty());
        }
    }

    #[test]
    fn undo_history_keeps_a_bounded_tail() {
        let state = state_with(Vec::new());
        for index in 0..UNDO_LIMIT + 5 {
            record_undo(
                &state,
                UndoAction {
                    flag: Flag::Read,
                    changes: vec![Change {
                        id: index.to_string(),
                        was: false,
                    }],
                },
            );
        }
        let state = state.lock().unwrap();
        assert_eq!(state.undo.len(), UNDO_LIMIT);
        assert_eq!(state.undo.front().unwrap().changes[0].id, "5");
    }

    #[test]
    fn setting_stars_updates_the_store_and_visible_state() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        store
            .reconcile_feeds(
                &[Subscription {
                    id: "feed/1".into(),
                    title: "Feed".into(),
                    ..Default::default()
                }],
                &[],
            )
            .unwrap();
        store
            .upsert_items(&[Item {
                id: "a".into(),
                timestamp_usec: Some(1_000_000),
                content: Some(nieuwser_core::models::Content {
                    content: "<p>Body</p>".into(),
                }),
                origin: Some(nieuwser_core::models::Origin {
                    stream_id: "feed/1".into(),
                    title: Some("Feed".into()),
                    html_url: None,
                }),
                ..Default::default()
            }])
            .unwrap();
        let state = state_with(vec![summary("a", false, false)]);

        let changed = write_flag(&store, &state, Flag::Starred, &["a".to_string()], true).unwrap();
        assert_eq!(changed.len(), 1);
        assert!(!changed[0].starred);
        assert!(store.item("a").unwrap().unwrap().starred);
        assert!(state.lock().unwrap().items[0].starred);

        write_flag(&store, &state, Flag::Starred, &["a".to_string()], false).unwrap();
        assert!(!store.item("a").unwrap().unwrap().starred);
        assert!(!state.lock().unwrap().items[0].starred);
    }
}

#[cfg(test)]
mod sidebar_tests {
    use super::*;

    fn feed(
        id: &str,
        title: &str,
        folder_id: Option<&str>,
        folder_name: Option<&str>,
    ) -> nieuwser_core::store::FeedRow {
        nieuwser_core::store::FeedRow {
            id: id.into(),
            title: title.into(),
            folder_id: folder_id.map(Into::into),
            folder_name: folder_name.map(Into::into),
            unread_count: 0,
            icon_url: None,
            html_url: None,
        }
    }

    #[test]
    fn groups_matching_feeds_under_folders_and_hides_empty_ones() {
        let feeds = vec![
            feed("feed/1", "One", Some("user/-/label/News"), Some("News")),
            feed("feed/2", "Two", Some("user/-/label/News"), Some("News")),
            feed("feed/3", "Three", None, None),
            feed("feed/4", "Four", Some("user/-/label/Tech"), Some("Tech")),
        ];
        let counts = HashMap::from([
            ("feed/1".to_string(), 2),
            ("feed/2".to_string(), 0),
            ("feed/3".to_string(), 1),
            ("feed/4".to_string(), 0),
        ]);

        let (rows, streams) = build_sidebar(feeds, &counts, &Stream::All, &HashSet::new(), 3, 1);

        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["all", "starred", "user/-/label/News", "feed/1", "feed/3"]
        );
        assert_eq!(
            streams,
            vec![
                Stream::All,
                Stream::Starred,
                Stream::Folder("user/-/label/News".into()),
                Stream::Feed("feed/1".into()),
                Stream::Feed("feed/3".into()),
            ]
        );

        assert_eq!(rows[0].count, 3);
        assert_eq!(rows[1].count, 1);
        assert_eq!(rows[2].kind, FeedKind::Folder);
        assert_eq!(rows[2].count, 2);
        assert_eq!(rows[2].indent, 0);
        assert!(rows[2].collapsed);
        assert_eq!(rows[3].kind, FeedKind::Feed);
        assert_eq!(rows[3].indent, 1);
        assert!(!rows[3].shown);
        assert_eq!(rows[4].indent, 0);
    }

    #[test]
    fn expanded_folders_reveal_children() {
        let feeds = vec![
            feed("feed/1", "One", Some("user/-/label/News"), Some("News")),
            feed("feed/3", "Three", None, None),
        ];
        let counts = HashMap::from([("feed/1".to_string(), 2), ("feed/3".to_string(), 1)]);
        let expanded = HashSet::from(["user/-/label/News".to_string()]);

        let (rows, streams) = build_sidebar(feeds, &counts, &Stream::All, &expanded, 3, 0);

        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["all", "starred", "user/-/label/News", "feed/1", "feed/3"]
        );
        assert_eq!(
            streams,
            vec![
                Stream::All,
                Stream::Starred,
                Stream::Folder("user/-/label/News".into()),
                Stream::Feed("feed/1".into()),
                Stream::Feed("feed/3".into()),
            ]
        );
        assert_eq!(rows[2].count, 2);
        assert!(!rows[2].collapsed);
        assert!(rows[3].shown);
        assert!(rows[4].shown);
    }

    #[test]
    fn keeps_the_selected_empty_folder_without_name_visible() {
        let feeds = vec![feed("feed/3", "Three", None, None)];
        let counts = HashMap::from([("feed/3".to_string(), 0)]);
        let folder = Stream::Folder("user/-/label/Fresh".into());

        let (rows, streams) = build_sidebar(feeds, &counts, &folder, &HashSet::new(), 0, 0);

        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["all", "starred", "user/-/label/Fresh"]);
        assert_eq!(rows[2].title, "Fresh");
        assert_eq!(rows[2].count, 0);
        assert!(streams.contains(&folder));
    }

    #[test]
    fn hides_empty_counts_when_nothing_is_selected() {
        let feeds = vec![feed("feed/1", "One", None, None)];
        let counts = HashMap::from([("feed/1".to_string(), 0)]);

        let (rows, streams) = build_sidebar(feeds, &counts, &Stream::All, &HashSet::new(), 0, 0);

        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["all", "starred"]);
        assert_eq!(streams, vec![Stream::All, Stream::Starred]);
    }

    #[test]
    fn keeps_the_selected_empty_feed_and_folder_visible() {
        let feeds = vec![
            feed("feed/1", "One", Some("user/-/label/News"), Some("News")),
            feed("feed/2", "Two", Some("user/-/label/Tech"), Some("Tech")),
            feed("feed/3", "Three", None, None),
        ];
        let counts = HashMap::from([
            ("feed/1".to_string(), 0),
            ("feed/2".to_string(), 0),
            ("feed/3".to_string(), 1),
        ]);

        let (rows, streams) = build_sidebar(
            feeds.clone(),
            &counts,
            &Stream::Feed("feed/1".into()),
            &HashSet::new(),
            1,
            0,
        );
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["all", "starred", "user/-/label/News", "feed/1", "feed/3"]
        );
        assert!(streams.contains(&Stream::Feed("feed/1".into())));

        let (rows, streams) = build_sidebar(
            feeds,
            &counts,
            &Stream::Folder("user/-/label/Tech".into()),
            &HashSet::new(),
            1,
            0,
        );
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["all", "starred", "user/-/label/Tech", "feed/3"]);
        assert!(streams.contains(&Stream::Folder("user/-/label/Tech".into())));
        assert_eq!(rows[2].count, 0);
    }

    #[test]
    fn shortens_long_titles_from_the_middle() {
        assert_eq!(shorten_title("Hacker News", 20), "Hacker News");
        let shortened = shorten_title("The Very Long Feed Name Substack", 24);
        assert_eq!(shortened.chars().count(), 24);
        assert!(shortened.starts_with("The Very Long"));
        assert!(shortened.ends_with("Substack"));
        assert!(shortened.contains('…'));
    }
}

#[cfg(test)]
mod sync_label_tests {
    use super::*;

    #[test]
    fn formats_sync_age() {
        let now = 1_000_000;
        assert_eq!(sync_age_at(now, now), "just now");
        assert_eq!(sync_age_at(now - 59, now), "just now");
        assert_eq!(sync_age_at(now - 60, now), "1m ago");
        assert_eq!(sync_age_at(now - 3_600, now), "1h ago");
        assert_eq!(sync_age_at(now - 86_400, now), "1d ago");
    }

    #[test]
    fn formats_absolute_dates_in_utc() {
        assert_eq!(absolute_date(0), None);
        assert_eq!(absolute_date(-1), None);
        // 1970-01-01 and the last second of the day.
        assert_eq!(absolute_date(1).as_deref(), Some("1 Jan 1970"));
        assert_eq!(absolute_date(86_399).as_deref(), Some("1 Jan 1970"));
        assert_eq!(absolute_date(86_400).as_deref(), Some("2 Jan 1970"));
        // Leap day, then the day after.
        assert_eq!(absolute_date(1_709_164_800).as_deref(), Some("29 Feb 2024"));
        assert_eq!(absolute_date(1_709_251_200).as_deref(), Some("1 Mar 2024"));
        // Year boundary.
        assert_eq!(absolute_date(1_735_689_599).as_deref(), Some("31 Dec 2024"));
        assert_eq!(absolute_date(1_735_689_600).as_deref(), Some("1 Jan 2025"));
    }

    #[test]
    fn splits_the_open_with_command() {
        let url = "https://example.com/a?b=c";
        assert_eq!(
            split_command("mpv --force-window=yes {}", url),
            Some(vec!["mpv".into(), "--force-window=yes".into(), url.into()])
        );
        // No placeholder: the URL is appended.
        assert_eq!(
            split_command("mpv", url),
            Some(vec!["mpv".into(), url.into()])
        );
        // Shell-style quoting is honoured, and nothing is executed.
        assert_eq!(
            split_command("player --title='a b' --flag=\"x y\" {}", url),
            Some(vec![
                "player".into(),
                "--title=a b".into(),
                "--flag=x y".into(),
                url.into()
            ])
        );
        // Every placeholder is replaced.
        assert_eq!(
            split_command("f {} {}", url),
            Some(vec!["f".into(), url.into(), url.into()])
        );
        // Unusable templates.
        assert_eq!(split_command("", url), None);
        assert_eq!(split_command("   ", url), None);
        assert_eq!(split_command("mpv 'unterminated", url), None);
    }

    #[test]
    fn launch_command_reports_a_missing_program() {
        // `spawn` only fails when the program itself is missing, which is the error we surface.
        let error = launch_command(&["nieuwser-missing-program-test".into(), "x".into()])
            .expect_err("the program does not exist");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(launch_command(&[]).is_err());
    }

    #[test]
    fn names_the_open_with_program() {
        assert_eq!(
            command_program("mpv --force-window=yes {}").as_deref(),
            Some("mpv")
        );
        assert_eq!(command_program("/usr/bin/mpv {}").as_deref(), Some("mpv"));
        assert_eq!(command_program("  "), None);
    }

    #[test]
    fn reader_meta_lists_feed_author_and_date() {
        assert_eq!(
            item_meta("Feed", Some("Jane Doe"), 1_709_164_800),
            "Feed · Jane Doe · 29 Feb 2024"
        );
        // Blank authors and unknown dates are skipped rather than leaving empty separators.
        assert_eq!(
            item_meta("Feed", Some("  "), 1_709_164_800),
            "Feed · 29 Feb 2024"
        );
        assert_eq!(item_meta("Feed", None, 0), "Feed");
        assert_eq!(item_meta("Feed", Some("Jane Doe"), 0), "Feed · Jane Doe");
    }
}
