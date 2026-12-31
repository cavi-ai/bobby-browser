use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::RwLock;

const DEFAULT_CAPACITY: usize = 512;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarEntry {
    pub url: String,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect_url: Option<String>,
    pub started_unix_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transfer_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_text: Option<String>,
}

/// Bounded per-page network recorder backing the `network_log` primitive.
/// Each worker keeps one; the oldest entries drop past capacity.
pub struct HarRecorder {
    entries: RwLock<VecDeque<(Option<String>, HarEntry)>>,
    pub(crate) pending: RwLock<HashMap<String, (HarEntry, f64)>>,
    export_started_at: OnceLock<f64>,
    context_exports: std::sync::Mutex<HashMap<String, f64>>,
    capacity: usize,
}

impl Default for HarRecorder {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }
}

impl HarRecorder {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: RwLock::new(VecDeque::with_capacity(capacity)),
            pending: RwLock::default(),
            export_started_at: OnceLock::new(),
            context_exports: std::sync::Mutex::new(HashMap::new()),
            capacity,
        }
    }

    pub async fn record(&self, entry: HarEntry) {
        self.record_for(None, entry).await;
    }

    pub async fn record_for(&self, context: Option<String>, entry: HarEntry) {
        let mut entries = self.entries.write().await;
        if entries.len() >= self.capacity {
            entries.pop_front();
        }
        entries.push_back((context, entry));
    }

    pub async fn take(&self, clear: bool) -> Vec<HarEntry> {
        if clear {
            let mut entries = self.entries.write().await;
            entries.drain(..).map(|(_, entry)| entry).collect()
        } else {
            self.entries
                .read()
                .await
                .iter()
                .map(|(_, entry)| entry.clone())
                .collect()
        }
    }

    pub(crate) fn start_export(&self) -> (f64, bool) {
        let mut started = false;
        let since = self.export_started_at.get_or_init(|| {
            started = true;
            now_unix_ms()
        });
        (*since, started)
    }

    pub(crate) fn exports_request(&self, started_unix_ms: f64) -> bool {
        self.export_started_at
            .get()
            .is_some_and(|since| started_unix_ms >= *since)
    }

    pub fn start_export_for(&self, context: &str) -> (f64, bool) {
        let mut exports = self
            .context_exports
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(&since) = exports.get(context) {
            return (since, false);
        }
        let since = now_unix_ms();
        exports.insert(context.to_owned(), since);
        (since, true)
    }

    pub fn remove_export_for(&self, context: &str) {
        self.context_exports
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(context);
    }

    pub fn exports_request_for(&self, context: Option<&str>, started_unix_ms: f64) -> bool {
        let Some(context) = context else {
            return false;
        };
        self.context_exports
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(context)
            .is_some_and(|since| started_unix_ms >= *since)
    }

    pub fn request_url_for(
        &self,
        context: Option<&str>,
        raw: &str,
        started_unix_ms: f64,
    ) -> String {
        if self.exports_request_for(context, started_unix_ms) {
            raw.to_owned()
        } else {
            diagnostic_url(raw).unwrap_or_default()
        }
    }

    pub(crate) async fn take_since(&self, clear: bool, since: f64) -> Vec<HarEntry> {
        self.take_since_filtered(clear, since, None).await
    }

    pub async fn take_since_for(&self, clear: bool, since: f64, context: &str) -> Vec<HarEntry> {
        self.take_since_filtered(clear, since, Some(context)).await
    }

    async fn take_since_filtered(
        &self,
        clear: bool,
        since: f64,
        context: Option<&str>,
    ) -> Vec<HarEntry> {
        let matches = |entry_context: &Option<String>, entry: &HarEntry| {
            entry.started_unix_ms >= since
                && context.is_none_or(|target| entry_context.as_deref() == Some(target))
        };
        let mut captured = Vec::new();
        if clear {
            self.entries.write().await.retain(|(entry_context, entry)| {
                if matches(entry_context, entry) {
                    captured.push(entry.clone());
                    false
                } else {
                    true
                }
            });
        } else {
            captured.extend(
                self.entries
                    .read()
                    .await
                    .iter()
                    .filter(|(entry_context, entry)| matches(entry_context, entry))
                    .map(|(_, entry)| entry.clone()),
            );
        }
        captured
    }

    pub async fn activity<'a>(
        &self,
        contexts: Option<&[String]>,
        pending: impl Iterator<Item = &'a HarEntry> + Send,
        since: f64,
    ) -> types::Evidence {
        let entries = self.entries.read().await;
        let mut recent = pending
            .filter(|entry| entry.started_unix_ms >= since)
            .map(|entry| (entry, true))
            .collect::<Vec<_>>();
        recent.extend(
            entries
                .iter()
                .filter(|(context, entry)| {
                    entry.started_unix_ms >= since
                        && contexts.is_none_or(|contexts| {
                            context
                                .as_ref()
                                .is_some_and(|context| contexts.contains(context))
                        })
                })
                .map(|(_, entry)| (entry, false)),
        );
        recent.sort_by(|(a, pending_a), (b, pending_b)| {
            pending_b
                .cmp(pending_a)
                .then_with(|| b.started_unix_ms.total_cmp(&a.started_unix_ms))
        });
        let requests = recent
            .into_iter()
            .filter_map(|(entry, pending)| {
                Some(types::NetworkRequestSummary {
                    method: entry.method.clone(),
                    url: Some(diagnostic_url(&entry.url)?),
                    status: entry.status,
                    pending,
                })
            })
            .take(16)
            .collect();
        types::Evidence::NetworkActivity { requests }
    }
}

fn now_unix_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1000.0
}

pub(crate) fn diagnostic_url(raw: &str) -> Option<String> {
    let mut url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    Some(url.into())
}

fn iso_8601_from_unix_ms(unix_ms: f64) -> String {
    let millis = if unix_ms.is_finite() {
        unix_ms.round() as i64
    } else {
        0
    };
    types::WireTimestamp::from_millisecond(millis)
        .unwrap_or_else(|_| types::WireTimestamp::from_second(0).expect("valid epoch"))
        .rfc3339_millis()
}

pub fn har_document(entries: &[HarEntry], page_url: &str) -> Value {
    let items: Vec<Value> = entries
        .iter()
        .map(|entry| {
            let started_date_time = iso_8601_from_unix_ms(entry.started_unix_ms);
            json!({
                "startedDateTime": started_date_time,
                "time": entry.elapsed_ms.unwrap_or(0.0),
                "request": {"method": entry.method, "url": entry.url, "httpVersion": "HTTP/1.1", "headers": [], "queryString": [], "cookies": [], "headersSize": -1, "bodySize": -1},
                "response": {
                    "status": entry.status.unwrap_or(0),
                    "statusText": entry.status_text.as_deref().or(entry.error_text.as_deref()).unwrap_or_default(),
                    "httpVersion": "HTTP/1.1",
                    "headers": [],
                    "cookies": [],
                    "content": {"size": entry.transfer_bytes.unwrap_or(0), "mimeType": entry.mime_type.as_deref().unwrap_or_default()},
                    "redirectURL": entry.redirect_url.as_deref().unwrap_or_default(),
                    "headersSize": -1,
                    "bodySize": entry.transfer_bytes.map(|bytes| bytes as i64).unwrap_or(-1),
                },
                "cache": {},
                "timings": {"send": 0, "wait": entry.elapsed_ms.unwrap_or(0.0), "receive": 0},
            })
        })
        .collect();
    let mut document = json!({
        "log": {
            "version": "1.2",
            "creator": {"name": "bobby-browser", "version": env!("CARGO_PKG_VERSION")},
            "pages": [{"startedDateTime": iso_8601_from_unix_ms(entries.first().map_or(0.0, |entry| entry.started_unix_ms)), "id": "page-1", "title": page_url, "pageTimings": {}}],
            "entries": [],
        }
    });
    // json! serializes expression values by reference. Move the completed
    // entry tree into the wrapper instead of serializing a second owned copy.
    document["log"]["entries"] = Value::Array(items);
    document
}

#[cfg(test)]
mod tests {
    use super::{har_document, HarEntry, HarRecorder};

    fn entry(url: &str, started_unix_ms: f64) -> HarEntry {
        HarEntry {
            url: url.into(),
            method: "GET".into(),
            status: Some(200),
            status_text: Some("OK".into()),
            redirect_url: None,
            started_unix_ms,
            elapsed_ms: Some(12.0),
            transfer_bytes: Some(3),
            mime_type: Some("text/plain".into()),
            error_text: None,
        }
    }

    #[test]
    fn request_url_for_scopes_export_per_context_and_cleans_up() {
        let recorder = HarRecorder::default();
        assert_eq!(
            recorder.request_url_for(
                Some("ctx-a"),
                "https://user:pass@example.test/api?token=1#frag",
                10.0
            ),
            "https://example.test/api"
        );
        assert_eq!(
            recorder.request_url_for(Some("ctx-a"), "data:text/plain,secret", 10.0),
            ""
        );

        let (since_a, started_a) = recorder.start_export_for("ctx-a");
        assert!(started_a);
        assert!(!recorder.start_export_for("ctx-a").1);
        assert_eq!(
            recorder.request_url_for(
                Some("ctx-a"),
                "https://example.test/api?token=1",
                since_a - 1.0
            ),
            "https://example.test/api"
        );
        assert_eq!(
            recorder.request_url_for(Some("ctx-a"), "https://example.test/api?token=2", since_a),
            "https://example.test/api?token=2"
        );
        // Exporting ctx-a must NOT enable raw capture for ctx-b or None.
        assert_eq!(
            recorder.request_url_for(
                Some("ctx-b"),
                "https://example.test/api?token=3",
                since_a + 10.0
            ),
            "https://example.test/api"
        );
        assert_eq!(
            recorder.request_url_for(None, "https://example.test/api?token=4", since_a + 10.0),
            "https://example.test/api"
        );

        let (since_b, started_b) = recorder.start_export_for("ctx-b");
        assert!(started_b);
        assert_eq!(
            recorder.request_url_for(Some("ctx-b"), "https://example.test/api?token=5", since_b),
            "https://example.test/api?token=5"
        );

        recorder.remove_export_for("ctx-a");
        assert!(!recorder.exports_request_for(Some("ctx-a"), since_a + 100.0));
        assert!(recorder.exports_request_for(Some("ctx-b"), since_b + 100.0));
    }

    #[tokio::test]
    async fn take_since_for_isolates_and_clears_only_target_context() {
        let recorder = HarRecorder::default();
        recorder
            .record_for(
                Some("ctx-a".into()),
                entry("https://a.test/pre?secret=1", 90.0),
            )
            .await;
        recorder
            .record_for(Some("ctx-a".into()), entry("https://a.test/post", 100.0))
            .await;
        recorder
            .record_for(Some("ctx-b".into()), entry("https://b.test/post", 110.0))
            .await;
        recorder
            .record_for(None, entry("https://none.test/post", 120.0))
            .await;

        let peeked = recorder.take_since_for(false, 100.0, "ctx-a").await;
        assert_eq!(peeked.len(), 1);
        assert_eq!(peeked[0].url, "https://a.test/post");

        let cleared = recorder.take_since_for(true, 100.0, "ctx-a").await;
        assert_eq!(cleared.len(), 1);
        assert_eq!(cleared[0].url, "https://a.test/post");
        assert!(recorder
            .take_since_for(false, 100.0, "ctx-a")
            .await
            .is_empty());

        // ctx-b, None-context, and pre-export ctx-a remain intact.
        let b_entries = recorder.take_since_for(false, 100.0, "ctx-b").await;
        assert_eq!(b_entries.len(), 1);
        assert_eq!(b_entries[0].url, "https://b.test/post");
        assert_eq!(recorder.take(false).await.len(), 3);

        // activity() still sees the retained pre-export ctx-a entry.
        let activity = recorder
            .activity(Some(&["ctx-a".to_owned()]), std::iter::empty(), 0.0)
            .await;
        match activity {
            types::Evidence::NetworkActivity { requests } => {
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].url.as_deref(), Some("https://a.test/pre"));
            }
            other => panic!("unexpected evidence: {other:?}"),
        }
    }

    #[test]
    fn har_preserves_optional_metadata_and_status_fallbacks() {
        let mut entry = HarEntry {
            url: "https://example.test/".into(),
            method: "GET".into(),
            status: None,
            status_text: None,
            redirect_url: None,
            started_unix_ms: f64::NAN,
            elapsed_ms: None,
            transfer_bytes: None,
            mime_type: None,
            error_text: Some("connection reset".into()),
        };
        let document = har_document(&[entry.clone()], "https://example.test/");
        let item = &document["log"]["entries"][0];
        assert_eq!(item["response"]["statusText"], "connection reset");
        assert_eq!(item["response"]["status"], 0);
        assert_eq!(item["response"]["redirectURL"], "");
        assert_eq!(item["response"]["content"]["mimeType"], "");
        assert_eq!(item["response"]["bodySize"], -1);
        assert_eq!(item["time"], 0.0);
        assert_eq!(item["startedDateTime"], "1970-01-01T00:00:00.000Z");
        entry.status_text = Some("".into());
        entry.redirect_url = Some("https://example.test/next".into());
        entry.mime_type = Some("text/html".into());
        entry.transfer_bytes = Some(42);
        let document = har_document(&[entry], "https://example.test/");
        let item = &document["log"]["entries"][0];
        assert_eq!(item["response"]["statusText"], "");
        assert_eq!(item["response"]["redirectURL"], "https://example.test/next");
        assert_eq!(item["response"]["content"]["mimeType"], "text/html");
        assert_eq!(item["response"]["bodySize"], 42);
    }

    #[test]
    fn har_started_datetimes_are_iso_8601_strings() {
        let document = har_document(
            &[HarEntry {
                url: "https://example.test/".into(),
                method: "GET".into(),
                status: Some(200),
                status_text: Some("OK".into()),
                redirect_url: None,
                started_unix_ms: 1_700_000_000_123.0,
                elapsed_ms: Some(12.0),
                transfer_bytes: Some(3),
                mime_type: Some("text/plain".into()),
                error_text: None,
            }],
            "https://example.test/",
        );

        assert_eq!(
            document["log"]["entries"][0]["startedDateTime"],
            "2023-11-14T22:13:20.123Z"
        );
        assert_eq!(
            document["log"]["pages"][0]["startedDateTime"],
            "2023-11-14T22:13:20.123Z"
        );
    }
}
