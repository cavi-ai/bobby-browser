use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::Mutex;

use types::{PageHealthEntry, PageHealthKind};

const MAX_ENTRIES: usize = 64;
const MAX_MESSAGE_CHARS: usize = 300;
const MAX_SOURCE_CHARS: usize = 2048;
/// Pages probe for installed extensions by fetching their resources; those
/// requests fail by the hundred and say nothing about the page.
const EXTENSION_SCHEMES: [&str; 3] = [
    "chrome-extension:",
    "moz-extension:",
    "safari-web-extension:",
];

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
        if matches!(
            kind,
            PageHealthKind::RequestFailed | PageHealthKind::HttpError
        ) && source.is_some_and(|source| {
            EXTENSION_SCHEMES
                .iter()
                .any(|scheme| source.trim_start().starts_with(scheme))
        }) {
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
}
