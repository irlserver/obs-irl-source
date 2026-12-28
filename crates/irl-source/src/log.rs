//! `[irl-source]`-prefixed logging over `obs::log::blog` with URL/credential redaction.

use std::borrow::Cow;

pub const PREFIX: &str = "irl-source";

macro_rules! irl_log {
    ($level:expr, $($arg:tt)*) => {
        $crate::log::emit($level, ::std::format_args!($($arg)*))
    };
}

macro_rules! irl_error {
    ($($arg:tt)*) => { irl_log!(::obs::log::Level::Error, $($arg)*) };
}

macro_rules! irl_warn {
    ($($arg:tt)*) => { irl_log!(::obs::log::Level::Warning, $($arg)*) };
}

macro_rules! irl_info {
    ($($arg:tt)*) => { irl_log!(::obs::log::Level::Info, $($arg)*) };
}

macro_rules! irl_debug {
    ($($arg:tt)*) => { irl_log!(::obs::log::Level::Debug, $($arg)*) };
}

#[doc(hidden)]
pub fn emit(level: obs::log::Level, args: std::fmt::Arguments<'_>) {
    obs::log::blog_prefixed_fmt(level, PREFIX, args);
}

/// Redacted input URL: protocol, hostname and port only (no credentials/path/query).
#[must_use]
pub fn redacted_input_url(url: &std::ffi::CStr) -> String {
    let p = ffmpeg::url_split(url);
    if p.protocol.is_empty() {
        return "<redacted>".to_owned();
    }
    let (ob, cb) = if p.hostname.contains(':') {
        ("[", "]")
    } else {
        ("", "")
    };
    match (!p.hostname.is_empty(), p.port >= 0) {
        (true, true) => format!("{}://{}{}{}:{}", p.protocol, ob, p.hostname, cb, p.port),
        (true, false) => format!("{}://{}{}{}", p.protocol, ob, p.hostname, cb),
        (false, true) => format!("{}://<redacted>:{}", p.protocol, p.port),
        (false, false) => format!("{}://<redacted>", p.protocol),
    }
}

pub fn log_input_url(action: &str, url: &std::ffi::CStr) {
    irl_info!("{action}: {}", redacted_input_url(url));
}

const SENSITIVE_PARAMS: &[&str] = &[
    "passphrase",
    "streamid",
    "secret",
    "password",
    "passwd",
    "token",
    "auth",
    "key",
];

/// Strip URL credentials and sensitive query-parameter values from an FFmpeg log line.
#[must_use]
pub fn redacted_log_line(line: &str) -> String {
    redacted_log_line_cow(line).into_owned()
}

fn redacted_log_line_cow(line: &str) -> Cow<'_, str> {
    match redact_urls(line) {
        Cow::Borrowed(s) => redact_sensitive_params(s),
        Cow::Owned(s) => match redact_sensitive_params(&s) {
            Cow::Borrowed(_) => Cow::Owned(s),
            Cow::Owned(s2) => Cow::Owned(s2),
        },
    }
}

fn redact_urls(line: &str) -> Cow<'_, str> {
    if !line.contains("://") {
        return Cow::Borrowed(line);
    }
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while let Some(rel) = line[i..].find("://") {
        let sep = i + rel;
        let mut start = sep;
        while start > i
            && (bytes[start - 1].is_ascii_alphanumeric()
                || matches!(bytes[start - 1], b'+' | b'-' | b'.'))
        {
            start -= 1;
        }
        if start == sep || !bytes[start].is_ascii_alphabetic() {
            out.push_str(&line[i..sep + 3]);
            i = sep + 3;
            continue;
        }
        let rest = sep + 3;
        let mut end = rest
            + line[rest..]
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '\'' | '"' | '`' | '<' | '>' | '|')
                })
                .unwrap_or(line.len() - rest);
        while end > rest && matches!(bytes[end - 1], b'.' | b',' | b';' | b':' | b'!') {
            end -= 1;
        }
        out.push_str(&line[i..start]);
        out.push_str(&redacted_url_str(&line[start..end]));
        i = end;
    }
    out.push_str(&line[i..]);
    Cow::Owned(out)
}

fn redact_sensitive_params(line: &str) -> Cow<'_, str> {
    if !line.contains('=') {
        return Cow::Borrowed(line);
    }
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while let Some(rel) = line[i..].find('=') {
        let eq = i + rel;
        let mut start = eq;
        while start > i
            && (bytes[start - 1].is_ascii_alphanumeric()
                || matches!(bytes[start - 1], b'_' | b'-' | b'.'))
        {
            start -= 1;
        }
        let at_boundary = start == 0
            || matches!(
                bytes[start - 1],
                b'?' | b'&' | b';' | b' ' | b'\t' | b'\'' | b'"' | b',' | b'(' | b'['
            );
        out.push_str(&line[i..=eq]);
        i = eq + 1;
        if at_boundary
            && SENSITIVE_PARAMS
                .iter()
                .any(|k| k.eq_ignore_ascii_case(&line[start..eq]))
        {
            out.push_str("<redacted>");
            i += line[i..]
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '&' | ';' | '\'' | '"' | '`' | ',' | ')' | ']')
                })
                .unwrap_or(line.len() - i);
        }
    }
    out.push_str(&line[i..]);
    Cow::Owned(out)
}

fn redacted_url_str(url: &str) -> String {
    std::ffi::CString::new(url).map_or_else(|_| "<redacted>".to_owned(), |c| redacted_input_url(&c))
}

/// Route bundled FFmpeg warnings/errors into the OBS log, redacted.
pub fn route_ffmpeg_log() {
    ffmpeg::log::route_to(|level, line| {
        let level = match level {
            ffmpeg::log::Level::Error => obs::log::Level::Error,
            ffmpeg::log::Level::Warning => obs::log::Level::Warning,
            ffmpeg::log::Level::Info => obs::log::Level::Info,
        };
        irl_log!(level, "[ffmpeg] {}", redacted_log_line_cow(line));
    });
}
