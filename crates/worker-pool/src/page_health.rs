use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::Mutex;

use types::{PageHealthEntry, PageHealthKind};

const MAX_ENTRIES: usize = 64;
pub(crate) const MAX_PENDING_REQUESTS: usize = 512;
const MAX_MESSAGE_CHARS: usize = 300;
const MAX_SOURCE_CHARS: usize = 2048;
/// Pages probe for installed extensions by fetching their resources; those
/// requests fail by the hundred and say nothing about the page.
const EXTENSION_SCHEMES: [&str; 3] = [
    "chrome-extension:",
    "moz-extension:",
    "safari-web-extension:",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingRequest {
    pub(crate) url: String,
    pub(crate) extension_initiated: bool,
}

/// Bounded FIFO map of in-flight request IDs to URLs and extension attribution.
/// Evicts the oldest inserted entry once `cap` is reached.
pub(crate) struct PendingRequestUrls<K> {
    cap: usize,
    order: VecDeque<K>,
    entries: HashMap<K, PendingRequest>,
}

impl<K: Eq + Hash + Clone> PendingRequestUrls<K> {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            cap,
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }

    pub(crate) fn insert(&mut self, key: K, url: String, extension_initiated: Option<bool>) {
        if self.cap == 0 {
            return;
        }
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.url = url;
            existing.extension_initiated =
                extension_initiated.unwrap_or(existing.extension_initiated);
            return;
        }
        while self.entries.len() >= self.cap {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.entries.insert(
            key,
            PendingRequest {
                url,
                extension_initiated: extension_initiated.unwrap_or_default(),
            },
        );
    }

    pub(crate) fn get(&self, key: &K) -> Option<&PendingRequest> {
        self.entries.get(key)
    }

    pub(crate) fn remove(&mut self, key: &K) -> Option<PendingRequest> {
        let value = self.entries.remove(key)?;
        if let Some(pos) = self.order.iter().position(|existing| existing == key) {
            self.order.remove(pos);
        }
        Some(value)
    }
}

impl<K: Eq + Hash + Clone> Default for PendingRequestUrls<K> {
    fn default() -> Self {
        Self::new(MAX_PENDING_REQUESTS)
    }
}

/// Bounded per-page record of console errors, uncaught exceptions and failed
/// requests. Repeats of one problem raise its count instead of adding entries.
pub struct PageHealthLogs<K> {
    pages: Mutex<HashMap<K, PageLog>>,
}

#[derive(Default)]
struct PageLog {
    entries: VecDeque<(PageHealthEntry, u64)>,
    sequence: u64,
    reported: u64,
    dropped: u32,
    watcher: Option<tokio::task::AbortHandle>,
}

impl Drop for PageLog {
    fn drop(&mut self) {
        if let Some(watcher) = self.watcher.take() {
            watcher.abort();
        }
    }
}

impl<K> Default for PageHealthLogs<K> {
    fn default() -> Self {
        Self {
            pages: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Eq + Hash + Clone> PageHealthLogs<K> {
    fn pages(&self) -> std::sync::MutexGuard<'_, HashMap<K, PageLog>> {
        self.pages
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Tie the task feeding this page's record to it; removing the page stops the task.
    pub fn watch(&self, key: K, watcher: tokio::task::AbortHandle) {
        let mut pages = self.pages();
        let log = pages.entry(key).or_default();
        if let Some(previous) = log.watcher.replace(watcher) {
            previous.abort();
        }
    }

    pub fn record(&self, key: &K, kind: PageHealthKind, message: &str, source: Option<&str>) {
        self.record_with_extension_initiator(key, kind, message, source, false);
    }

    pub(crate) fn record_with_extension_initiator(
        &self,
        key: &K,
        kind: PageHealthKind,
        message: &str,
        source: Option<&str>,
        extension_initiated: bool,
    ) {
        if matches!(
            kind,
            PageHealthKind::RequestFailed | PageHealthKind::HttpError
        ) && (extension_initiated || source.is_some_and(is_extension_url))
        {
            return;
        }
        let message = clip(message.trim(), MAX_MESSAGE_CHARS);
        let source = source
            .map(str::trim)
            .filter(|source| !source.is_empty())
            .map(|source| clip(source, MAX_SOURCE_CHARS));
        let mut pages = self.pages();
        let log = pages.entry(key.clone()).or_default();
        log.sequence += 1;
        let sequence = log.sequence;
        if let Some((entry, last)) = log.entries.iter_mut().find(|(entry, _)| {
            entry.kind == kind && entry.message == message && entry.source == source
        }) {
            entry.count = entry.count.saturating_add(1);
            *last = sequence;
            return;
        }
        if log.entries.len() == MAX_ENTRIES {
            log.entries.pop_front();
            log.dropped = log.dropped.saturating_add(1);
        }
        log.entries.push_back((
            PageHealthEntry {
                kind,
                message,
                source,
                count: 1,
            },
            sequence,
        ));
    }

    /// Entries that occurred since the previous read of this page.
    pub fn take_new(&self, key: &K) -> Vec<PageHealthEntry> {
        let mut pages = self.pages();
        let Some(log) = pages.get_mut(key) else {
            return Vec::new();
        };
        let reported = std::mem::replace(&mut log.reported, log.sequence);
        log.entries
            .iter()
            .filter(|(_, last)| *last > reported)
            .map(|(entry, _)| entry.clone())
            .collect()
    }

    /// Every recorded entry and the number evicted, optionally emptying the record.
    pub fn read(&self, key: &K, clear: bool) -> (Vec<PageHealthEntry>, u32) {
        let mut pages = self.pages();
        let Some(log) = pages.get_mut(key) else {
            return (Vec::new(), 0);
        };
        log.reported = log.sequence;
        let entries = log.entries.iter().map(|(entry, _)| entry.clone()).collect();
        let dropped = log.dropped;
        if clear {
            log.entries.clear();
            log.dropped = 0;
        }
        (entries, dropped)
    }

    pub fn remove(&self, key: &K) {
        let removed = self.pages().remove(key);
        drop(removed);
    }

    pub fn clear(&self) {
        let removed = std::mem::take(&mut *self.pages());
        drop(removed);
    }
}

pub(crate) fn is_extension_url(url: &str) -> bool {
    let trimmed = url.trim_start();
    EXTENSION_SCHEMES.iter().any(|scheme| {
        trimmed.len() >= scheme.len()
            && trimmed.is_char_boundary(scheme.len())
            && trimmed[..scheme.len()].eq_ignore_ascii_case(scheme)
    })
}

fn clip(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_count_and_reads_report_only_what_is_new() {
        let logs = PageHealthLogs::<u8>::default();
        logs.record(
            &1,
            PageHealthKind::HttpError,
            "HTTP 404",
            Some("http://a.test/api"),
        );
        logs.record(&1, PageHealthKind::Exception, "Error: boom", None);
        logs.record(
            &1,
            PageHealthKind::HttpError,
            "HTTP 404",
            Some("http://a.test/api"),
        );
        let first = logs.take_new(&1);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].count, 2);
        assert!(logs.take_new(&1).is_empty());
        logs.record(&1, PageHealthKind::Exception, "Error: boom", None);
        let next = logs.take_new(&1);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].count, 2);
        assert!(logs.take_new(&2).is_empty());
        let (all, dropped) = logs.read(&1, true);
        assert_eq!((all.len(), dropped), (2, 0));
        assert!(logs.read(&1, false).0.is_empty());
    }

    #[test]
    fn the_record_is_bounded_and_text_is_clipped() {
        let logs = PageHealthLogs::<u8>::default();
        for index in 0..MAX_ENTRIES + 3 {
            logs.record(&0, PageHealthKind::ConsoleError, &format!("e{index}"), None);
        }
        let (entries, dropped) = logs.read(&0, false);
        assert_eq!((entries.len(), dropped), (MAX_ENTRIES, 3));
        assert_eq!(entries[0].message, "e3");
        logs.record(&0, PageHealthKind::ConsoleError, &"x".repeat(400), None);
        let long = logs.take_new(&0).pop().unwrap();
        assert_eq!(long.message.chars().count(), MAX_MESSAGE_CHARS + 1);
    }

    #[test]
    fn pending_request_urls_are_capped_and_evict_oldest_first() {
        let mut urls = PendingRequestUrls::<usize>::default();
        for id in 0..MAX_PENDING_REQUESTS + 5 {
            urls.insert(id, format!("https://example.test/{id}"), None);
        }
        assert_eq!(urls.entries.len(), MAX_PENDING_REQUESTS);
        assert_eq!(urls.order.len(), MAX_PENDING_REQUESTS);
        for evicted in 0..5 {
            assert_eq!(urls.remove(&evicted), None);
        }
        assert_eq!(
            urls.remove(&5).map(|entry| entry.url),
            Some("https://example.test/5".to_owned())
        );
        assert_eq!(
            urls.remove(&(MAX_PENDING_REQUESTS + 4))
                .map(|entry| entry.url),
            Some(format!("https://example.test/{}", MAX_PENDING_REQUESTS + 4))
        );
        assert_eq!(urls.entries.len(), urls.order.len());
    }

    #[test]
    fn pending_request_urls_update_in_place_and_keep_order_in_sync() {
        let mut urls = PendingRequestUrls::new(3);
        urls.insert("a", "https://example.test/1".to_owned(), Some(true));
        urls.insert("b", "https://example.test/2".to_owned(), None);
        urls.insert("a", "https://example.test/1b".to_owned(), None);
        assert_eq!(
            urls.get(&"a")
                .map(|entry| (entry.url.as_str(), entry.extension_initiated)),
            Some(("https://example.test/1b", true))
        );
        urls.insert("a", "https://example.test/1c".to_owned(), Some(false));
        assert!(!urls.get(&"a").unwrap().extension_initiated);
        urls.insert("c", "https://example.test/3".to_owned(), None);
        urls.insert("d", "https://example.test/4".to_owned(), None);
        assert_eq!(urls.entries.len(), 3);
        assert_eq!(urls.order.len(), 3);
        assert_eq!(urls.remove(&"a"), None);
        assert_eq!(
            urls.remove(&"b").map(|entry| entry.url),
            Some("https://example.test/2".to_owned())
        );
        assert_eq!(
            urls.remove(&"c").map(|entry| entry.url),
            Some("https://example.test/3".to_owned())
        );
        assert_eq!(
            urls.remove(&"d").map(|entry| entry.url),
            Some("https://example.test/4".to_owned())
        );
        assert_eq!(urls.order.len(), 0);
    }

    #[test]
    fn extension_initiated_https_failures_are_dropped_and_page_failures_kept() {
        let logs = PageHealthLogs::<u8>::default();
        for (kind, initiator) in [
            (
                PageHealthKind::RequestFailed,
                "chrome-extension://abcdef/content.js",
            ),
            (
                PageHealthKind::HttpError,
                "moz-extension://123456/content.js",
            ),
            (
                PageHealthKind::RequestFailed,
                "  safari-web-extension://789/inject.js",
            ),
            (
                PageHealthKind::HttpError,
                "CHROME-EXTENSION://uppercase/content.js",
            ),
        ] {
            logs.record_with_extension_initiator(
                &1,
                kind,
                "HTTP 403 Forbidden",
                Some("https://example.test/api"),
                is_extension_url(initiator),
            );
        }
        assert!(logs.read(&1, false).0.is_empty());

        logs.record_with_extension_initiator(
            &1,
            PageHealthKind::RequestFailed,
            "net::ERR_FAILED",
            Some("https://example.test/api"),
            is_extension_url("https://example.test/app.js"),
        );
        logs.record(
            &1,
            PageHealthKind::HttpError,
            "HTTP 500 Internal Server Error",
            Some("https://example.test/data"),
        );
        // Existing URL-scheme filter still drops extension URLs without initiator.
        logs.record(
            &1,
            PageHealthKind::RequestFailed,
            "net::ERR_BLOCKED_BY_CLIENT",
            Some("chrome-extension://abcdef/probe.js"),
        );
        // Console/exception entries from extension initiators are not filtered by network rule.
        logs.record_with_extension_initiator(
            &1,
            PageHealthKind::ConsoleError,
            "extension log",
            Some("https://example.test/page"),
            true,
        );
        let (entries, _) = logs.read(&1, false);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].kind, PageHealthKind::RequestFailed);
        assert_eq!(
            entries[0].source.as_deref(),
            Some("https://example.test/api")
        );
        assert_eq!(entries[1].kind, PageHealthKind::HttpError);
        assert_eq!(
            entries[1].source.as_deref(),
            Some("https://example.test/data")
        );
        assert_eq!(entries[2].kind, PageHealthKind::ConsoleError);
    }
}
