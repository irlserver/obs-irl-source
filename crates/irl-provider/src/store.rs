//! Atomic per-provider JSON state persistence (`<state_dir>/<provider_id>.json`).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::protocol::{Ingest, OidcEndpoints, ProviderDoc, valid_provider_id};

const TMP_SUFFIX: &str = ".tmp";

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Stored {
    pub base_url: String,
    pub doc: ProviderDoc,
    pub oidc: OidcEndpoints,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub ingests: Vec<Ingest>,
}

fn path_for(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

fn tmp_path_for(dir: &Path, id: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{id}.json.{}-{n}{TMP_SUFFIX}", std::process::id()))
}

fn parse(raw: &str) -> Option<Stored> {
    let stored: Stored = serde_json::from_str(raw).ok()?;
    valid_provider_id(&stored.doc.id).then_some(stored)
}

pub(crate) fn load_all(dir: &Path) -> Vec<Stored> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != "json" {
                return None;
            }
            let stem = path.file_stem()?.to_str()?;
            let stored = parse(&fs::read_to_string(&path).ok()?)?;
            (stored.doc.id == stem).then_some(stored)
        })
        .collect()
}

pub(crate) fn save(dir: &Path, stored: &Stored) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = path_for(dir, &stored.doc.id);
    let json = serde_json::to_string_pretty(stored).map_err(std::io::Error::other)?;
    let tmp = tmp_path_for(dir, &stored.doc.id);
    let mut file = create_private(&tmp)?;
    file.write_all(json.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &path)
}

pub(crate) fn remove(dir: &Path, id: &str) {
    let prefix = format!("{id}.json.");
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let is_tmp = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(TMP_SUFFIX));
            if is_tmp {
                let _ = fs::remove_file(&path);
            }
        }
    }
    let _ = fs::remove_file(path_for(dir, id));
}

#[cfg(unix)]
fn create_private(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private(path: &Path) -> std::io::Result<fs::File> {
    fs::File::create(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_save_load_and_remove() {
        let dir = std::env::temp_dir().join(format!("irl-provider-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let stored = Stored {
            base_url: "https://a.test".into(),
            doc: ProviderDoc {
                protocol_version: 1,
                id: "acme".into(),
                name: "Acme".into(),
                issuer: "https://a.test".into(),
                client_id: Some("cid".into()),
                scope: "openid".into(),
                ingests_endpoint: "https://a.test/ingests".into(),
                min_plugin_version: None,
            },
            oidc: OidcEndpoints {
                authorization_endpoint: "https://a.test/auth".into(),
                token_endpoint: "https://a.test/token".into(),
                registration_endpoint: None,
                revocation_endpoint: None,
            },
            client_id: Some("cid".into()),
            refresh_token: Some("rt".into()),
            ingests: Vec::new(),
        };
        save(&dir, &stored).unwrap();
        assert_eq!(load_all(&dir), vec![stored]);
        remove(&dir, "acme");
        assert!(load_all(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
