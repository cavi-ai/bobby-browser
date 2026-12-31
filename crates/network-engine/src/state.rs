use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HttpCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub host_only: bool,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: Option<String>,
    pub expires_unix: Option<f64>,
    pub priority: Option<String>,
    pub source_scheme: Option<String>,
    pub source_port: Option<i64>,
    pub partition_key: Option<HttpCookiePartitionKey>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HttpCookiePartitionKey {
    pub top_level_site: String,
    pub has_cross_site_ancestor: bool,
}

pub const LAST_MODIFIED_VALIDATOR_PREFIX: &str = "last-modified:";

/// Returns the `cache_validators` key for a URL's `Last-Modified` header,
/// keeping it separate from the `ETag` stored under `url`.
pub fn last_modified_validator_key(url: &str) -> String {
    format!("{LAST_MODIFIED_VALIDATOR_PREFIX}{url}")
}

pub struct HttpStateSnapshot {
    pub version: u64,
    pub current_url: String,
    pub cookies: Vec<HttpCookie>,
    /// Cached validators keyed by `url` for `ETag` and
    /// `last-modified:<url>` for `Last-Modified`.
    pub cache_validators: BTreeMap<String, String>,
    pub user_agent: String,
    pub language: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ResponseStateDelta {
    pub cookies: Vec<HttpCookie>,
    /// Cached validators keyed by `url` for `ETag` and
    /// `last-modified:<url>` for `Last-Modified`. Empty values remove entries.
    pub cache_validators: BTreeMap<String, String>,
}
