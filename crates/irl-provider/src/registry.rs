//! Process-wide provider state and background sign-in / refresh / sign-out workers.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use parking_lot::Mutex;

use crate::oauth::{self, Handoff, Outcome};
use crate::protocol::{
    self, ApiError, Ingest, OidcEndpoints, ProviderDoc, normalize_base_url, valid_ingest_id,
    version_at_least,
};
use crate::store::{self, Stored};
use crate::{log_info, log_warn};

/// Explicit session lifecycle — eliminates smeared `Option` / `bool` checks.
#[derive(Clone, Debug)]
enum Session {
    SignedOut,
    Ephemeral {
        access_token: String,
        ingests: Vec<Ingest>,
    },
    Refreshable {
        refresh_token: String,
        access_token: Option<String>,
        ingests: Vec<Ingest>,
    },
}

impl Session {
    fn from_stored(refresh_token: Option<String>, ingests: Vec<Ingest>) -> Self {
        match refresh_token {
            Some(refresh_token) => Self::Refreshable {
                refresh_token,
                access_token: None,
                ingests,
            },
            None => Self::SignedOut,
        }
    }

    fn is_signed_in(&self) -> bool {
        !matches!(self, Self::SignedOut)
    }

    fn access_token(&self) -> Option<&str> {
        match self {
            Self::SignedOut => None,
            Self::Ephemeral { access_token, .. } => Some(access_token),
            Self::Refreshable { access_token, .. } => access_token.as_deref(),
        }
    }

    fn refresh_token(&self) -> Option<&str> {
        match self {
            Self::Refreshable { refresh_token, .. } => Some(refresh_token),
            Self::SignedOut | Self::Ephemeral { .. } => None,
        }
    }

    fn ingests(&self) -> &[Ingest] {
        match self {
            Self::SignedOut => &[],
            Self::Ephemeral { ingests, .. } | Self::Refreshable { ingests, .. } => ingests,
        }
    }

    fn set_ingests(&mut self, next: Vec<Ingest>) {
        match self {
            Self::SignedOut => {}
            Self::Ephemeral { ingests, .. } | Self::Refreshable { ingests, .. } => *ingests = next,
        }
    }
}

struct Entry {
    base_url: String,
    doc: ProviderDoc,
    oidc: OidcEndpoints,
    client_id: Option<String>,
    session: Session,
}

impl Entry {
    fn from_stored(s: Stored) -> Self {
        Self {
            base_url: s.base_url,
            doc: s.doc,
            oidc: s.oidc,
            client_id: s.client_id,
            session: Session::from_stored(s.refresh_token, s.ingests),
        }
    }

    fn to_stored(&self) -> Stored {
        Stored {
            base_url: self.base_url.clone(),
            doc: self.doc.clone(),
            oidc: self.oidc.clone(),
            client_id: self.client_id.clone(),
            refresh_token: self.session.refresh_token().map(str::to_owned),
            ingests: self.session.ingests().to_vec(),
        }
    }
}

#[derive(Default)]
struct Registry {
    by_id: HashMap<String, Entry>,
    signing_in: HashSet<String>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| {
        let mut reg = Registry::default();
        if let Some(dir) = &crate::hooks().state_dir {
            for stored in store::load_all(dir) {
                reg.by_id
                    .insert(stored.doc.id.clone(), Entry::from_stored(stored));
            }
        }
        Mutex::new(reg)
    })
}

fn id_for(reg: &Registry, base_url: &str) -> Option<String> {
    reg.by_id
        .values()
        .find(|e| e.base_url == base_url)
        .map(|e| e.doc.id.clone())
}

fn persist(stored: &Stored) {
    if let Some(dir) = &crate::hooks().state_dir
        && let Err(e) = store::save(dir, stored)
    {
        log_warn!(
            "Could not save the sign-in state for {}: {e}",
            stored.doc.name
        );
    }
}

/// Mutate an entry under a single lock acquisition and persist outside the lock.
fn mutate_and_persist(id: &str, f: impl FnOnce(&mut Entry)) {
    let snapshot = {
        let mut reg = registry().lock();
        reg.by_id.get_mut(id).map(|e| {
            f(e);
            e.to_stored()
        })
    };
    if let Some(stored) = snapshot {
        persist(&stored);
    }
}

/// What the properties dialog displays for a discovered provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderView {
    /// Plugin is below the provider's `min_plugin_version`.
    Unsupported { min_version: String },
    /// Discovered, not signed in.
    SignedOut,
    /// Signed in with cached ingest list.
    SignedIn { ingests: Vec<Ingest> },
}

/// Cached dialog view for `base_url`, or `None` if never discovered.
pub fn provider_for(base_url: &str) -> Option<ProviderView> {
    let base_url = normalize_base_url(base_url)?;
    let reg = registry().lock();
    let entry = reg.by_id.get(&id_for(&reg, &base_url)?)?;
    if let Some(min) = entry
        .doc
        .min_plugin_version
        .as_deref()
        .filter(|min| !version_at_least(crate::hooks().plugin_version, min))
    {
        return Some(ProviderView::Unsupported {
            min_version: min.to_owned(),
        });
    }
    Some(if entry.session.is_signed_in() {
        ProviderView::SignedIn {
            ingests: entry.session.ingests().to_vec(),
        }
    } else {
        ProviderView::SignedOut
    })
}

struct SignInSlot(String);

impl Drop for SignInSlot {
    fn drop(&mut self) {
        registry().lock().signing_in.remove(&self.0);
    }
}

fn spawn(name: &'static str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(f) {
        log_warn!("Could not start the {name} thread: {e}");
    }
}

/// Discover, run browser OAuth+PKCE sign-in, and load ingests on a background thread.
pub fn sign_in(base_url: &str) {
    let Some(base_url) = normalize_base_url(base_url) else {
        log_warn!("The provider URL must start with https://");
        return;
    };
    if !registry().lock().signing_in.insert(base_url.clone()) {
        log_info!("A sign-in to {base_url} is already in progress; finish it in the browser");
        return;
    }
    let slot = SignInSlot(base_url.clone());
    spawn("irl-provider-signin", move || {
        let _slot = slot;
        if let Err(msg) = run_sign_in(&base_url) {
            log_warn!("{msg}");
        }
        (crate::hooks().wake_dialogs)();
    });
}

fn upsert_discovered(base_url: &str, doc: &ProviderDoc, oidc: &OidcEndpoints) -> Option<String> {
    let mut reg = registry().lock();
    let stale: Vec<String> = reg
        .by_id
        .values()
        .filter(|e| e.base_url == base_url && e.doc.id != doc.id)
        .map(|e| e.doc.id.clone())
        .collect();
    for id in stale {
        reg.by_id.remove(&id);
        if let Some(dir) = &crate::hooks().state_dir {
            store::remove(dir, &id);
        }
    }
    let previous = reg.by_id.remove(&doc.id);
    let client_id = doc
        .client_id
        .clone()
        .or_else(|| previous.as_ref().and_then(|e| e.client_id.clone()));
    let session = previous
        .filter(|e| e.base_url == base_url)
        .map_or(Session::SignedOut, |e| e.session);
    reg.by_id.insert(
        doc.id.clone(),
        Entry {
            base_url: base_url.to_owned(),
            doc: doc.clone(),
            oidc: oidc.clone(),
            client_id: client_id.clone(),
            session,
        },
    );
    client_id
}

fn resolve_client_id(
    name: &str,
    existing: Option<String>,
    oidc: &OidcEndpoints,
    scope: &str,
) -> Result<String, String> {
    if let Some(id) = existing {
        return Ok(id);
    }
    let endpoint = oidc.registration_endpoint.as_deref().ok_or_else(|| {
        format!("{name} publishes neither a client_id nor a registration endpoint")
    })?;
    oauth::register_client(endpoint, &oauth::all_redirect_uris(), scope)
        .map_err(|e| format!("{name} refused to register the plugin as a client: {e}"))
}

fn browser_exchange(
    doc: &ProviderDoc,
    oidc: &OidcEndpoints,
    client_id: &str,
) -> Result<oauth::Tokens, String> {
    let name = &doc.name;
    let handoff = Handoff::bind(oauth::nonce()?)
        .map_err(|e| format!("Could not listen for the {name} sign-in on a loopback port: {e}"))?;
    let pkce = oauth::new_pkce()?;
    let redirect_uri = handoff.redirect_uri();
    let url = oauth::AuthorizeRequest {
        endpoint: &oidc.authorization_endpoint,
        client_id,
        redirect_uri: &redirect_uri,
        scope: &doc.scope,
        state: handoff.state(),
        code_challenge: &pkce.challenge,
    }
    .url();
    oauth::open_browser(&url)
        .map_err(|e| format!("Could not open the browser for the {name} sign-in: {e}"))?;
    log_info!("Opened the {name} sign-in in your browser");

    let code = match handoff.wait() {
        Outcome::Code(code) => code,
        Outcome::Denied(err) => return Err(format!("{name} did not complete the sign-in: {err}")),
        Outcome::TimedOut => return Err(format!("The {name} sign-in was not completed")),
    };
    oauth::exchange_code(
        &oidc.token_endpoint,
        client_id,
        &code,
        &redirect_uri,
        &pkce.verifier,
    )
    .map_err(|e| format!("{name} rejected the sign-in code: {e}"))
}

fn run_sign_in(base_url: &str) -> Result<(), String> {
    let (doc, oidc) = protocol::fetch_discovery(base_url)
        .map_err(|e| format!("Could not read the provider document at {base_url}: {e}"))?;
    let name = &doc.name;
    let existing_client = upsert_discovered(base_url, &doc, &oidc);

    if let Some(min) = &doc.min_plugin_version
        && !version_at_least(crate::hooks().plugin_version, min)
    {
        mutate_and_persist(&doc.id, |_| {});
        return Err(format!(
            "{name} needs plugin version {min} or newer; this is {}",
            crate::hooks().plugin_version
        ));
    }

    let client_id = resolve_client_id(name, existing_client, &oidc, &doc.scope)?;
    mutate_and_persist(&doc.id, |e| e.client_id = Some(client_id.clone()));

    let tokens = browser_exchange(&doc, &oidc, &client_id)?;
    if tokens.refresh_token.is_none() {
        log_warn!("{name} issued no refresh token; the sign-in lasts until OBS closes");
    }

    let ingests = match protocol::list_ingests(&doc.ingests_endpoint, &tokens.access_token) {
        Ok(list) => list,
        Err(ApiError::Unauthorized) => return Err(format!("{name} rejected the new session")),
        Err(e) => {
            log_warn!("Signed in to {name}, but could not load the ingest list: {e}");
            Vec::new()
        }
    };

    log_info!("Signed in to {name}; {} ingest(s) available", ingests.len());
    let session = match tokens.refresh_token {
        Some(refresh_token) => Session::Refreshable {
            refresh_token,
            access_token: Some(tokens.access_token),
            ingests,
        },
        None => Session::Ephemeral {
            access_token: tokens.access_token,
            ingests,
        },
    };
    mutate_and_persist(&doc.id, |e| e.session = session);
    Ok(())
}

fn forget_session(id: &str) {
    mutate_and_persist(id, |e| e.session = Session::SignedOut);
}

fn refresh_access_token(client: &ureq::Agent, id: &str) -> Result<String, ApiError> {
    let grant = {
        let reg = registry().lock();
        reg.by_id.get(id).and_then(|e| {
            Some((
                e.oidc.token_endpoint.clone(),
                e.client_id.clone()?,
                e.session.refresh_token()?.to_owned(),
            ))
        })
    };
    let Some((token_endpoint, client_id, refresh_token)) = grant else {
        forget_session(id);
        return Err(ApiError::Unauthorized);
    };
    match oauth::refresh_with(client, &token_endpoint, &client_id, &refresh_token) {
        Ok(tokens) => {
            let access = tokens.access_token.clone();
            mutate_and_persist(id, |e| {
                if let Session::Refreshable {
                    refresh_token: rt,
                    access_token: at,
                    ..
                } = &mut e.session
                {
                    *at = Some(tokens.access_token);
                    if let Some(new_rt) = tokens.refresh_token {
                        *rt = new_rt;
                    }
                }
            });
            Ok(access)
        }
        Err(e) if e.is_invalid_grant() => {
            forget_session(id);
            Err(ApiError::Unauthorized)
        }
        Err(e) => Err(ApiError::Http(e.to_string())),
    }
}

fn check_cancelled(stop: Option<&AtomicBool>) -> Result<(), ApiError> {
    if stop.is_some_and(|s| s.load(Relaxed)) {
        Err(ApiError::Cancelled)
    } else {
        Ok(())
    }
}

fn with_token<T>(
    client: &ureq::Agent,
    id: &str,
    stop: Option<&AtomicBool>,
    f: impl Fn(&str) -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    check_cancelled(stop)?;
    let current = registry()
        .lock()
        .by_id
        .get(id)
        .and_then(|e| e.session.access_token().map(str::to_owned));
    let token = match current {
        Some(t) => t,
        None => refresh_access_token(client, id)?,
    };
    check_cancelled(stop)?;
    match f(&token) {
        Err(ApiError::Unauthorized) => {
            check_cancelled(stop)?;
            let fresh = refresh_access_token(client, id)?;
            check_cancelled(stop)?;
            match f(&fresh) {
                Err(ApiError::Unauthorized) => {
                    forget_session(id);
                    Err(ApiError::Unauthorized)
                }
                other => other,
            }
        }
        other => other,
    }
}

/// Re-read the ingest list on a background thread, then wake dialogs.
pub fn refresh(base_url: &str) {
    let Some(base_url) = normalize_base_url(base_url) else {
        return;
    };
    spawn("irl-provider-refresh", move || {
        let target = {
            let reg = registry().lock();
            id_for(&reg, &base_url).and_then(|id| {
                let e = reg.by_id.get(&id)?;
                Some((id, e.doc.name.clone(), e.doc.ingests_endpoint.clone()))
            })
        };
        let Some((id, name, endpoint)) = target else {
            return;
        };
        match with_token(protocol::agent(), &id, None, |token| {
            protocol::list_ingests(&endpoint, token)
        }) {
            Ok(ingests) => {
                log_info!("Loaded {} ingest(s) from {name}", ingests.len());
                mutate_and_persist(&id, |e| e.session.set_ingests(ingests));
            }
            Err(ApiError::Unauthorized) => {
                log_warn!("The {name} session has expired; sign in again");
            }
            Err(e) => log_warn!("Could not load the ingest list from {name}: {e}"),
        }
        (crate::hooks().wake_dialogs)();
    });
}

/// Revoke the refresh token (best effort) and forget the session.
pub fn sign_out(base_url: &str) {
    let Some(base_url) = normalize_base_url(base_url) else {
        return;
    };
    spawn("irl-provider-signout", move || {
        let target = {
            let reg = registry().lock();
            id_for(&reg, &base_url).and_then(|id| {
                let e = reg.by_id.get(&id)?;
                Some((
                    id,
                    e.doc.name.clone(),
                    e.oidc.revocation_endpoint.clone(),
                    e.client_id.clone(),
                    e.session.refresh_token().map(str::to_owned),
                ))
            })
        };
        let Some((id, name, revocation, client_id, refresh_token)) = target else {
            return;
        };
        if let (Some(endpoint), Some(client_id), Some(token)) =
            (revocation, client_id, refresh_token)
        {
            oauth::revoke(&endpoint, &client_id, &token);
        }
        forget_session(&id);
        log_info!("Signed out of {name}");
        (crate::hooks().wake_dialogs)();
    });
}

fn resolve_with(
    base_url: &str,
    ingest_id: &str,
    client: &ureq::Agent,
    stop: Option<&AtomicBool>,
) -> Result<String, ApiError> {
    let base_url = normalize_base_url(base_url).ok_or(ApiError::Unauthorized)?;
    if !valid_ingest_id(ingest_id) {
        return Err(ApiError::NotFound(String::new()));
    }
    let target = {
        let reg = registry().lock();
        id_for(&reg, &base_url).and_then(|id| {
            let e = reg.by_id.get(&id)?;
            e.session
                .is_signed_in()
                .then(|| (id, e.doc.ingests_endpoint.clone()))
        })
    };
    let (id, endpoint) = target.ok_or(ApiError::Unauthorized)?;
    with_token(client, &id, stop, |token| {
        protocol::resolve_url_with(client, &endpoint, ingest_id, token)
    })
}

/// Synchronously resolve the pull URL for `ingest_id`.
pub fn resolve(base_url: &str, ingest_id: &str) -> Result<String, ApiError> {
    resolve_with(base_url, ingest_id, protocol::agent(), None)
}

/// Short-timeout, cancellable variant of [`resolve`] for background URL rechecks.
pub fn resolve_quick(
    base_url: &str,
    ingest_id: &str,
    stop: &AtomicBool,
) -> Result<String, ApiError> {
    resolve_with(base_url, ingest_id, protocol::quick_agent(), Some(stop))
}
