//! Provider protocol client: discovery, OAuth 2.0 + PKCE over loopback,
//! atomic token storage, and key-free ingest resolution.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::OnceLock;

mod catalog;
mod oauth;
mod protocol;
mod registry;
mod store;

pub use catalog::{Catalog, CatalogEntry, CatalogError};
pub use protocol::{
    ApiError, Ingest, PickDecision, PickInput, decide_ingest_pick, normalize_base_url,
};
pub use registry::{
    ProviderView, provider_for, refresh, resolve, resolve_quick, sign_in, sign_out,
};

/// Log severity forwarded to the plugin logger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warning,
}

/// Plugin-supplied state directory, version, logger, and dialog wakeup.
#[derive(Clone, Debug)]
pub struct Hooks {
    pub state_dir: Option<PathBuf>,
    pub plugin_version: &'static str,
    pub log: fn(Level, &str),
    pub wake_dialogs: fn(),
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();

fn noop_log(_: Level, _: &str) {}
fn noop_wake() {}

static UNINITIALISED: Hooks = Hooks {
    state_dir: None,
    plugin_version: "0.0.0",
    log: noop_log,
    wake_dialogs: noop_wake,
};

/// Install hooks once; subsequent calls are ignored.
pub fn init(hooks: Hooks) {
    let _ = HOOKS.set(hooks);
}

pub(crate) fn hooks() -> &'static Hooks {
    HOOKS.get().unwrap_or(&UNINITIALISED)
}

pub(crate) fn user_agent() -> String {
    format!("obs-irl-source/{}", hooks().plugin_version)
}

macro_rules! log_info {
    ($($arg:tt)*) => {
        ($crate::hooks().log)($crate::Level::Info, &format!($($arg)*))
    };
}

macro_rules! log_warn {
    ($($arg:tt)*) => {
        ($crate::hooks().log)($crate::Level::Warning, &format!($($arg)*))
    };
}

pub(crate) use {log_info, log_warn};
