//! Provider dropdown, per-provider ingest pickers, sign-in buttons, and URL watch.
//!
//! `url` stays the single source of truth; everything here only writes `url`.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use irl_core::UrlRecheck;
use irl_core::consts::PROVIDER_WATCH_POLL_MS;
use irl_provider::{
    ApiError, Catalog, Hooks, Ingest, Level, PickDecision, PickInput, ProviderView,
};
use obs::{
    CallData, ClickAction, Data, MediaState, ModifiedAction, OwnedData, OwnedSource, Properties,
    PropertiesRef, SourceHandle, TextType,
};
use parking_lot::Mutex;

use crate::module_text;
use crate::source::{IrlSource, enum_irl_sources};

const KEY_PROVIDER: &CStr = c"provider";
const KEY_PROVIDER_URL: &CStr = c"provider_url";
const KEY_URL: &CStr = crate::config::keys::URL;
const VALUE_CUSTOM: &str = "custom";

const PREFIX_INGEST: &str = "provider_ingest";
const PREFIX_RESOLVED_ID: &str = "provider_resolved_id";
const PREFIX_RESOLVED_URL: &str = "provider_resolved_url";
const PREFIX_SIGN_IN: &str = "provider_sign_in";
const PREFIX_SIGN_OUT: &str = "provider_sign_out";
const PREFIX_STATUS: &str = "provider_status";

const CATALOG_FILE: &CStr = c"providers.json";

static CUSTOM_URL: Mutex<String> = Mutex::new(String::new());
static CATALOG: OnceLock<Catalog> = OnceLock::new();
static URL_WATCH: Mutex<Option<UrlWatch>> = Mutex::new(None);

fn catalog() -> &'static Catalog {
    CATALOG.get_or_init(load_catalog)
}

fn load_catalog() -> Catalog {
    let Some(path) = obs::module::data_file(CATALOG_FILE) else {
        irl_warn!(
            "{} is missing from the plugin data directory; the Provider dropdown offers Manual URL only",
            CATALOG_FILE.to_string_lossy()
        );
        return Catalog::new(Vec::new(), false);
    };
    let loaded = std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|json| Catalog::parse(&json).map_err(|e| e.to_string()));
    match loaded {
        Ok(catalog) => {
            irl_info!(
                "Provider list loaded from {}: {} provider(s), custom provider {}",
                path.display(),
                catalog.providers().len(),
                if catalog.allow_custom() { "on" } else { "off" }
            );
            catalog
        }
        Err(e) => {
            irl_warn!(
                "Ignoring {}: {e}. The Provider dropdown offers Manual URL only",
                path.display()
            );
            Catalog::new(Vec::new(), false)
        }
    }
}

pub fn init() {
    catalog();
    irl_provider::init(Hooks {
        state_dir: obs::module::config_path(c"providers"),
        plugin_version: crate::PLUGIN_VERSION,
        log,
        wake_dialogs,
    });
    start_url_watch();
}

pub fn shutdown() {
    let Some(watch) = URL_WATCH.lock().take() else {
        return;
    };
    watch.stopping.store(true, Relaxed);
    let _ = watch.tx.send(WatchMsg::Stop);
    let _ = watch.thread.join();
}

fn log(level: Level, msg: &str) {
    match level {
        Level::Info => irl_info!("{msg}"),
        Level::Warning => irl_warn!("{msg}"),
    }
}

fn wake_dialogs() {
    for source in &enum_irl_sources() {
        source.handle().update_properties();
    }
}

// ── Background URL watch ──────────────────────────────────────

struct UrlWatch {
    stopping: Arc<AtomicBool>,
    tx: Sender<WatchMsg>,
    thread: JoinHandle<()>,
}

enum WatchMsg {
    Resolve(Pick),
    Stop,
}

#[derive(PartialEq, Eq)]
struct Pick {
    source_name: CString,
    slot: Slot,
    base_url: String,
    ingest_id: String,
    url: String,
    frames: i64,
}

fn start_url_watch() {
    let (tx, rx) = mpsc::channel();
    let stopping = Arc::new(AtomicBool::new(false));
    let thread_tx = tx.clone();
    let thread_stop = Arc::clone(&stopping);
    let spawned = std::thread::Builder::new()
        .name("irl-provider-watch".into())
        .spawn(move || {
            obs::panic::guard_unit("provider URL watch", || {
                let poll = Duration::from_millis(PROVIDER_WATCH_POLL_MS);
                let mut watched = HashMap::new();
                loop {
                    match rx.recv_timeout(poll) {
                        Err(RecvTimeoutError::Timeout) => scan_sources(&mut watched, &thread_tx),
                        Ok(WatchMsg::Resolve(pick)) if !thread_stop.load(Relaxed) => {
                            resolve_again(pick, &mut watched, &thread_stop);
                        }
                        Ok(WatchMsg::Resolve(_)) => {}
                        Ok(WatchMsg::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            });
        });
    match spawned {
        Ok(thread) => {
            *URL_WATCH.lock() = Some(UrlWatch {
                stopping,
                tx,
                thread,
            });
        }
        Err(e) => irl_warn!("Could not start the provider URL watch: {e}"),
    }
}

fn should_be_receiving(source: SourceHandle) -> bool {
    !matches!(source.media_state(), MediaState::Stopped | MediaState::None)
}

fn decoded_frames(source: SourceHandle) -> i64 {
    let mut stats = CallData::new();
    if !source.proc_handler().call(c"get_stats", &mut stats) {
        return 0;
    }
    stats.get_i64(c"total_audio_frames").unwrap_or(0)
        + stats.get_i64(c"total_video_frames").unwrap_or(0)
}

fn scan_sources(watched: &mut HashMap<CString, UrlRecheck>, tx: &Sender<WatchMsg>) {
    let now_ms = obs::time::gettime_ns() / 1_000_000;
    let mut still_watched = HashMap::new();
    for source in &enum_irl_sources() {
        let source = source.handle();
        if !should_be_receiving(source) {
            continue;
        }
        let Ok(name) = CString::new(source.name()) else {
            continue;
        };
        let mut recheck = watched.remove(&name).unwrap_or_default();
        if recheck.poll(now_ms, decoded_frames(source)) {
            let tx = tx.clone();
            let name = name.clone();
            obs::task::queue_ui(Box::new(move || {
                if let Some((_, pick)) = current_pick(&name) {
                    let _ = tx.send(WatchMsg::Resolve(pick));
                }
            }));
        }
        still_watched.insert(name, recheck);
    }
    *watched = still_watched;
}

fn current_pick(source_name: &CStr) -> Option<(OwnedSource, Pick)> {
    let source = obs::source::get_source_by_name(source_name)?;
    if !should_be_receiving(source.handle()) {
        return None;
    }
    let owned = source.handle().settings();
    let settings = owned.data();
    let selected = settings.get_str(KEY_PROVIDER)?;
    let slot = Slot::all().find(|slot| slot.value() == selected)?;
    let ingest_id = settings.get_str(&slot.key(PREFIX_RESOLVED_ID))?;
    let resolved = settings.get_str(&slot.key(PREFIX_RESOLVED_URL))?;
    let url = settings.get_str(KEY_URL)?;
    if resolved != url {
        return None;
    }
    let base_url = slot.base_url(Some(&settings))?;
    let pick = Pick {
        source_name: source_name.to_owned(),
        slot,
        base_url,
        ingest_id,
        url,
        frames: decoded_frames(source.handle()),
    };
    Some((source, pick))
}

fn resolve_again(pick: Pick, watched: &mut HashMap<CString, UrlRecheck>, stopping: &AtomicBool) {
    let fresh = match irl_provider::resolve_quick(&pick.base_url, &pick.ingest_id, stopping) {
        Ok(fresh) => fresh,
        Err(ApiError::Unauthorized | ApiError::Cancelled) => return,
        Err(e) => {
            irl_info!("Could not ask the provider for the stream's URL again: {e}");
            return;
        }
    };
    if fresh == pick.url {
        return;
    }
    let Ok(fresh) = CString::new(fresh) else {
        irl_warn!("The provider returned a URL with a NUL in it");
        return;
    };
    if let Some(recheck) = watched.get_mut(&pick.source_name) {
        recheck.url_changed();
    }
    obs::task::queue_ui(Box::new(move || write_fresh_url(&pick, &fresh)));
}

fn write_fresh_url(pick: &Pick, fresh: &CStr) {
    let Some((source, current)) = current_pick(&pick.source_name) else {
        return;
    };
    if current != *pick {
        return;
    }
    crate::log::log_input_url("The provider has a new URL for this stream", fresh);
    let changes = OwnedData::new();
    let data = changes.data();
    data.set_str(KEY_URL, fresh);
    data.set_str(&pick.slot.key(PREFIX_RESOLVED_URL), fresh);
    source.handle().update(&data);
}

// ── Properties UI ─────────────────────────────────────────────

pub fn defaults(settings: Data<'_>) {
    settings.set_default_str(KEY_PROVIDER, c"");
    settings.set_default_str(KEY_PROVIDER_URL, c"");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Listed(usize),
    Custom,
}

impl Slot {
    fn all() -> impl Iterator<Item = Self> {
        (0..catalog().providers().len())
            .map(Self::Listed)
            .chain(catalog().allow_custom().then_some(Self::Custom))
    }

    fn key(self, prefix: &str) -> CString {
        let key = match self {
            Self::Listed(i) => format!("{prefix}_{i}"),
            Self::Custom => format!("{prefix}_{VALUE_CUSTOM}"),
        };
        cstring(&key)
    }

    fn parse(name: &CStr, prefix: &str) -> Option<Self> {
        let rest = name
            .to_str()
            .ok()?
            .strip_prefix(prefix)?
            .strip_prefix('_')?;
        if rest == VALUE_CUSTOM {
            return catalog().allow_custom().then_some(Self::Custom);
        }
        let i: usize = rest.parse().ok()?;
        (i < catalog().providers().len()).then_some(Self::Listed(i))
    }

    fn value(self) -> &'static str {
        match self {
            Self::Listed(i) => &catalog().providers()[i].base_url,
            Self::Custom => VALUE_CUSTOM,
        }
    }

    fn base_url(self, settings: Option<&Data<'_>>) -> Option<String> {
        match self {
            Self::Listed(i) => Some(catalog().providers()[i].base_url.clone()),
            Self::Custom => {
                let typed = settings.map_or_else(
                    || CUSTOM_URL.lock().clone(),
                    |s| s.get_str(KEY_PROVIDER_URL).unwrap_or_default(),
                );
                irl_provider::normalize_base_url(&typed)
            }
        }
    }
}

fn cstring(s: &str) -> CString {
    CString::new(s).unwrap_or_else(|_| CString::new(s.replace('\0', "")).unwrap_or_default())
}

pub fn add_properties(props: &Properties, instance: Option<&IrlSource>) {
    let saved = instance.map(|i| i.handle().settings());
    let saved = saved.as_ref().map(OwnedData::data);

    let list = props.add_string_list(KEY_PROVIDER, module_text(c"Provider"));
    list.add_string_item(module_text(c"Provider.Manual"), c"");
    for (i, provider) in catalog().providers().iter().enumerate() {
        list.add_string_item(&cstring(&provider.name), &cstring(Slot::Listed(i).value()));
    }
    if catalog().allow_custom() {
        list.add_string_item(module_text(c"Provider.Custom"), &cstring(VALUE_CUSTOM));
    }
    list.on_modified::<ProviderChanged>();
    props.add_text(
        c"provider_help",
        module_text(c"ProviderHelp"),
        TextType::Info,
    );
    if catalog().allow_custom() {
        props
            .add_text(
                KEY_PROVIDER_URL,
                module_text(c"ProviderUrl"),
                TextType::Default,
            )
            .on_modified::<ProviderUrlEdited>();
    }

    for slot in Slot::all() {
        add_slot_properties(props, slot, saved.as_ref());
    }

    let selected = saved
        .and_then(|d| d.get_str(KEY_PROVIDER))
        .unwrap_or_default();
    apply_visibility(&props.view(), &selected);
}

fn add_slot_properties(props: &Properties, slot: Slot, saved: Option<&Data<'_>>) {
    let base_url = match slot {
        Slot::Custom if saved.is_some() => slot.base_url(saved),
        Slot::Custom | Slot::Listed(_) => slot.base_url(None),
    };
    let view = base_url
        .and_then(|u| irl_provider::provider_for(&u))
        .unwrap_or(ProviderView::SignedOut);

    match view {
        ProviderView::Unsupported { min_version } => {
            let text = module_text(c"Provider.TooOld")
                .to_string_lossy()
                .replace("%1", &min_version);
            props.add_text(&slot.key(PREFIX_STATUS), &cstring(&text), TextType::Info);
        }
        ProviderView::SignedOut => {
            props.add_button::<SignInClicked>(
                &slot.key(PREFIX_SIGN_IN),
                module_text(c"Ingest.SignIn"),
            );
        }
        ProviderView::SignedIn { ingests } => {
            let picker = props.add_string_list(&slot.key(PREFIX_INGEST), module_text(c"Ingest"));
            picker.add_string_item(module_text(c"Ingest.Pick"), c"");
            for ingest in &ingests {
                picker.add_string_item(&cstring(&label(ingest)), &cstring(&ingest.id));
            }
            picker.on_modified::<IngestPicked>();
            props.add_button::<SignInClicked>(
                &slot.key(PREFIX_SIGN_IN),
                module_text(c"Ingest.Refresh"),
            );
            props.add_button::<SignOutClicked>(
                &slot.key(PREFIX_SIGN_OUT),
                module_text(c"Ingest.SignOut"),
            );
        }
    }
}

fn label(ingest: &Ingest) -> String {
    let mut out = ingest.name.clone();
    if let Some(detail) = ingest.detail.as_deref().filter(|d| !d.trim().is_empty()) {
        let _ = write!(out, " · {detail}");
    }
    match (ingest.online, ingest.bitrate_kbps) {
        (Some(true), Some(kbps)) => {
            let live = module_text(c"Ingest.Live").to_string_lossy();
            let _ = write!(out, " · {live} {:.1} Mbps", kbps as f64 / 1000.0);
        }
        (Some(true), None) => {
            let _ = write!(out, " · {}", module_text(c"Ingest.Live").to_string_lossy());
        }
        (Some(false), _) => {
            let _ = write!(
                out,
                " · {}",
                module_text(c"Ingest.Offline").to_string_lossy()
            );
        }
        (None, _) => {}
    }
    out
}

fn apply_visibility(props: &PropertiesRef<'_>, selected: &str) {
    if let Some(url) = props.get(KEY_PROVIDER_URL) {
        url.set_visible(selected == VALUE_CUSTOM);
    }
    for slot in Slot::all() {
        let visible = slot.value() == selected;
        for prefix in [
            PREFIX_STATUS,
            PREFIX_INGEST,
            PREFIX_SIGN_IN,
            PREFIX_SIGN_OUT,
        ] {
            if let Some(property) = props.get(&slot.key(prefix)) {
                property.set_visible(visible);
            }
        }
    }
}

struct ProviderChanged;
impl ModifiedAction for ProviderChanged {
    fn modified(_: &CStr, props: &PropertiesRef<'_>, settings: &Data<'_>) -> bool {
        let selected = settings.get_str(KEY_PROVIDER).unwrap_or_default();
        apply_visibility(props, &selected);
        true
    }
}

struct ProviderUrlEdited;
impl ModifiedAction for ProviderUrlEdited {
    fn modified(_: &CStr, _: &PropertiesRef<'_>, settings: &Data<'_>) -> bool {
        *CUSTOM_URL.lock() = settings.get_str(KEY_PROVIDER_URL).unwrap_or_default();
        false
    }
}

struct IngestPicked;
impl ModifiedAction for IngestPicked {
    fn modified(name: &CStr, _: &PropertiesRef<'_>, settings: &Data<'_>) -> bool {
        let Some(slot) = Slot::parse(name, PREFIX_INGEST) else {
            return false;
        };
        let id_key = slot.key(PREFIX_RESOLVED_ID);
        let url_key = slot.key(PREFIX_RESOLVED_URL);
        let selected = settings.get_str(name);
        let only = selected
            .is_none()
            .then(|| only_ingest(slot, *settings))
            .flatten();
        let resolved_id = settings.get_str(&id_key);
        let resolved_url = settings.get_str(&url_key);
        let current_url = settings.get_str(KEY_URL);

        match irl_provider::decide_ingest_pick(PickInput {
            selected_ingest: selected.as_deref(),
            resolved_id: resolved_id.as_deref(),
            resolved_url: resolved_url.as_deref(),
            current_url: current_url.as_deref(),
            only_ingest: only.as_deref(),
        }) {
            PickDecision::NoChange => false,
            PickDecision::ResetStale => {
                settings.set_str(name, c"");
                settings.set_str(&id_key, c"");
                settings.set_str(&url_key, c"");
                true
            }
            PickDecision::Resolve {
                ingest_id,
                auto_selected,
            } => {
                if auto_selected {
                    settings.set_str(name, &cstring(&ingest_id));
                }
                if let Some(url) = resolve_pick(slot, *settings, &ingest_id) {
                    crate::log::log_input_url("Provider ingest selected", &url);
                    settings.set_str(KEY_URL, &url);
                    settings.set_str(&id_key, &cstring(&ingest_id));
                    settings.set_str(&url_key, &url);
                } else {
                    settings.set_str(name, c"");
                }
                true
            }
        }
    }
}

fn resolve_pick(slot: Slot, settings: Data<'_>, pick: &str) -> Option<CString> {
    let base_url = slot.base_url(Some(&settings))?;
    match irl_provider::resolve(&base_url, pick) {
        Ok(url) => {
            if let Ok(c) = CString::new(url) {
                Some(c)
            } else {
                irl_warn!("The provider returned a URL with a NUL in it");
                None
            }
        }
        Err(e) => {
            irl_warn!("Could not resolve the selected ingest: {e}");
            None
        }
    }
}

fn only_ingest(slot: Slot, settings: Data<'_>) -> Option<String> {
    if settings.get_str(KEY_PROVIDER).as_deref() != Some(slot.value())
        || settings.get_str(KEY_URL).is_some()
    {
        return None;
    }
    let ProviderView::SignedIn { ingests } =
        irl_provider::provider_for(&slot.base_url(Some(&settings))?)?
    else {
        return None;
    };
    match ingests.as_slice() {
        [only] => Some(only.id.clone()),
        _ => None,
    }
}

struct SignInClicked;
impl ClickAction for SignInClicked {
    fn clicked(name: &CStr) -> bool {
        let Some(slot) = Slot::parse(name, PREFIX_SIGN_IN) else {
            return false;
        };
        let Some(base_url) = slot.base_url(None) else {
            irl_warn!("Enter the provider URL (https://…) before signing in");
            return false;
        };
        match irl_provider::provider_for(&base_url) {
            Some(ProviderView::SignedIn { .. }) => irl_provider::refresh(&base_url),
            Some(ProviderView::SignedOut | ProviderView::Unsupported { .. }) | None => {
                irl_provider::sign_in(&base_url);
            }
        }
        false
    }
}

struct SignOutClicked;
impl ClickAction for SignOutClicked {
    fn clicked(name: &CStr) -> bool {
        if let Some(slot) = Slot::parse(name, PREFIX_SIGN_OUT)
            && let Some(base_url) = slot.base_url(None)
        {
            irl_provider::sign_out(&base_url);
        }
        false
    }
}
