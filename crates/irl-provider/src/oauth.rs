//! OAuth 2.0 + PKCE, loopback redirect handoff (RFC 8252), and browser launch.

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::ops::RangeInclusive;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;

use crate::protocol;

const CLIENT_NAME: &str = "OBS IRL Source";
const PORTS: RangeInclusive<u16> = 47420..=47429;
const SIGN_IN_TIMEOUT: Duration = Duration::from_mins(2);

const RESPONSE_OK: &str = "<!doctype html><meta charset=utf-8><title>Signed in</title>\
<script>history.replaceState(null,'','/callback')</script>\
<body style=\"font:16px system-ui;padding:3rem;text-align:center\">\
<h1>Signed in</h1><p>You can close this tab and go back to OBS.</p>";

const RESPONSE_BAD: &str = "<!doctype html><meta charset=utf-8><title>Sign-in failed</title>\
<body style=\"font:16px system-ui;padding:3rem;text-align:center\">\
<h1>Sign-in failed</h1><p>Start the sign-in again from OBS.</p>";

pub(crate) struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut out = [0u8; N];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| "the system random source is unavailable".to_owned())?;
    Ok(out)
}

pub(crate) fn new_pkce() -> Result<Pkce, String> {
    let verifier = URL_SAFE_NO_PAD.encode(random_bytes::<32>()?);
    let challenge = URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, verifier.as_bytes()));
    Ok(Pkce {
        verifier,
        challenge,
    })
}

pub(crate) fn nonce() -> Result<String, String> {
    let bytes = random_bytes::<16>()?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char);
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn all_redirect_uris() -> Vec<String> {
    PORTS
        .map(|p| format!("http://127.0.0.1:{p}/callback"))
        .collect()
}

pub(crate) struct AuthorizeRequest<'a> {
    pub endpoint: &'a str,
    pub client_id: &'a str,
    pub redirect_uri: &'a str,
    pub scope: &'a str,
    pub state: &'a str,
    pub code_challenge: &'a str,
}

impl AuthorizeRequest<'_> {
    pub(crate) fn url(&self) -> String {
        let sep = if self.endpoint.contains('?') {
            '&'
        } else {
            '?'
        };
        let params = [
            ("response_type", "code"),
            ("client_id", self.client_id),
            ("redirect_uri", self.redirect_uri),
            ("scope", self.scope),
            ("state", self.state),
            ("code_challenge", self.code_challenge),
            ("code_challenge_method", "S256"),
        ];
        let query: Vec<String> = params
            .iter()
            .map(|(k, v)| format!("{k}={}", percent_encode(v)))
            .collect();
        format!("{}{sep}{}", self.endpoint, query.join("&"))
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Tokens {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
}

#[derive(Debug)]
pub(crate) enum OAuthError {
    Http(String),
    Rejected { error: String, description: String },
    Json(String),
}

impl OAuthError {
    pub(crate) fn is_invalid_grant(&self) -> bool {
        matches!(self, Self::Rejected { error, .. } if error == "invalid_grant")
    }
}

impl fmt::Display for OAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(e) => f.write_str(e),
            Self::Rejected { error, description } if description.is_empty() => f.write_str(error),
            Self::Rejected { error, description } => write!(f, "{error}: {description}"),
            Self::Json(e) => write!(f, "malformed token response: {e}"),
        }
    }
}

fn token_request(
    client: &ureq::Agent,
    token_endpoint: &str,
    form: &[(&str, &str)],
) -> Result<Tokens, OAuthError> {
    let mut response = client
        .post(token_endpoint)
        .header("Accept", "application/json")
        .send_form(form.iter().copied())
        .map_err(|e| OAuthError::Http(e.to_string()))?;
    if response.status().as_u16() != 200 {
        let (error, description) = protocol::read_oauth_error(&mut response);
        return Err(OAuthError::Rejected { error, description });
    }
    response
        .body_mut()
        .read_json()
        .map_err(|e| OAuthError::Json(e.to_string()))
}

pub(crate) fn exchange_code(
    token_endpoint: &str,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<Tokens, OAuthError> {
    token_request(
        protocol::agent(),
        token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", client_id),
            ("code_verifier", code_verifier),
        ],
    )
}

pub(crate) fn refresh_with(
    client: &ureq::Agent,
    token_endpoint: &str,
    client_id: &str,
    refresh_token: &str,
) -> Result<Tokens, OAuthError> {
    token_request(
        client,
        token_endpoint,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", client_id),
        ],
    )
}

pub(crate) fn revoke(revocation_endpoint: &str, client_id: &str, token: &str) {
    let _ = protocol::agent().post(revocation_endpoint).send_form([
        ("token", token),
        ("token_type_hint", "refresh_token"),
        ("client_id", client_id),
    ]);
}

#[derive(serde::Serialize)]
struct Registration<'a> {
    client_name: &'static str,
    redirect_uris: &'a [String],
    token_endpoint_auth_method: &'static str,
    grant_types: [&'static str; 2],
    response_types: [&'static str; 1],
    scope: &'a str,
}

#[derive(Deserialize)]
struct Registered {
    client_id: String,
}

pub(crate) fn register_client(
    endpoint: &str,
    redirect_uris: &[String],
    scope: &str,
) -> Result<String, OAuthError> {
    let mut response = protocol::agent()
        .post(endpoint)
        .header("Accept", "application/json")
        .send_json(Registration {
            client_name: CLIENT_NAME,
            redirect_uris,
            token_endpoint_auth_method: "none",
            grant_types: ["authorization_code", "refresh_token"],
            response_types: ["code"],
            scope,
        })
        .map_err(|e| OAuthError::Http(e.to_string()))?;
    if !matches!(response.status().as_u16(), 200 | 201) {
        let (error, description) = protocol::read_oauth_error(&mut response);
        return Err(OAuthError::Rejected { error, description });
    }
    let reg: Registered = response
        .body_mut()
        .read_json()
        .map_err(|e| OAuthError::Json(e.to_string()))?;
    Ok(reg.client_id)
}

// ── Loopback handoff ──

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Code(String),
    Denied(String),
    TimedOut,
}

fn parse_query(request_line: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(query) = request_line
        .split_whitespace()
        .nth(1)
        .and_then(|t| t.split_once('?'))
        .map(|(_, q)| q)
    else {
        return out;
    };
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            out.insert(percent_decode(k), percent_decode(v));
        }
    }
    out
}

fn classify(params: &HashMap<String, String>, state: &str) -> Option<Outcome> {
    if params.get("state").is_none_or(|s| s != state) {
        return None;
    }
    if let Some(err) = params.get("error") {
        return Some(Outcome::Denied(err.clone()));
    }
    params
        .get("code")
        .filter(|c| !c.is_empty())
        .map(|c| Outcome::Code(c.clone()))
}

pub(crate) struct Handoff {
    listener: TcpListener,
    state: String,
}

impl Handoff {
    pub(crate) fn bind(state: String) -> std::io::Result<Self> {
        let mut last = None;
        for port in PORTS {
            match TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))) {
                Ok(listener) => {
                    listener.set_nonblocking(true)?;
                    return Ok(Self { listener, state });
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| std::io::Error::other("no loopback port to bind")))
    }

    pub(crate) fn state(&self) -> &str {
        &self.state
    }

    pub(crate) fn redirect_uri(&self) -> String {
        let port = self.listener.local_addr().map_or(0, |a| a.port());
        format!("http://127.0.0.1:{port}/callback")
    }

    pub(crate) fn wait(&self) -> Outcome {
        let deadline = Instant::now() + SIGN_IN_TIMEOUT;
        while Instant::now() < deadline {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Some(outcome) = self.serve(stream) {
                        return outcome;
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(_) => return Outcome::TimedOut,
            }
        }
        Outcome::TimedOut
    }

    fn serve(&self, mut stream: TcpStream) -> Option<Outcome> {
        stream.set_nonblocking(false).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;

        let mut buf = [0u8; 8192];
        let read = stream.read(&mut buf).ok()?;
        let request = String::from_utf8_lossy(&buf[..read]);
        let line = request.lines().next().unwrap_or_default();
        let outcome = classify(&parse_query(line), &self.state);

        let body = if matches!(outcome, Some(Outcome::Code(_))) {
            RESPONSE_OK
        } else {
            RESPONSE_BAD
        };
        let _ = stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        );
        let _ = stream.flush();
        outcome
    }
}

// ── System browser launch ──

pub(crate) fn open_browser(url: &str) -> std::io::Result<()> {
    if url
        .chars()
        .any(|c| c == '"' || c == '\'' || c.is_whitespace() || c.is_control())
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to open a URL containing a quote, whitespace or a control character",
        ));
    }
    let mut command = platform_browser_cmd(url);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(target_os = "macos")]
fn platform_browser_cmd(url: &str) -> Command {
    let mut c = Command::new("open");
    c.arg(url);
    c
}

#[cfg(windows)]
fn platform_browser_cmd(url: &str) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut c = Command::new("rundll32");
    c.args(["url.dll,FileProtocolHandler", url])
        .creation_flags(CREATE_NO_WINDOW);
    c
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_browser_cmd(url: &str) -> Command {
    let mut c = Command::new("xdg-open");
    c.arg(url);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_nonce_and_percent_coding() {
        let pkce = new_pkce().unwrap();
        assert_eq!(pkce.verifier.len(), 43);
        assert_eq!(nonce().unwrap().len(), 32);
        assert_eq!(percent_encode("a b+c/d"), "a%20b%2Bc%2Fd");
        assert_eq!(percent_decode("a%20b+c%2Fd"), "a b+c/d");
    }

    #[test]
    fn query_classification_checks_state() {
        let q = parse_query("GET /callback?code=abc%2B1&state=s1 HTTP/1.1");
        assert_eq!(classify(&q, "s1"), Some(Outcome::Code("abc+1".into())));
        assert_eq!(classify(&q, "other"), None);
        let denied = parse_query("GET /callback?error=access_denied&state=s1 HTTP/1.1");
        assert_eq!(
            classify(&denied, "s1"),
            Some(Outcome::Denied("access_denied".into()))
        );
    }
}
