//! FFmpeg demuxer option table and provider URL-recheck backoff schedule.

use crate::consts;

fn has_scheme(url: &str, scheme: &str) -> bool {
    url.strip_prefix(scheme)
        .is_some_and(|rest| rest.starts_with("://"))
}

fn parse_extra(extra: &str) -> impl Iterator<Item = (&str, &str)> {
    extra
        .split(' ')
        .filter(|tok| !tok.is_empty())
        .filter_map(|tok| tok.split_once('='))
}

/// Ordered `(key, value)` demuxer options for `av_dict_set`; later entries
/// override earlier ones, and the user's `extra` options come last.
pub fn demuxer_options(url: &str, extra: Option<&str>, fast_probe: bool) -> Vec<(String, String)> {
    let probe = if fast_probe {
        consts::PROBE_FAST
    } else {
        consts::PROBE_FULL
    }
    .to_string();
    let bytes = (consts::NETWORK_BUFFER_MB * 1024 * 1024).to_string();

    let mut opts: Vec<(String, String)> = [
        ("probesize", probe.as_str()),
        ("analyzeduration", probe.as_str()),
        ("fflags", "+genpts"),
        ("merge_pmt_versions", "1"),
        ("overrun_nonfatal", "1"),
        ("rtmp_live", "live"),
        ("tcp_nodelay", "1"),
        ("reconnect", "1"),
        ("reconnect_streamed", "1"),
        ("reconnect_on_network_error", "1"),
        ("tls_verify", "0"),
        ("recv_buffer_size", bytes.as_str()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();

    opts.push(("rtmp_buffer".to_owned(), consts::RTMP_BUFFER_MS.to_string()));
    if !has_scheme(url, "rist") {
        opts.push(("buffer_size".to_owned(), bytes));
    }
    if has_scheme(url, "srt") {
        opts.push(("latency".to_owned(), consts::SRT_LATENCY_US.to_string()));
    }
    if let Some(extra) = extra {
        opts.extend(parse_extra(extra).map(|(k, v)| (k.to_owned(), v.to_owned())));
    }
    opts
}

/// Whether `url` / `extra` waits to be called (listener or rendezvous mode),
/// in which case the I/O stall timeout must not fire before a peer connects.
pub fn awaits_caller(url: &str, extra: Option<&str>) -> bool {
    let in_query = url.split_once('?').is_some_and(|(_, q)| {
        q.contains("mode=listener") || q.contains("mode=rendezvous") || q.contains("listen=1")
    });
    let in_extra = extra.is_some_and(|e| {
        parse_extra(e).any(|(k, v)| {
            (k == "mode" && (v == "listener" || v == "rendezvous")) || (k == "listen" && v == "1")
        })
    });
    in_query || in_extra
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Outage {
    next_ms: u64,
    interval_ms: u64,
}

/// Schedules provider URL rechecks for an offline source without hammering the
/// provider or restarting a live connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UrlRecheck {
    frames: i64,
    outage: Option<Outage>,
}

impl UrlRecheck {
    /// Poll with the current decoded frame count; returns `true` when it is
    /// time to ask the provider for a fresh URL.
    pub fn poll(&mut self, now_ms: u64, frames: i64) -> bool {
        let arriving = frames > self.frames;
        self.frames = frames;
        if arriving {
            self.outage = None;
            return false;
        }
        let outage = self.outage.get_or_insert(Outage {
            next_ms: now_ms + consts::PROVIDER_RECHECK_FIRST_MS,
            interval_ms: consts::PROVIDER_RECHECK_MS,
        });
        if now_ms < outage.next_ms {
            return false;
        }
        outage.next_ms = now_ms + outage.interval_ms;
        true
    }

    /// Back off when the provider returned a different URL while still offline.
    pub fn url_changed(&mut self) {
        if let Some(outage) = &mut self.outage {
            outage.interval_ms = (outage.interval_ms * 2).min(consts::PROVIDER_RECHECK_MAX_MS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(opts: &'a [(String, String)], key: &str) -> Option<&'a str> {
        opts.iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn demuxer_options_cover_protocols_and_overrides() {
        let srt = demuxer_options("srt://h:1234", Some("latency=500000 tls_verify=1"), true);
        assert_eq!(find(&srt, "probesize"), Some("1000000"));
        assert_eq!(find(&srt, "latency"), Some("500000"));
        assert_eq!(find(&srt, "tls_verify"), Some("1"));
        assert!(!srt.iter().any(|(_, v)| v.contains("discardcorrupt")));

        let rist = demuxer_options("rist://h:1234", None, false);
        assert_eq!(find(&rist, "buffer_size"), None);
        assert_eq!(find(&rist, "recv_buffer_size"), Some("2097152"));
    }

    #[test]
    fn awaits_caller_checks_query_and_extra_only() {
        assert!(awaits_caller("srt://0.0.0.0:9000?mode=listener", None));
        assert!(awaits_caller("srt://0.0.0.0:9000", Some("mode=rendezvous")));
        assert!(!awaits_caller("srt://host:9000/mode=listener", None));
    }

    #[test]
    fn url_recheck_backs_off_on_change_and_resets_on_frames() {
        let mut r = UrlRecheck::default();
        assert!(!r.poll(0, 0));
        assert!(!r.poll(29_999, 0));
        assert!(r.poll(30_000, 0));
        r.url_changed();
        let second = 30_000 + consts::PROVIDER_RECHECK_MS;
        assert!(r.poll(second, 0));
        assert!(!r.poll(second + consts::PROVIDER_RECHECK_MS, 0));
        assert!(r.poll(second + 2 * consts::PROVIDER_RECHECK_MS, 0));
        assert!(!r.poll(500_000, 10));
        assert!(!r.poll(520_000, 10));
    }
}
