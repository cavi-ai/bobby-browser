use std::{
    cmp::Reverse,
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex, Notify};
use types::{EventCursor, PrincipalId};

const MAX_EVENT_KIND_BYTES: usize = 128;
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 16 * 1024;
pub const MAX_EVENT_PAYLOAD_NODES: usize = 1024;
const MAX_PAYLOAD_DEPTH: usize = 8;
const MAX_PAYLOAD_ENTRIES: usize = 64;
const MAX_PAYLOAD_KEY_BYTES: usize = 128;
const MAX_PAYLOAD_STRING_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub cursor: EventCursor,
    pub kind: String,
    pub payload: Value,
}

impl Event {
    pub fn new(kind: impl Into<String>, payload: Value) -> Self {
        Self {
            cursor: EventCursor::ZERO,
            kind: kind.into(),
            payload,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventBatch {
    pub events: Vec<Event>,
    pub latest_available: EventCursor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EventGapReason {
    HistoryLost,
    InvalidLimit,
    InvalidCursor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventGap {
    pub reason: EventGapReason,
    pub earliest_available: EventCursor,
}

#[derive(Clone)]
pub struct EventStore {
    inner: Arc<EventStoreInner>,
}

struct EventStoreInner {
    capacity: usize,
    state: Mutex<EventState>,
    appended: Notify,
}

struct EventState {
    next_cursor: u64,
    /// Retained events by audience; `None` holds events addressed to no principal.
    rings: HashMap<Option<PrincipalId>, EventRing>,
    /// Total events across all rings, never above the store capacity.
    retained: usize,
    /// Highest cursor evicted from any ring, used by the unscoped reader.
    evicted_through: u64,
    /// Latest eviction per principal, including principals with no retained events.
    principal_evictions: HashMap<PrincipalId, u64>,
}

struct EventRing {
    /// Ascending by cursor.
    events: VecDeque<Event>,
}

impl EventRing {
    fn after(&self, cursor: EventCursor) -> impl Iterator<Item = &Event> {
        let start = self.events.partition_point(|event| event.cursor <= cursor);
        self.events.range(start..)
    }
}

impl EventState {
    /// Drops the oldest event of the audience holding the most. Ties go to the
    /// appending audience, then to the ring with the oldest front event.
    fn evict_for(&mut self, appending: &Option<PrincipalId>) {
        let Some(victim) = self
            .rings
            .iter()
            .max_by_key(|(audience, ring)| {
                (
                    ring.events.len(),
                    *audience == appending,
                    Reverse(ring.events.front().map(|event| event.cursor)),
                )
            })
            .map(|(audience, _)| audience.clone())
        else {
            return;
        };
        let Some(ring) = self.rings.get_mut(&victim) else {
            return;
        };
        let evicted = ring.events.pop_front().expect("stored rings have events");
        let cursor = evicted.cursor.0;
        self.retained -= 1;
        self.evicted_through = self.evicted_through.max(cursor);
        if ring.events.is_empty() && victim != *appending {
            self.rings.remove(&victim);
        }
        if let Some(principal) = victim {
            self.principal_evictions.insert(principal, cursor);
        }
    }
}

impl EventStore {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "event retention capacity must be positive");
        Self {
            inner: Arc::new(EventStoreInner {
                capacity,
                state: Mutex::new(EventState {
                    next_cursor: 1,
                    rings: HashMap::new(),
                    retained: 0,
                    evicted_through: 0,
                    principal_evictions: HashMap::new(),
                }),
                appended: Notify::new(),
            }),
        }
    }

    pub async fn append(&self, event: Event) -> EventCursor {
        self.append_inner(None, event).await
    }

    pub async fn append_for(&self, principal: PrincipalId, event: Event) -> EventCursor {
        self.append_inner(Some(principal), event).await
    }

    async fn append_inner(&self, audience: Option<PrincipalId>, mut event: Event) -> EventCursor {
        event.kind = truncate_utf8(event.kind, MAX_EVENT_KIND_BYTES);
        sanitize_payload(&mut event.payload);

        let cursor = {
            let mut state = self.inner.state.lock().await;
            let cursor = EventCursor(state.next_cursor);
            state.next_cursor = state
                .next_cursor
                .checked_add(1)
                .expect("event cursor space exhausted");
            event.cursor = cursor;
            if state.retained == self.inner.capacity {
                state.evict_for(&audience);
            }
            state
                .rings
                .entry(audience)
                .or_insert_with(|| EventRing {
                    events: VecDeque::new(),
                })
                .events
                .push_back(event);
            state.retained += 1;
            cursor
        };

        // Notification is deliberately outside the queue critical section.
        self.inner.appended.notify_waiters();
        cursor
    }

    /// The cursor of the most recently appended event across all audiences, or
    /// [`EventCursor::ZERO`] when nothing has been appended yet.
    pub async fn latest_cursor(&self) -> EventCursor {
        let state = self.inner.state.lock().await;
        EventCursor(state.next_cursor.saturating_sub(1))
    }

    pub async fn read_after(
        &self,
        cursor: EventCursor,
        limit: usize,
    ) -> Result<EventBatch, EventGap> {
        if limit == 0 {
            return Err(EventGap {
                reason: EventGapReason::InvalidLimit,
                earliest_available: EventCursor::ZERO,
            });
        }
        let limit = limit.min(self.inner.capacity);

        loop {
            // Register before inspecting state so an append cannot be lost between
            // releasing the queue lock and awaiting the notification.
            let notified = self.inner.appended.notified();
            let decision = {
                let state = self.inner.state.lock().await;
                read_decision(&state, None, cursor, limit)
            };
            match decision {
                ReadDecision::Return(result) => return result,
                ReadDecision::Wait => notified.await,
            }
        }
    }

    pub async fn read_after_for(
        &self,
        principal: &PrincipalId,
        cursor: EventCursor,
        limit: usize,
    ) -> Result<EventBatch, EventGap> {
        if limit == 0 {
            return Err(EventGap {
                reason: EventGapReason::InvalidLimit,
                earliest_available: EventCursor::ZERO,
            });
        }
        let limit = limit.min(self.inner.capacity);

        loop {
            let notified = self.inner.appended.notified();
            let decision = {
                let state = self.inner.state.lock().await;
                read_decision(&state, Some(principal), cursor, limit)
            };
            match decision {
                ReadDecision::Return(result) => return result,
                ReadDecision::Wait => notified.await,
            }
        }
    }
}

enum ReadDecision {
    Return(Result<EventBatch, EventGap>),
    Wait,
}

fn read_decision(
    state: &EventState,
    principal: Option<&PrincipalId>,
    cursor: EventCursor,
    limit: usize,
) -> ReadDecision {
    let latest = EventCursor(state.next_cursor.saturating_sub(1));
    let ring = principal.and_then(|principal| state.rings.get(&Some(principal.clone())));
    let evicted_through = match principal {
        Some(principal) => state
            .principal_evictions
            .get(principal)
            .copied()
            .unwrap_or(0),
        None => state.evicted_through,
    };
    let earliest = if latest == EventCursor::ZERO {
        EventCursor::ZERO
    } else {
        EventCursor(evicted_through + 1)
    };

    if cursor > latest {
        return ReadDecision::Return(Err(EventGap {
            reason: EventGapReason::InvalidCursor,
            earliest_available: earliest,
        }));
    }
    if cursor.0 < evicted_through {
        return ReadDecision::Return(Err(EventGap {
            reason: EventGapReason::HistoryLost,
            earliest_available: earliest,
        }));
    }

    let events: Vec<Event> = if principal.is_some() {
        ring.map_or_else(Vec::new, |ring| {
            ring.after(cursor).take(limit).cloned().collect()
        })
    } else {
        let mut unread: Vec<&Event> = state
            .rings
            .values()
            .flat_map(|ring| ring.after(cursor))
            .collect();
        unread.sort_unstable_by_key(|event| event.cursor);
        unread.into_iter().take(limit).cloned().collect()
    };
    if events.is_empty() {
        ReadDecision::Wait
    } else {
        ReadDecision::Return(Ok(EventBatch {
            events,
            latest_available: latest,
        }))
    }
}

fn sanitize_payload(value: &mut Value) {
    let mut remaining_nodes = MAX_EVENT_PAYLOAD_NODES;
    sanitize_value(value, 0, &mut remaining_nodes);
    if serde_json::to_vec(value).map_or(true, |bytes| bytes.len() > MAX_EVENT_PAYLOAD_BYTES) {
        *value = serde_json::json!({ "truncated": true });
    }
}

fn sanitize_value(value: &mut Value, depth: usize, remaining_nodes: &mut usize) {
    if *remaining_nodes == 0 {
        *value = Value::String("[TRUNCATED]".to_owned());
        return;
    }
    *remaining_nodes -= 1;
    if depth >= MAX_PAYLOAD_DEPTH {
        *value = Value::String("[TRUNCATED]".to_owned());
        return;
    }
    match value {
        Value::String(string) => {
            *string = truncate_utf8(std::mem::take(string), MAX_PAYLOAD_STRING_BYTES);
        }
        Value::Array(values) => {
            values.truncate(MAX_PAYLOAD_ENTRIES);
            let mut retained = Vec::with_capacity(values.len().min(*remaining_nodes));
            for mut value in std::mem::take(values) {
                if *remaining_nodes == 0 {
                    break;
                }
                sanitize_value(&mut value, depth + 1, remaining_nodes);
                retained.push(value);
            }
            *values = retained;
        }
        Value::Object(values) => {
            let retained = std::mem::take(values);
            for (key, mut value) in retained.into_iter().take(MAX_PAYLOAD_ENTRIES) {
                if *remaining_nodes == 0 {
                    break;
                }
                let sensitive = is_sensitive_key(&key);
                let key = truncate_utf8(key, MAX_PAYLOAD_KEY_BYTES);
                if sensitive {
                    *remaining_nodes -= 1;
                    value = Value::String("[REDACTED]".to_owned());
                } else {
                    sanitize_value(&mut value, depth + 1, remaining_nodes);
                }
                values.entry(key).or_insert(value);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase();
    [
        "authorization",
        "cookie",
        "credential",
        "password",
        "secret",
        "token",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
}

fn truncate_utf8(mut value: String, max_bytes: usize) -> String {
    if value.len() > max_bytes {
        let mut boundary = max_bytes;
        while !value.is_char_boundary(boundary) {
            boundary -= 1;
        }
        value.truncate(boundary);
    }
    // Serialized size does not include unused String capacity. Discard excess
    // storage before retaining a field, even if its text was already short.
    if value.capacity() > max_bytes {
        value = value.into_boxed_str().into_string();
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node_count(value: &Value) -> usize {
        1 + match value {
            Value::Array(values) => values.iter().map(node_count).sum(),
            Value::Object(values) => values.values().map(node_count).sum(),
            _ => 0,
        }
    }

    #[test]
    fn cursor_reads_preserve_gaps_and_tail_waits_near_u64_limit() {
        let latest = u64::MAX - 1;
        let state = EventState {
            next_cursor: u64::MAX,
            rings: HashMap::from([(
                None,
                EventRing {
                    events: (latest - 3..=latest)
                        .map(|cursor| Event {
                            cursor: EventCursor(cursor),
                            kind: "test".into(),
                            payload: Value::Null,
                        })
                        .collect(),
                },
            )]),
            retained: 4,
            evicted_through: latest - 4,
            principal_evictions: HashMap::new(),
        };
        for (cursor, expected) in [
            (latest - 4, vec![latest - 3, latest - 2, latest - 1, latest]),
            (latest - 3, vec![latest - 2, latest - 1, latest]),
            (latest - 1, vec![latest]),
        ] {
            let ReadDecision::Return(Ok(batch)) =
                read_decision(&state, None, EventCursor(cursor), 4)
            else {
                panic!("expected retained events");
            };
            assert_eq!(
                batch
                    .events
                    .iter()
                    .map(|event| event.cursor.0)
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(batch.latest_available, EventCursor(latest));
        }
        assert!(matches!(
            read_decision(&state, None, EventCursor(latest), 4),
            ReadDecision::Wait
        ));
        for (cursor, reason) in [
            (latest - 5, EventGapReason::HistoryLost),
            (u64::MAX, EventGapReason::InvalidCursor),
        ] {
            let ReadDecision::Return(Err(gap)) =
                read_decision(&state, None, EventCursor(cursor), 4)
            else {
                panic!("expected gap");
            };
            assert_eq!(gap.reason, reason);
            assert_eq!(gap.earliest_available, EventCursor(latest - 3));
        }
    }

    #[tokio::test]
    async fn retained_event_strings_release_oversized_backing_allocations() {
        for oversized_text in [false, true] {
            let field = |short: &str| {
                let mut value = String::with_capacity(4 * 1024 * 1024);
                value.push_str(short);
                if oversized_text {
                    value.push_str(&"é".repeat(1024 * 1024));
                }
                value
            };
            let mut payload = serde_json::Map::new();
            payload.insert(field("key"), Value::String(field("value")));
            let store = EventStore::new(1);
            store
                .append(Event::new(field("kind"), Value::Object(payload)))
                .await;
            let state = store.inner.state.lock().await;
            let event = state.rings[&None].events.front().unwrap();
            let (key, value) = event.payload.as_object().unwrap().iter().next().unwrap();
            let Value::String(value) = value else {
                panic!("expected retained string")
            };
            let capacities = [event.kind.capacity(), key.capacity(), value.capacity()];
            eprintln!("retained event field capacities: {capacities:?}");
            assert!(event.kind.capacity() <= MAX_EVENT_KIND_BYTES);
            assert!(key.capacity() <= MAX_PAYLOAD_KEY_BYTES);
            assert!(value.capacity() <= MAX_PAYLOAD_STRING_BYTES);
            let expected = |prefix: &str, max: usize| {
                if oversized_text {
                    format!("{prefix}{}", "é".repeat((max - prefix.len()) / 2))
                } else {
                    prefix.to_owned()
                }
            };
            assert_eq!(event.kind, expected("kind", MAX_EVENT_KIND_BYTES));
            assert_eq!(*key, expected("key", MAX_PAYLOAD_KEY_BYTES));
            assert_eq!(*value, expected("value", MAX_PAYLOAD_STRING_BYTES));
            assert!(serde_json::to_vec(&event.payload).unwrap().len() <= MAX_EVENT_PAYLOAD_BYTES);
        }
    }

    #[test]
    fn redacted_values_consume_the_same_node_budget_as_other_values() {
        let mut payload = serde_json::json!({
            "token-a": "secret-a",
            "token-b": "secret-b",
            "token-c": "secret-c"
        });
        let mut remaining_nodes = 2;

        sanitize_value(&mut payload, 0, &mut remaining_nodes);

        assert!(node_count(&payload) <= 2);
        assert_eq!(remaining_nodes, 0);
        assert!(!payload.to_string().contains("secret"));
    }
}
