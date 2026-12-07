//! Provider discovery, HTTP agent, ingest API, and version comparison.

use std::fmt;
use std::net::IpAddr;
use std::sync::OnceLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub(crate) const PROTOCOL_VERSION: u32 = 1;
const WELL_KNOWN_PATH: &str = "/.well-known/irl-source-provider.json";
const OIDC_PATH: &str = "/.well-known/openid-configuration";

/// One entry of the ingest list (`id` is opaque and secret-free).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Ingest {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub online: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u64>,
}

/// `{base}/.well-known/irl-source-provider.json`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct ProviderDoc {
    pub protocol_version: u32,
    pub id: String,
    pub name: String,
    pub issuer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default = "default_scope")]
    pub scope: String,
    pub ingests_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_plugin_version: Option<String>,
}

fn default_scope() -> String {
    "openid".to_owned()
}

/// Subset of `{issuer}/.well-known/openid-configuration` used by this plugin.
#[expect(
    clippy::struct_field_names,
    reason = "OIDC discovery JSON wire schema field names"
)]
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct OidcEndpoints {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation_endpoint: Option<String>,
}

/// Errors returned by ingest list / URL resolution calls.
#[derive(Debug)]
pub enum ApiError {
    /// Not signed in or session expired (401).
    Unauthorized,
    /// Caller requested cancellation (e.g. plugin shutdown).
    Cancelled,
    Forbidden(String),
    NotFound(String),
    Http(String),
    Json(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized => f.write_str("not signed in"),
            Self::Cancelled => f.write_str("request cancelled"),
            Self::Forbidden(d) if d.is_empty() => f.write_str("not allowed to pull this ingest"),
            Self::Forbidden(d) => write!(f, "not allowed to pull this ingest: {d}"),
            Self::NotFound(d) if d.is_empty() => f.write_str("ingest not found"),
            Self::NotFound(d) => write!(f, "ingest not found: {d}"),
            Self::Http(e) => f.write_str(e),
            Self::Json(e) => write!(f, "malformed response: {e}"),
        }
    }
}

/// Current dialog settings for one provider slot's ingest picker.
#[derive(Clone, Copy, Debug)]
pub struct PickInput<'a> {
    pub selected_ingest: Option<&'a str>,
    pub resolved_id: Option<&'a str>,
    pub resolved_url: Option<&'a str>,
    pub current_url: Option<&'a str>,
    /// Sole ingest available when the user has not picked one yet and `current_url` is empty.
    pub only_ingest: Option<&'a str>,
}

/// Pure decision for a provider ingest picker modification event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickDecision {
    /// Nothing to change.
    NoChange,
    /// The URL was manually edited away from the previously resolved ingest; clear saved pick.
    ResetStale,
    /// Resolve `ingest_id` (and write it into the picker first if `auto_selected`).
    Resolve {
        ingest_id: String,
        auto_selected: bool,
    },
}

/// Decide how the ingest picker should react to the current dialog settings.
#[must_use]
pub fn decide_ingest_pick(input: PickInput<'_>) -> PickDecision {
    let (pick, auto_selected) = match input.selected_ingest {
        Some(p) => (p, false),
        None => match input.only_ingest {
            Some(only) => (only, true),
            None => return PickDecision::NoChange,
        },
    };
    if input.resolved_id == Some(pick) {
        return if input.resolved_url == input.current_url {
            PickDecision::NoChange
        } else {
            PickDecision::ResetStale
        };
    }
    PickDecision::Resolve {
        ingest_id: pick.to_owned(),
        auto_selected,
    }
}

#[derive(Debug)]
pub(crate) enum DiscoveryError {
    Http(String),
    Json(String),
    UnsupportedVersion(u32),
    Invalid(&'static str),
}

impl fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(e) => f.write_str(e),
            Self::Json(e) => write!(f, "malformed document: {e}"),
            Self::UnsupportedVersion(v) => write!(
                f,
                "protocol version {v} is not supported (this plugin speaks {PROTOCOL_VERSION})"
            ),
            Self::Invalid(what) => write!(f, "document rejected: {what}"),
        }
    }
}

/// Normalize a provider URL, requiring `https://` or loopback `http://` (no userinfo).
pub fn normalize_base_url(input: &str) -> Option<String> {
    let trimmed = input.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }
    (trimmed.starts_with("https://") || is_loopback_http(trimmed)).then(|| trimmed.to_owned())
}

fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return false;
    }
    let Ok(uri) = url.parse::<ureq::http::Uri>() else {
        return false;
    };
    let Some(host) = uri.host() else {
        return false;
    };
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub(crate) fn valid_provider_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub(crate) fn valid_ingest_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

pub(crate) fn version_at_least(have: &str, need: &str) -> bool {
    match (parse_version(have), parse_version(need)) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(h), Some(n)) => h >= n,
    }
}

fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let core = s.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let triple = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(triple)
}

fn build_agent(connect_s: u64, global_s: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(connect_s)))
        .timeout_global(Some(Duration::from_secs(global_s)))
        .http_status_as_error(false)
        .user_agent(crate::user_agent())
        .build()
        .into()
}

pub(crate) fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| build_agent(3, 5))
}

/// Short-timeout HTTP agent for background URL rechecks so shutdown never stalls long.
pub(crate) fn quick_agent() -> &'static ureq::Agent {
    static QUICK: OnceLock<ureq::Agent> = OnceLock::new();
    QUICK.get_or_init(|| build_agent(2, 3))
}

fn get_text(url: &str) -> Result<String, String> {
    let mut response = agent()
        .get(url)
        .header("Accept", "application/json")
        .call()
        .map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(format!("HTTP {status} from {url}"));
    }
    response
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())
}

#[derive(Deserialize, Default)]
struct OAuthErrorBody {
    #[serde(default)]
    error: String,
    #[serde(default)]
    error_description: String,
}

pub(crate) fn read_oauth_error(
    response: &mut ureq::http::Response<ureq::Body>,
) -> (String, String) {
    let status = response.status().as_u16();
    let body: OAuthErrorBody = response.body_mut().read_json().unwrap_or_default();
    if body.error.is_empty() {
        (format!("HTTP {status}"), String::new())
    } else {
        (body.error, body.error_description)
    }
}

fn parse_doc(raw: &str) -> Result<ProviderDoc, DiscoveryError> {
    let doc: ProviderDoc =
        serde_json::from_str(raw).map_err(|e| DiscoveryError::Json(e.to_string()))?;
    if doc.protocol_version != PROTOCOL_VERSION {
        return Err(DiscoveryError::UnsupportedVersion(doc.protocol_version));
    }
    let checks: [(bool, &'static str); 5] = [
        (valid_provider_id(&doc.id), "id must match [a-z0-9-]{1,32}"),
        (!doc.name.trim().is_empty(), "name is empty"),
        (
            normalize_base_url(&doc.issuer).is_some(),
            "issuer must be an https URL",
        ),
        (
            normalize_base_url(&doc.ingests_endpoint).is_some(),
            "ingests_endpoint must be an https URL",
        ),
        (!doc.scope.trim().is_empty(), "scope is empty"),
    ];
    for (ok, msg) in checks {
        if !ok {
            return Err(DiscoveryError::Invalid(msg));
        }
    }
    Ok(doc)
}

fn parse_oidc(raw: &str) -> Result<OidcEndpoints, DiscoveryError> {
    let oidc: OidcEndpoints =
        serde_json::from_str(raw).map_err(|e| DiscoveryError::Json(e.to_string()))?;
    for (url, msg) in [
        (
            Some(&oidc.authorization_endpoint),
            "authorization_endpoint must be an https URL",
        ),
        (
            Some(&oidc.token_endpoint),
            "token_endpoint must be an https URL",
        ),
        (
            oidc.registration_endpoint.as_ref(),
            "registration_endpoint must be an https URL",
        ),
        (
            oidc.revocation_endpoint.as_ref(),
            "revocation_endpoint must be an https URL",
        ),
    ] {
        if url.is_some_and(|u| normalize_base_url(u).is_none()) {
            return Err(DiscoveryError::Invalid(msg));
        }
    }
    Ok(oidc)
}

pub(crate) fn fetch_discovery(
    base_url: &str,
) -> Result<(ProviderDoc, OidcEndpoints), DiscoveryError> {
    let doc_url = format!("{}{WELL_KNOWN_PATH}", base_url.trim_end_matches('/'));
    let doc = parse_doc(&get_text(&doc_url).map_err(DiscoveryError::Http)?)?;
    let oidc_url = format!("{}{OIDC_PATH}", doc.issuer.trim_end_matches('/'));
    let oidc = parse_oidc(&get_text(&oidc_url).map_err(DiscoveryError::Http)?)?;
    Ok((doc, oidc))
}

fn authed_get<T: serde::de::DeserializeOwned>(
    client: &ureq::Agent,
    url: &str,
    token: &str,
) -> Result<T, ApiError> {
    let mut response = client
        .get(url)
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .call()
        .map_err(|e| ApiError::Http(e.to_string()))?;
    match response.status().as_u16() {
        200 => response
            .body_mut()
            .read_json()
            .map_err(|e| ApiError::Json(e.to_string())),
        401 => Err(ApiError::Unauthorized),
        403 => Err(ApiError::Forbidden(read_oauth_error(&mut response).1)),
        404 => Err(ApiError::NotFound(read_oauth_error(&mut response).1)),
        other => {
            let (err, desc) = read_oauth_error(&mut response);
            Err(ApiError::Http(if err.starts_with("HTTP ") {
                format!("HTTP {other}")
            } else {
                format!("HTTP {other}: {err} {desc}")
            }))
        }
    }
}

#[derive(Deserialize)]
struct IngestList {
    #[serde(default)]
    ingests: Vec<Ingest>,
}

fn keep_valid(ingests: Vec<Ingest>) -> Vec<Ingest> {
    ingests
        .into_iter()
        .filter(|i| valid_ingest_id(&i.id) && !i.name.trim().is_empty())
        .collect()
}

pub(crate) fn list_ingests(endpoint: &str, token: &str) -> Result<Vec<Ingest>, ApiError> {
    let list: IngestList = authed_get(agent(), endpoint, token)?;
    Ok(keep_valid(list.ingests))
}

#[derive(Deserialize)]
struct Resolved {
    url: String,
}

pub(crate) fn resolve_url_with(
    client: &ureq::Agent,
    endpoint: &str,
    id: &str,
    token: &str,
) -> Result<String, ApiError> {
    let url = format!("{}/{id}/url", endpoint.trim_end_matches('/'));
    let resolved: Resolved = authed_get(client, &url, token)?;
    if resolved.url.trim().is_empty() {
        return Err(ApiError::Json("empty url".to_owned()));
    }
    Ok(resolved.url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_url_allows_https_and_loopback_only() {
        assert_eq!(
            normalize_base_url(" https://example.com/ "),
            Some("https://example.com".to_owned())
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8080/"),
            Some("http://127.0.0.1:8080".to_owned())
        );
        assert_eq!(
            normalize_base_url("http://localhost:3000"),
            Some("http://localhost:3000".to_owned())
        );
        assert_eq!(
            normalize_base_url("http://[::1]:8080"),
            Some("http://[::1]:8080".to_owned())
        );
        assert_eq!(normalize_base_url("http://example.com"), None);
        assert_eq!(normalize_base_url("http://127.0.0.1@evil.example"), None);
    }

    #[test]
    fn version_comparison_ignores_prerelease_and_invalid_need() {
        assert!(version_at_least("2.4.0", "2.4.0"));
        assert!(version_at_least("v2.4.0-rc.1", "2.4.0"));
        assert!(!version_at_least("2.3.9", "2.4.0"));
        assert!(version_at_least("2.4.0", "not-a-version"));
        assert!(!version_at_least("dev", "2.0.0"));
    }

    #[test]
    fn parse_doc_and_oidc_validate_fields() {
        let doc = parse_doc(
            r#"{"protocol_version":1,"id":"p-1","name":"P","issuer":"https://a.test","ingests_endpoint":"https://a.test/i"}"#,
        )
        .unwrap();
        assert_eq!(doc.scope, "openid");
        assert!(matches!(
            parse_doc(
                r#"{"protocol_version":2,"id":"p","name":"P","issuer":"https://a.test","ingests_endpoint":"https://a.test/i"}"#
            ),
            Err(DiscoveryError::UnsupportedVersion(2))
        ));
        assert!(parse_oidc(r#"{"authorization_endpoint":"http://evil.test","token_endpoint":"https://a.test/t"}"#).is_err());
    }

    #[test]
    fn keep_valid_filters_bad_ingest_ids() {
        let kept = keep_valid(vec![
            Ingest {
                id: "ok_1:a-b.c".into(),
                name: "Cam".into(),
                detail: None,
                online: None,
                bitrate_kbps: None,
            },
            Ingest {
                id: "../evil".into(),
                name: "Bad".into(),
                detail: None,
                online: None,
                bitrate_kbps: None,
            },
            Ingest {
                id: "empty_name".into(),
                name: "  ".into(),
                detail: None,
                online: None,
                bitrate_kbps: None,
            },
        ]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, "ok_1:a-b.c");
    }

    #[test]
    fn decide_ingest_pick_covers_all_transitions() {
        assert_eq!(
            decide_ingest_pick(PickInput {
                selected_ingest: None,
                resolved_id: None,
                resolved_url: None,
                current_url: None,
                only_ingest: None,
            }),
            PickDecision::NoChange
        );
        assert_eq!(
            decide_ingest_pick(PickInput {
                selected_ingest: None,
                resolved_id: None,
                resolved_url: None,
                current_url: None,
                only_ingest: Some("solo"),
            }),
            PickDecision::Resolve {
                ingest_id: "solo".into(),
                auto_selected: true,
            }
        );
        assert_eq!(
            decide_ingest_pick(PickInput {
                selected_ingest: Some("cam-1"),
                resolved_id: Some("cam-1"),
                resolved_url: Some("srt://a:4000"),
                current_url: Some("srt://a:4000"),
                only_ingest: None,
            }),
            PickDecision::NoChange
        );
        assert_eq!(
            decide_ingest_pick(PickInput {
                selected_ingest: Some("cam-1"),
                resolved_id: Some("cam-1"),
                resolved_url: Some("srt://a:4000"),
                current_url: Some("srt://manual:5000"),
                only_ingest: None,
            }),
            PickDecision::ResetStale
        );
        assert_eq!(
            decide_ingest_pick(PickInput {
                selected_ingest: Some("cam-2"),
                resolved_id: Some("cam-1"),
                resolved_url: Some("srt://a:4000"),
                current_url: Some("srt://a:4000"),
                only_ingest: None,
            }),
            PickDecision::Resolve {
                ingest_id: "cam-2".into(),
                auto_selected: false,
            }
        );
    }
}
