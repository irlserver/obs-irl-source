//! Provider catalog (`providers.json`) parsing and ordering.

use std::fmt;

use serde::Deserialize;

use crate::protocol::normalize_base_url;

/// One provider offered in the dropdown before sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    pub name: String,
    pub base_url: String,
    pub priority: u32,
}

/// Validated provider catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Catalog {
    providers: Vec<CatalogEntry>,
    allow_custom: bool,
}

impl Catalog {
    /// Highest priority first; ties preserve input order.
    pub fn new(mut providers: Vec<CatalogEntry>, allow_custom: bool) -> Self {
        providers.sort_by_key(|p| std::cmp::Reverse(p.priority));
        Self {
            providers,
            allow_custom,
        }
    }

    /// Parse and validate a `providers.json` document.
    pub fn parse(json: &str) -> Result<Self, CatalogError> {
        let raw: RawCatalog = serde_json::from_str(json)?;
        let mut providers = Vec::with_capacity(raw.providers.len());
        for (index, entry) in raw.providers.into_iter().enumerate() {
            let name = entry.name.trim().to_owned();
            if name.is_empty() {
                return Err(CatalogError::EmptyName { index });
            }
            let Some(base_url) = normalize_base_url(&entry.base_url) else {
                return Err(CatalogError::BadBaseUrl {
                    name,
                    base_url: entry.base_url,
                });
            };
            if providers
                .iter()
                .any(|p: &CatalogEntry| p.base_url == base_url)
            {
                return Err(CatalogError::DuplicateBaseUrl { base_url });
            }
            providers.push(CatalogEntry {
                name,
                base_url,
                priority: entry.priority,
            });
        }
        Ok(Self::new(providers, raw.allow_custom))
    }

    pub fn providers(&self) -> &[CatalogEntry] {
        &self.providers
    }

    pub fn allow_custom(&self) -> bool {
        self.allow_custom
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCatalog {
    providers: Vec<RawEntry>,
    #[serde(default)]
    allow_custom: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    name: String,
    base_url: String,
    #[serde(default)]
    priority: u32,
}

#[derive(Debug)]
pub enum CatalogError {
    Json(serde_json::Error),
    EmptyName { index: usize },
    BadBaseUrl { name: String, base_url: String },
    DuplicateBaseUrl { base_url: String },
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(e) => write!(f, "not a valid provider catalog: {e}"),
            Self::EmptyName { index } => write!(f, "provider #{} has no name", index + 1),
            Self::BadBaseUrl { name, base_url } => {
                write!(f, "provider {name:?} has an invalid base_url {base_url:?}")
            }
            Self::DuplicateBaseUrl { base_url } => {
                write!(f, "base_url {base_url:?} is listed twice")
            }
        }
    }
}

impl std::error::Error for CatalogError {}

impl From<serde_json::Error> for CatalogError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}
