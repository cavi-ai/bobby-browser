use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cookie::Cookie;
use futures_util::StreamExt;
use reqwest::header::{self, HeaderMap, HeaderValue};
use reqwest::{Client, StatusCode};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use types::{CommandError, DownloadUrlCommand, ErrorCode, ErrorLayer};
use url::Url;

use crate::eligibility::download_limit_error;
use crate::state::{
    last_modified_validator_key, HttpCookie, HttpStateSnapshot, ResponseStateDelta,
};
use crate::{DestinationPolicy, NetworkPolicy};

#[derive(Clone)]
pub struct DirectHttpExecutor {
    network: NetworkPolicy,
    destinations: DestinationPolicy,
    permits: Arc<Semaphore>,
}

pub struct HttpMeta {
    pub final_url: String,
    pub status: u16,
    pub redirect_chain: Vec<String>,
    pub bytes: u64,
    pub sha256: String,
    pub elapsed_ms: u64,
    pub content_type: String,
}

pub struct HttpDownload {
    pub bytes: Vec<u8>,
    pub filename: String,
    pub media_type: String,
    pub state: ResponseStateDelta,
    pub meta: HttpMeta,
}

struct BoundedResponse {
    url: Url,
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
    state: ResponseStateDelta,
    redirects: Vec<String>,
    elapsed_ms: u64,
}

impl DirectHttpExecutor {
    pub fn new(network: NetworkPolicy) -> Self {
        Self {
            destinations: DestinationPolicy::new(network.clone()),
            permits: Arc::new(Semaphore::new(network.max_concurrent_requests)),
            network,
        }
    }

    pub async fn download(
        &self,
        snapshot: &HttpStateSnapshot,
        command: &DownloadUrlCommand,
    ) -> Result<HttpDownload, CommandError> {
        timeout(
            Duration::from_millis(self.network.request_timeout_ms),
            async {
                let _permit = self
                    .permits
                    .acquire()
                    .await
                    .map_err(|_| transfer_error("HTTP executor is unavailable"))?;
                self.download_permitted(snapshot, command).await
            },
        )
        .await
        .map_err(|_| deadline_error())?
    }

    async fn download_permitted(
        &self,
        snapshot: &HttpStateSnapshot,
        command: &DownloadUrlCommand,
    ) -> Result<HttpDownload, CommandError> {
        if command.max_bytes == 0 || command.max_bytes > self.network.max_download_bytes as u64 {
            return Err(download_limit_error(self.network.max_download_bytes));
        }
        let limit = usize::try_from(command.max_bytes).unwrap_or(usize::MAX);
        let response = self.execute(snapshot, &command.url, limit).await?;
        let media_type = content_type(&response.headers);
        if let Some(expected) = command
            .expected_content_type
            .as_deref()
            .filter(|expected| *expected != media_type)
        {
            return Err(equivalence_error(format!(
                "response content type {media_type} does not match expectedContentType {expected}"
            )));
        }
        let filename = filename(&response.headers, &response.url);
        let meta = response.meta();
        Ok(HttpDownload {
            bytes: response.body,
            filename,
            media_type,
            state: response.state,
            meta,
        })
    }

    async fn execute(
        &self,
        snapshot: &HttpStateSnapshot,
        input: &str,
        limit: usize,
    ) -> Result<BoundedResponse, CommandError> {
        let started = Instant::now();
        let mut current = input.to_owned();
        let mut redirects = Vec::new();
        let mut state = ResponseStateDelta::default();
        for hop in 0..=self.network.max_redirects {
            let destination = self.destinations.resolve_and_validate(&current).await?;
            let url = destination.url().clone();
            redirects.push(journal_safe_url(&url));
            let host = url
                .host_str()
                .ok_or_else(|| policy_error("URL must include a host"))?;
            let chosen = *destination
                .addresses()
                .first()
                .ok_or_else(|| policy_error("destination resolved to no addresses"))?;
            let client = Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .resolve(host, chosen)
                .build()
                .map_err(|_| transfer_error("HTTP client initialization failed"))?;
            let validator_key = validator_url_key(&url);
            let mut allow_validators = true;
            let response = loop {
                let mut request = client
                    .get(url.clone())
                    .header(header::USER_AGENT, &snapshot.user_agent)
                    .header(header::ACCEPT_LANGUAGE, &snapshot.language);
                let cookies = cookie_header(snapshot, &state, &url)?;
                if !cookies.is_empty() {
                    request = request.header(header::COOKIE, cookies);
                }
                let mut sent_conditional = false;
                if let Some(key) = allow_validators
                    .then_some(validator_key.as_deref())
                    .flatten()
                {
                    if let Some(etag) = snapshot
                        .cache_validators
                        .get(key)
                        .and_then(|value| etag_header(value))
                    {
                        request = request.header(header::IF_NONE_MATCH, etag);
                        sent_conditional = true;
                    }
                    if let Some(last_modified) = snapshot
                        .cache_validators
                        .get(&last_modified_validator_key(key))
                        .and_then(|value| valid_last_modified(value))
                    {
                        request = request.header(header::IF_MODIFIED_SINCE, last_modified);
                        sent_conditional = true;
                    }
                }
                let response = request
                    .send()
                    .await
                    .map_err(|_| transfer_error("HTTP request failed"))?;
                bound_headers(response.headers(), self.network.max_header_bytes)?;
                if response.status() == StatusCode::NOT_MODIFIED {
                    if sent_conditional {
                        collect_state(
                            response.headers(),
                            &url,
                            response.status(),
                            snapshot,
                            &mut state,
                        )?;
                        allow_validators = false;
                        continue;
                    }
                    return Err(transfer_error(
                        "HTTP server returned 304 Not Modified without a cached body",
                    ));
                }
                break response;
            };
            collect_state(
                response.headers(),
                &url,
                response.status(),
                snapshot,
                &mut state,
            )?;
            if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                if hop == self.network.max_redirects {
                    return Err(transfer_error("redirect limit exceeded"));
                }
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| transfer_error("redirect location is invalid"))?;
                current = url
                    .join(location)
                    .map_err(|_| transfer_error("redirect location is invalid"))?
                    .to_string();
                continue;
            }
            let status = response.status();
            let headers = response.headers().clone();
            let mut body = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|_| transfer_error("HTTP transfer was interrupted"))?;
                if body.len().saturating_add(chunk.len()) > limit {
                    return Err(too_large(limit));
                }
                body.extend_from_slice(&chunk);
            }
            return Ok(BoundedResponse {
                url,
                status,
                headers,
                body,
                state,
                redirects,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }
        Err(transfer_error("redirect limit exceeded"))
    }
}

impl BoundedResponse {
    fn meta(&self) -> HttpMeta {
        HttpMeta {
            final_url: journal_safe_url(&self.url),
            status: self.status.as_u16(),
            redirect_chain: self.redirects.clone(),
            bytes: self.body.len() as u64,
            sha256: hex::encode(Sha256::digest(&self.body)),
            elapsed_ms: self.elapsed_ms,
            content_type: content_type(&self.headers),
        }
    }
}

fn journal_safe_url(url: &Url) -> String {
    let mut safe = url.clone();
    let _ = safe.set_username("");
    let _ = safe.set_password(None);
    safe.set_query(None);
    safe.set_fragment(None);
    safe.to_string()
}

fn validator_url_key(url: &Url) -> Option<String> {
    if url.query().is_some() || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let mut clean = url.clone();
    clean.set_fragment(None);
    Some(clean.to_string())
}

fn is_valid_etag(value: &str) -> bool {
    let value = value.trim_matches([' ', '\t']);
    let tag = value.strip_prefix("W/").unwrap_or(value);
    tag.strip_prefix('"')
        .and_then(|tag| tag.strip_suffix('"'))
        .is_some_and(|tag| {
            tag.chars()
                .all(|ch| matches!(ch, '!' | '#'..='~' | '\u{0080}'..='\u{00ff}'))
        })
}

fn etag_header(value: &str) -> Option<HeaderValue> {
    let value = value.trim_matches([' ', '\t']);
    if !is_valid_etag(value) {
        return None;
    }
    let bytes: Vec<u8> = value.chars().map(|ch| ch as u8).collect();
    HeaderValue::from_bytes(&bytes).ok()
}

fn valid_last_modified(value: &str) -> Option<&str> {
    let value = value.trim_matches([' ', '\t']);
    httpdate::parse_http_date(value).ok().map(|_| value)
}

fn bound_headers(headers: &HeaderMap, limit: usize) -> Result<(), CommandError> {
    let size = headers
        .iter()
        .map(|(name, value)| name.as_str().len() + value.as_bytes().len() + 4)
        .sum::<usize>();
    if size > limit {
        Err(too_large(limit))
    } else {
        Ok(())
    }
}

fn cookie_header(
    snapshot: &HttpStateSnapshot,
    state: &ResponseStateDelta,
    url: &Url,
) -> Result<String, CommandError> {
    let host = url.host_str().unwrap_or_default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| transfer_error("system clock is invalid"))?
        .as_secs_f64();
    let top_level = Url::parse(&snapshot.current_url)
        .map_err(|_| policy_error("cookie top-level site is invalid"))?;
    let mut jar = BTreeMap::new();
    for cookie in snapshot.cookies.iter().chain(state.cookies.iter()) {
        if cookie
            .expires_unix
            .is_some_and(|expiry| !expiry.is_finite())
        {
            return Err(policy_error("cookie expiry cannot be evaluated safely"));
        }
        let partition = cookie
            .partition_key
            .as_ref()
            .map(|key| (key.top_level_site.clone(), key.has_cross_site_ancestor));
        jar.insert(
            (
                cookie.name.clone(),
                cookie.domain.trim_start_matches('.').to_ascii_lowercase(),
                cookie.path.clone(),
                partition,
            ),
            cookie,
        );
    }
    let mut sent = Vec::new();
    for cookie in jar.into_values() {
        if cookie.expires_unix.is_some_and(|expiry| expiry <= now) {
            continue;
        }
        if cookie.same_site.as_deref().is_some_and(|value| {
            value.eq_ignore_ascii_case("strict") || value.eq_ignore_ascii_case("lax")
        }) && (url.scheme() != top_level.scheme()
            || url.host_str().map(str::to_ascii_lowercase)
                != top_level.host_str().map(str::to_ascii_lowercase))
        {
            return Err(equivalence_error(
                "schemeful SameSite request context cannot be proven equivalent",
            ));
        }
        if cookie
            .same_site
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case("none"))
            && (!cookie.secure || url.scheme() != "https")
        {
            return Err(equivalence_error(
                "SameSite=None cookie requires Secure HTTPS",
            ));
        }
        if cookie.secure && url.scheme() != "https" {
            continue;
        }
        let domain = cookie.domain.trim_start_matches('.');
        let domain_matches = if cookie.host_only {
            host.eq_ignore_ascii_case(domain)
        } else {
            host.eq_ignore_ascii_case(domain)
                || host
                    .to_ascii_lowercase()
                    .ends_with(&format!(".{}", domain.to_ascii_lowercase()))
        };
        let request_path = url.path();
        let path_matches = request_path == cookie.path
            || (request_path.starts_with(&cookie.path)
                && (cookie.path.ends_with('/')
                    || request_path.as_bytes().get(cookie.path.len()) == Some(&b'/')));
        if !domain_matches || !path_matches {
            continue;
        }
        if let Some(source_port) = cookie.source_port {
            let request_port = url.port_or_known_default().map(i64::from);
            if source_port == -1 || request_port != Some(source_port) {
                return Err(equivalence_error(
                    "cookie source port does not match the request URL",
                ));
            }
        }
        if let Some(partition) = &cookie.partition_key {
            let site = Url::parse(&partition.top_level_site)
                .map_err(|_| policy_error("cookie partition cannot be evaluated safely"))?;
            if partition.has_cross_site_ancestor
                || site.scheme() != top_level.scheme()
                || site.host_str() != top_level.host_str()
            {
                continue;
            }
        }
        sent.push(format!("{}={}", cookie.name, cookie.value));
    }
    Ok(sent.join("; "))
}

fn collect_state(
    headers: &HeaderMap,
    url: &Url,
    status: StatusCode,
    snapshot: &HttpStateSnapshot,
    state: &mut ResponseStateDelta,
) -> Result<(), CommandError> {
    for value in headers.get_all(header::SET_COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        let Ok(cookie) = Cookie::parse(raw.to_owned()) else {
            continue;
        };
        if cookie.partitioned() == Some(true) {
            return Err(policy_error(
                "partitioned response cookie cannot be represented safely",
            ));
        }
        if cookie.domain().is_some() {
            return Err(equivalence_error(
                "response Domain cookies require browser fallback",
            ));
        }
        let response_cookie = HttpCookie {
            name: cookie.name().to_owned(),
            value: cookie.value().to_owned(),
            domain: cookie
                .domain()
                .unwrap_or_else(|| url.host_str().unwrap_or_default())
                .to_owned(),
            host_only: cookie.domain().is_none(),
            path: cookie.path().unwrap_or("/").to_owned(),
            secure: cookie.secure().unwrap_or(false),
            http_only: cookie.http_only().unwrap_or(false),
            same_site: cookie.same_site().map(|v| format!("{v:?}")),
            expires_unix: match cookie.max_age() {
                Some(age) if age.is_positive() => Some(
                    cookie::time::OffsetDateTime::now_utc()
                        .saturating_add(age)
                        .unix_timestamp() as f64,
                ),
                // Chromium requires a positive Unix timestamp.
                Some(_) => Some(1.0),
                None => cookie
                    .expires_datetime()
                    .map(|expiry| expiry.unix_timestamp() as f64),
            },
            priority: None,
            source_scheme: Some(
                if url.scheme() == "https" {
                    "Secure"
                } else {
                    "NonSecure"
                }
                .to_owned(),
            ),
            source_port: url.port_or_known_default().map(i64::from),
            partition_key: None,
        };
        state.cookies.retain(|existing| {
            existing.name != response_cookie.name
                || !existing
                    .domain
                    .trim_start_matches('.')
                    .eq_ignore_ascii_case(response_cookie.domain.trim_start_matches('.'))
                || existing.path != response_cookie.path
                || !same_partition(existing, &response_cookie)
        });
        state.cookies.push(response_cookie);
    }
    if let Some(safe_url) = validator_url_key(url) {
        // Encode each opaque ETag byte as the corresponding Unicode code point.
        let etag = headers.get(header::ETAG).and_then(|header| {
            let value: String = header.as_bytes().iter().copied().map(char::from).collect();
            let trimmed = value.trim_matches([' ', '\t']);
            is_valid_etag(trimmed).then(|| trimmed.to_owned())
        });
        let last_modified = headers
            .get(header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .and_then(valid_last_modified)
            .map(str::to_owned);
        let date_key = last_modified_validator_key(&safe_url);
        let date_was_cached = snapshot.cache_validators.contains_key(&date_key);
        let etag_was_cached = snapshot
            .cache_validators
            .get(&safe_url)
            .is_some_and(|value| is_valid_etag(value));
        let complete = status.is_success() && status != StatusCode::PARTIAL_CONTENT;
        for (key, value, was_cached) in [
            (date_key, last_modified, date_was_cached),
            (safe_url, etag, etag_was_cached),
        ] {
            if let Some(value) = value {
                state.cache_validators.insert(key, value);
            } else if complete && (was_cached || state.cache_validators.contains_key(&key)) {
                state.cache_validators.insert(key, String::new());
            }
        }
    }
    Ok(())
}

fn same_partition(left: &HttpCookie, right: &HttpCookie) -> bool {
    match (&left.partition_key, &right.partition_key) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.top_level_site == right.top_level_site
                && left.has_cross_site_ancestor == right.has_cross_site_ancestor
        }
        _ => false,
    }
}

fn content_type(headers: &HeaderMap) -> String {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn filename(headers: &HeaderMap, url: &Url) -> String {
    let supplied = headers
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let parts = v.split(';').map(str::trim).collect::<Vec<_>>();
            parts
                .iter()
                .find_map(|part| {
                    part.strip_prefix("filename*=UTF-8''")
                        .and_then(percent_decode)
                })
                .or_else(|| {
                    parts.iter().find_map(|part| {
                        part.trim()
                            .strip_prefix("filename=")
                            .map(|name| name.trim_matches('"').to_owned())
                    })
                })
        })
        .or_else(|| {
            url.path_segments()
                .and_then(|mut parts| parts.next_back())
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
        });
    supplied
        .and_then(sanitize_filename)
        .unwrap_or_else(|| "download.bin".to_owned())
}

fn percent_decode(input: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(input.len());
    let mut chars = input.as_bytes().iter().copied();
    while let Some(byte) = chars.next() {
        if byte == b'%' {
            let hi = chars.next()?;
            let lo = chars.next()?;
            let hex = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            bytes.push(hex(hi)? * 16 + hex(lo)?);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}

fn sanitize_filename(name: String) -> Option<String> {
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || base
            .strip_prefix("COM")
            .is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"))
        || base
            .strip_prefix("LPT")
            .is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"));
    if name.is_empty()
        || name.len() > 255
        || name == "."
        || name == ".."
        || name.starts_with('/')
        || name.starts_with('\\')
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.ends_with(['.', ' '])
        || reserved
        || name.chars().any(char::is_control)
    {
        None
    } else {
        Some(name)
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod cookie_context_tests {
    use super::*;
    use crate::state::{HttpCookie, HttpStateSnapshot};

    fn snapshot(
        current_url: &str,
        same_site: &str,
        secure: bool,
        source_port: Option<i64>,
    ) -> HttpStateSnapshot {
        HttpStateSnapshot {
            version: 1,
            current_url: current_url.into(),
            cache_validators: BTreeMap::new(),
            user_agent: "test".into(),
            language: "en".into(),
            cookies: vec![HttpCookie {
                name: "sid".into(),
                value: "secret".into(),
                domain: "example.com".into(),
                host_only: true,
                path: "/".into(),
                secure,
                http_only: true,
                same_site: Some(same_site.into()),
                expires_unix: None,
                priority: None,
                source_scheme: None,
                source_port,
                partition_key: None,
            }],
        }
    }

    #[test]
    fn strict_and_lax_fail_closed_across_scheme_or_host() {
        for mode in ["Strict", "Lax"] {
            let state = snapshot("https://example.com/", mode, false, None);
            assert_eq!(
                cookie_header(
                    &state,
                    &ResponseStateDelta::default(),
                    &Url::parse("http://example.com/").unwrap()
                )
                .unwrap_err()
                .code,
                ErrorCode::HttpEquivalenceUnproven
            );
            assert_eq!(
                cookie_header(
                    &state,
                    &ResponseStateDelta::default(),
                    &Url::parse("https://other.example/").unwrap()
                )
                .unwrap_err()
                .code,
                ErrorCode::HttpEquivalenceUnproven
            );
        }
    }

    #[test]
    fn same_host_schemeful_cookie_is_sent_and_source_port_must_match() {
        let state = snapshot("https://example.com/", "Strict", true, Some(443));
        assert_eq!(
            cookie_header(
                &state,
                &ResponseStateDelta::default(),
                &Url::parse("https://example.com/path").unwrap()
            )
            .unwrap(),
            "sid=secret"
        );
        let mismatch = snapshot("https://example.com/", "Lax", true, Some(8443));
        assert_eq!(
            cookie_header(
                &mismatch,
                &ResponseStateDelta::default(),
                &Url::parse("https://example.com/").unwrap()
            )
            .unwrap_err()
            .code,
            ErrorCode::HttpEquivalenceUnproven
        );
    }

    #[test]
    fn same_site_none_requires_secure_https() {
        for (secure, url) in [
            (false, "https://example.com/"),
            (true, "http://example.com/"),
        ] {
            let state = snapshot("https://example.com/", "None", secure, None);
            assert_eq!(
                cookie_header(
                    &state,
                    &ResponseStateDelta::default(),
                    &Url::parse(url).unwrap()
                )
                .unwrap_err()
                .code,
                ErrorCode::HttpEquivalenceUnproven
            );
        }
    }
}

fn error(code: ErrorCode, message: impl Into<String>, retryable: bool) -> CommandError {
    CommandError {
        code,
        message: message.into(),
        layer: ErrorLayer::Network,
        retryable,
    }
}
fn policy_error(message: impl Into<String>) -> CommandError {
    error(ErrorCode::NetworkPolicyDenied, message, false)
}
fn equivalence_error(message: impl Into<String>) -> CommandError {
    error(ErrorCode::HttpEquivalenceUnproven, message, false)
}
fn transfer_error(message: impl Into<String>) -> CommandError {
    error(ErrorCode::HttpTransferFailed, message, true)
}
fn deadline_error() -> CommandError {
    error(
        ErrorCode::DeadlineExceeded,
        "HTTP operation deadline exceeded",
        true,
    )
}
fn too_large(limit: usize) -> CommandError {
    error(
        ErrorCode::HttpResponseTooLarge,
        format!("HTTP response exceeded configured limit of {limit} bytes"),
        false,
    )
}

#[cfg(test)]
mod cache_validator_tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    type TestResponse = (
        &'static str,
        Vec<(&'static str, &'static str)>,
        &'static str,
    );
    type SeenRequest = (String, BTreeMap<String, String>);

    async fn spawn_validator_server(
        responses: Vec<TestResponse>,
    ) -> (String, tokio::task::JoinHandle<Vec<SeenRequest>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let base_url = format!("http://{addr}/resource");
        let handle = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, response_headers, body) in responses {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let read = stream.read(&mut chunk).await.expect("read");
                    if read == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..read]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16 * 1024 {
                        break;
                    }
                }
                let raw = String::from_utf8_lossy(&buf);
                let mut lines = raw.split("\r\n");
                let request_line = lines.next().unwrap_or_default();
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                let mut headers = BTreeMap::new();
                for line in lines {
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
                    }
                }
                seen.push((path, headers));
                let mut response = format!("HTTP/1.1 {status}\r\n");
                for (name, value) in response_headers {
                    response.push_str(&format!("{name}: {value}\r\n"));
                }
                if status.starts_with("304 ") {
                    response.push_str("Connection: close\r\n\r\n");
                } else {
                    response.push_str(&format!(
                        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    ));
                }
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
            }
            seen
        });
        (base_url, handle)
    }

    fn loopback_policy() -> NetworkPolicy {
        NetworkPolicy {
            allow_loopback: true,
            ..NetworkPolicy::default()
        }
    }

    fn snapshot_with_validators(
        url: &str,
        cache_validators: BTreeMap<String, String>,
    ) -> HttpStateSnapshot {
        HttpStateSnapshot {
            version: 1,
            current_url: url.to_owned(),
            cookies: Vec::new(),
            cache_validators,
            user_agent: "test".to_owned(),
            language: "en-US".to_owned(),
        }
    }

    fn command(url: &str) -> DownloadUrlCommand {
        DownloadUrlCommand {
            url: url.to_owned(),
            expected_content_type: None,
            max_bytes: 1024,
            save_as: None,
        }
    }

    #[tokio::test]
    async fn etag_and_last_modified_are_stored_and_sent_separately() {
        let etag = "\"v1\"";
        let last_modified = "Wed, 21 Oct 2015 07:28:00 GMT";
        let (url, server) = spawn_validator_server(vec![
            (
                "200 OK",
                vec![("ETag", etag), ("Last-Modified", last_modified)],
                "ok",
            ),
            (
                "200 OK",
                vec![("ETag", etag), ("Last-Modified", last_modified)],
                "ok",
            ),
        ])
        .await;
        let executor = DirectHttpExecutor::new(loopback_policy());

        let first = executor
            .download(
                &snapshot_with_validators(&url, BTreeMap::new()),
                &command(&url),
            )
            .await
            .expect("first download");
        assert_eq!(
            first.state.cache_validators.get(&url).map(String::as_str),
            Some(etag),
            "ETag must not be overwritten by Last-Modified"
        );
        assert_eq!(
            first
                .state
                .cache_validators
                .get(&last_modified_validator_key(&url))
                .map(String::as_str),
            Some(last_modified),
            "Last-Modified must be stored under its own key"
        );

        executor
            .download(
                &snapshot_with_validators(&url, first.state.cache_validators),
                &command(&url),
            )
            .await
            .expect("second download");

        let seen = server.await.expect("server join");
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[1].1.get("if-none-match").map(String::as_str),
            Some(etag)
        );
        assert_eq!(
            seen[1].1.get("if-modified-since").map(String::as_str),
            Some(last_modified)
        );
    }

    #[tokio::test]
    async fn last_modified_only_is_sent_in_if_modified_since_only() {
        let last_modified = "Wed, 21 Oct 2015 07:28:00 GMT";
        let (url, server) = spawn_validator_server(vec![
            ("200 OK", vec![("Last-Modified", last_modified)], "ok"),
            ("200 OK", vec![("Last-Modified", last_modified)], "ok"),
        ])
        .await;
        let executor = DirectHttpExecutor::new(loopback_policy());

        let first = executor
            .download(
                &snapshot_with_validators(&url, BTreeMap::new()),
                &command(&url),
            )
            .await
            .expect("first download");
        assert!(
            !first.state.cache_validators.contains_key(&url),
            "Last-Modified must not occupy the ETag key"
        );
        assert_eq!(
            first
                .state
                .cache_validators
                .get(&last_modified_validator_key(&url))
                .map(String::as_str),
            Some(last_modified)
        );

        executor
            .download(
                &snapshot_with_validators(&url, first.state.cache_validators),
                &command(&url),
            )
            .await
            .expect("second download");

        let seen = server.await.expect("server join");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].1.get("if-none-match"), None);
        assert_eq!(
            seen[1].1.get("if-modified-since").map(String::as_str),
            Some(last_modified)
        );
    }

    #[tokio::test]
    async fn conditional_not_modified_retries_unconditionally_and_returns_body() {
        let etag = "\"v1\"";
        let last_modified = "Wed, 21 Oct 2015 07:28:00 GMT";
        let (url, server) = spawn_validator_server(vec![
            (
                "304 Not Modified",
                vec![("Set-Cookie", "sid=rotated; Path=/")],
                "",
            ),
            (
                "200 OK",
                vec![("ETag", etag), ("Last-Modified", last_modified)],
                "fresh",
            ),
        ])
        .await;
        let executor = DirectHttpExecutor::new(loopback_policy());
        let validators = BTreeMap::from([
            (url.clone(), etag.to_owned()),
            (last_modified_validator_key(&url), last_modified.to_owned()),
        ]);

        let result = executor
            .download(&snapshot_with_validators(&url, validators), &command(&url))
            .await
            .expect("retry should return full body");
        assert_eq!(result.bytes, b"fresh");
        assert_eq!(result.meta.status, 200);
        assert!(result
            .state
            .cookies
            .iter()
            .any(|cookie| cookie.name == "sid" && cookie.value == "rotated"));

        let seen = server.await.expect("server join");
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[0].1.get("if-none-match").map(String::as_str),
            Some(etag)
        );
        assert_eq!(
            seen[0].1.get("if-modified-since").map(String::as_str),
            Some(last_modified)
        );
        assert_eq!(seen[1].1.get("if-none-match"), None);
        assert_eq!(seen[1].1.get("if-modified-since"), None);
        assert_eq!(
            seen[1].1.get("cookie").map(String::as_str),
            Some("sid=rotated")
        );
    }

    #[tokio::test]
    async fn conditional_retry_honors_cookie_max_age_over_expires() {
        let (url, server) = spawn_validator_server(vec![
            (
                "304 Not Modified",
                vec![(
                    "Set-Cookie",
                    "sid=; Max-Age=0; Expires=Wed, 21 Oct 2099 07:28:00 GMT; Path=/",
                )],
                "",
            ),
            ("200 OK", vec![], "fresh"),
        ])
        .await;
        let executor = DirectHttpExecutor::new(loopback_policy());
        let snapshot =
            snapshot_with_validators(&url, BTreeMap::from([(url.clone(), "\"v1\"".into())]));
        let result = executor
            .download(&snapshot, &command(&url))
            .await
            .expect("retry should return full body");

        let seen = server.await.expect("server join");
        assert_eq!(seen[1].1.get("cookie"), None);
        let expiry = result.state.cookies[0]
            .expires_unix
            .expect("deletion expiry");
        let now = cookie::time::OffsetDateTime::now_utc().unix_timestamp() as f64;
        assert!(expiry > 0.0 && expiry < now);
    }

    #[tokio::test]
    async fn complete_response_removes_etag_missing_after_conditional_retry() {
        let last_modified = "Wed, 21 Oct 2015 07:28:00 GMT";
        let (url, server) = spawn_validator_server(vec![
            ("304 Not Modified", vec![("ETag", "\"v1\"")], ""),
            ("200 OK", vec![("Last-Modified", last_modified)], "fresh"),
        ])
        .await;
        let executor = DirectHttpExecutor::new(loopback_policy());
        let snapshot =
            snapshot_with_validators(&url, BTreeMap::from([(url.clone(), "\"v1\"".into())]));
        let result = executor
            .download(&snapshot, &command(&url))
            .await
            .expect("retry should return full body");

        let seen = server.await.expect("server join");
        assert_eq!(seen[1].1.get("if-none-match"), None);
        assert_eq!(
            result.state.cache_validators.get(&url).map(String::as_str),
            Some("")
        );
        assert_eq!(
            result
                .state
                .cache_validators
                .get(&last_modified_validator_key(&url))
                .map(String::as_str),
            Some(last_modified)
        );
    }

    #[tokio::test]
    async fn malformed_last_modified_is_neither_sent_nor_stored() {
        let (url, server) =
            spawn_validator_server(vec![("200 OK", vec![("Last-Modified", "yesterday")], "ok")])
                .await;
        let key = last_modified_validator_key(&url);
        let snapshot =
            snapshot_with_validators(&url, BTreeMap::from([(key.clone(), "yesterday".into())]));
        let result = DirectHttpExecutor::new(loopback_policy())
            .download(&snapshot, &command(&url))
            .await
            .expect("download");

        let seen = server.await.expect("server join");
        assert_eq!(seen[0].1.get("if-modified-since"), None);
        assert!(result
            .state
            .cache_validators
            .get(&key)
            .is_none_or(String::is_empty));
    }

    #[tokio::test]
    async fn opaque_etag_is_replayed_with_the_same_wire_bytes() {
        let etag = "\"café\"";
        let (url, server) = spawn_validator_server(vec![
            ("200 OK", vec![("ETag", etag)], "ok"),
            ("200 OK", vec![("ETag", etag)], "ok"),
        ])
        .await;
        let executor = DirectHttpExecutor::new(loopback_policy());
        let first = executor
            .download(
                &snapshot_with_validators(&url, BTreeMap::new()),
                &command(&url),
            )
            .await
            .expect("first download");
        executor
            .download(
                &snapshot_with_validators(&url, first.state.cache_validators),
                &command(&url),
            )
            .await
            .expect("second download");

        let seen = server.await.expect("server join");
        assert_eq!(
            seen[1].1.get("if-none-match").map(String::as_str),
            Some(etag)
        );
    }

    #[tokio::test]
    async fn persistent_not_modified_returns_error_instead_of_empty_download() {
        let etag = "\"v1\"";
        let (url, server) = spawn_validator_server(vec![
            ("304 Not Modified", vec![], ""),
            ("304 Not Modified", vec![], ""),
        ])
        .await;
        let executor = DirectHttpExecutor::new(loopback_policy());
        let validators = BTreeMap::from([(url.clone(), etag.to_owned())]);

        let error = match executor
            .download(&snapshot_with_validators(&url, validators), &command(&url))
            .await
        {
            Ok(_) => panic!("304 must not succeed with an empty download"),
            Err(error) => error,
        };
        assert_eq!(error.code, ErrorCode::HttpTransferFailed);
        assert!(
            error.message.contains("304"),
            "unexpected error message: {}",
            error.message
        );

        let seen = server.await.expect("server join");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].1.get("if-none-match"), None);
    }

    #[tokio::test]
    async fn query_bearing_urls_skip_validator_storage_and_do_not_collide_with_base_path() {
        let etag = "\"pdf-v1\"";
        let last_modified = "Wed, 21 Oct 2015 07:28:00 GMT";
        let (base_url, server) = spawn_validator_server(vec![
            (
                "200 OK",
                vec![("ETag", etag), ("Last-Modified", last_modified)],
                "pdf",
            ),
            ("200 OK", vec![], "base"),
        ])
        .await;
        let query_url = format!("{base_url}?format=pdf");
        let executor = DirectHttpExecutor::new(loopback_policy());

        let first = executor
            .download(
                &snapshot_with_validators(&query_url, BTreeMap::new()),
                &command(&query_url),
            )
            .await
            .expect("query download");
        assert!(
            first.state.cache_validators.is_empty(),
            "query-bearing URLs must not store validators under the base path"
        );

        let mut seeded = BTreeMap::from([
            (base_url.clone(), "\"base-v1\"".to_owned()),
            (
                last_modified_validator_key(&base_url),
                last_modified.to_owned(),
            ),
        ]);
        seeded.extend(first.state.cache_validators);
        executor
            .download(
                &snapshot_with_validators(&query_url, seeded),
                &command(&query_url),
            )
            .await
            .expect("second query download");

        let seen = server.await.expect("server join");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].0, "/resource?format=pdf");
        assert_eq!(seen[1].0, "/resource?format=pdf");
        assert_eq!(seen[1].1.get("if-none-match"), None);
        assert_eq!(seen[1].1.get("if-modified-since"), None);
    }

    #[tokio::test]
    async fn invalid_etags_and_legacy_dates_are_not_sent_in_if_none_match() {
        let (url, server) = spawn_validator_server(vec![
            ("200 OK", vec![("ETag", "*")], "ok"),
            (
                "200 OK",
                vec![("ETag", "Wed, 21 Oct 2015 07:28:00 GMT")],
                "ok",
            ),
            ("200 OK", vec![], "ok"),
        ])
        .await;
        let executor = DirectHttpExecutor::new(loopback_policy());

        for bad in ["*", "Wed, 21 Oct 2015 07:28:00 GMT"] {
            let result = executor
                .download(
                    &snapshot_with_validators(
                        &url,
                        BTreeMap::from([(url.clone(), bad.to_owned())]),
                    ),
                    &command(&url),
                )
                .await
                .expect("download");
            assert!(
                !result.state.cache_validators.contains_key(&url),
                "invalid ETag {bad:?} must not be stored"
            );
        }

        executor
            .download(
                &snapshot_with_validators(
                    &url,
                    BTreeMap::from([(url.clone(), "Wed, 21 Oct 2015 07:28:00 GMT".to_owned())]),
                ),
                &command(&url),
            )
            .await
            .expect("legacy date download");

        let seen = server.await.expect("server join");
        assert_eq!(seen.len(), 3);
        for (_, headers) in seen {
            assert_eq!(headers.get("if-none-match"), None);
        }
    }

    #[test]
    fn valid_etag_syntax_accepts_quoted_and_weak_tags_only() {
        assert!(is_valid_etag("\"v1\""));
        assert!(is_valid_etag("\"\""));
        assert!(is_valid_etag("W/\"v1\""));
        assert!(is_valid_etag("\"v1-\u{00e9}\""));
        assert!(!is_valid_etag("w/\"v1\""));
        assert!(!is_valid_etag("*"));
        assert!(!is_valid_etag("\""));
        assert!(!is_valid_etag("\"a\", \"b\""));
        assert!(!is_valid_etag("\"a b\""));
        assert!(!is_valid_etag("\"a\nb\""));
        assert!(!is_valid_etag("\"a\rb\""));
        assert!(!is_valid_etag("\"a\x7fb\""));
        assert!(!is_valid_etag("Wed, 21 Oct 2015 07:28:00 GMT"));
        assert!(!is_valid_etag("fixture-v1"));
    }
}
