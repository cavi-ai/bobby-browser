use std::time::Duration;

use interface_core::{
    Event, EventBatch, EventGap, EventGapReason, EventStore, MAX_EVENT_PAYLOAD_BYTES,
    MAX_EVENT_PAYLOAD_NODES,
};
use serde_json::json;
use tokio::time::timeout;
use types::{EventCursor, PrincipalId};
use uuid::uuid;

fn event(sequence: u64) -> Event {
    Event::new(
        "command.outcome",
        json!({
            "sequence": sequence,
            "authorization": "Bearer super-secret",
            "nested": { "cookie": "session=secret" }
        }),
    )
}

fn retained_node_count(value: &serde_json::Value) -> usize {
    1 + match value {
        serde_json::Value::Array(values) => values.iter().map(retained_node_count).sum(),
        serde_json::Value::Object(values) => values.values().map(retained_node_count).sum(),
        _ => 0,
    }
}

#[tokio::test]
async fn bounded_history_reports_a_gap_instead_of_skipping_events() {
    let events = EventStore::new(2);
    events.append(event(1)).await;
    events.append(event(2)).await;
    events.append(event(3)).await;

    let gap = events
        .read_after(EventCursor::default(), 10)
        .await
        .unwrap_err();
    assert_eq!(gap.reason, EventGapReason::HistoryLost);
    assert_eq!(gap.earliest_available, EventCursor(2));

    let batch = events.read_after(EventCursor(1), 10).await.unwrap();
    assert_eq!(
        batch
            .events
            .iter()
            .map(|event| event.cursor)
            .collect::<Vec<_>>(),
        vec![EventCursor(2), EventCursor(3)]
    );
}

#[tokio::test]
async fn principal_scoped_reads_never_return_another_principals_events() {
    let events = EventStore::new(4);
    let owner = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000001"));
    let other = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000002"));

    events.append_for(owner.clone(), event(1)).await;
    events.append_for(other.clone(), event(2)).await;

    let owner_batch = events
        .read_after_for(&owner, EventCursor::ZERO, 4)
        .await
        .unwrap();
    assert_eq!(owner_batch.events.len(), 1);
    assert_eq!(owner_batch.events[0].payload["sequence"], 1);
    assert_eq!(owner_batch.latest_available, EventCursor(2));

    let other_batch = events
        .read_after_for(&other, EventCursor::ZERO, 4)
        .await
        .unwrap();
    assert_eq!(other_batch.events.len(), 1);
    assert_eq!(other_batch.events[0].payload["sequence"], 2);
    assert_eq!(other_batch.latest_available, EventCursor(2));
}

#[tokio::test]
async fn principal_scoped_read_waits_past_hidden_events_for_its_own_event() {
    let events = EventStore::new(4);
    let owner = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000001"));
    let other = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000002"));
    events.append_for(other, event(1)).await;

    let waiter = tokio::spawn({
        let events = events.clone();
        let owner = owner.clone();
        async move { events.read_after_for(&owner, EventCursor::ZERO, 4).await }
    });
    tokio::task::yield_now().await;
    assert!(
        !waiter.is_finished(),
        "a hidden event produced an empty batch"
    );

    events.append_for(owner, event(2)).await;
    let batch = timeout(Duration::from_secs(1), waiter)
        .await
        .expect("the principal's event must wake its reader")
        .unwrap()
        .unwrap();
    assert_eq!(batch.events.len(), 1);
    assert_eq!(batch.events[0].payload["sequence"], 2);
}

#[tokio::test]
async fn append_is_globally_ordered_hard_bounded_and_sanitized_before_retention() {
    let events = EventStore::new(4);
    for sequence in 1..=6 {
        assert_eq!(events.append(event(sequence)).await, EventCursor(sequence));
    }

    let batch = events.read_after(EventCursor(2), 100).await.unwrap();
    assert_eq!(
        batch.events.len(),
        4,
        "the configured bound also caps a batch"
    );
    assert_eq!(batch.events[0].cursor, EventCursor(3));
    assert_eq!(batch.events[3].cursor, EventCursor(6));
    for retained in batch.events {
        assert_eq!(retained.payload["authorization"], "[REDACTED]");
        assert_eq!(retained.payload["nested"]["cookie"], "[REDACTED]");
    }
}

#[tokio::test]
async fn zero_read_limit_is_rejected_without_waiting() {
    let events = EventStore::new(4);
    let gap = timeout(
        Duration::from_millis(100),
        events.read_after(EventCursor::default(), 0),
    )
    .await
    .expect("invalid reads must not wait")
    .unwrap_err();
    assert_eq!(gap.reason, EventGapReason::InvalidLimit);
}

#[tokio::test]
async fn empty_reads_wait_without_losing_an_append_notification() {
    let events = EventStore::new(4);
    let waiter = tokio::spawn({
        let events = events.clone();
        async move { events.read_after(EventCursor::default(), 1).await }
    });
    tokio::task::yield_now().await;

    assert_eq!(events.append(event(1)).await, EventCursor(1));
    let batch = timeout(Duration::from_secs(1), waiter)
        .await
        .expect("append must wake a waiting reader")
        .unwrap()
        .unwrap();
    assert_eq!(batch.events.len(), 1);
    assert_eq!(batch.events[0].cursor, EventCursor(1));
}

#[tokio::test]
async fn concurrent_appends_receive_one_monotonic_cursor_sequence() {
    let events = EventStore::new(128);
    let mut tasks = Vec::new();
    for sequence in 0..64 {
        let events = events.clone();
        tasks.push(tokio::spawn(
            async move { events.append(event(sequence)).await },
        ));
    }
    let mut cursors = Vec::new();
    for task in tasks {
        cursors.push(task.await.unwrap().0);
    }
    cursors.sort_unstable();
    assert_eq!(cursors, (1..=64).collect::<Vec<_>>());
}

#[tokio::test]
async fn retained_payload_keys_are_bounded_before_entering_the_queue() {
    let events = EventStore::new(1);
    let oversized_key = "k".repeat(16 * 1024);
    events
        .append(Event::new(
            "bounded.keys",
            json!({ oversized_key: "value" }),
        ))
        .await;

    let batch = events.read_after(EventCursor::ZERO, 1).await.unwrap();
    let keys = batch.events[0].payload.as_object().unwrap().keys();
    assert!(keys.into_iter().all(|key| key.len() <= 128));
}

#[tokio::test]
async fn sensitive_keys_are_detected_before_key_truncation() {
    let events = EventStore::new(1);
    let sensitive_key = format!("{}token", "x".repeat(128));
    events
        .append(Event::new(
            "bounded.keys",
            json!({ sensitive_key: "must-not-be-retained" }),
        ))
        .await;

    let batch = events.read_after(EventCursor::ZERO, 1).await.unwrap();
    assert_eq!(
        batch.events[0]
            .payload
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap(),
        "[REDACTED]"
    );
}

#[tokio::test]
async fn branching_payload_has_one_exact_aggregate_byte_budget_after_sanitizing() {
    let events = EventStore::new(2);
    let branch = (0..64)
        .map(|index| {
            json!({
                format!("field-{index}"): "x".repeat(4096),
                format!("authorization-{index}"): "Bearer branching-secret"
            })
        })
        .collect::<Vec<_>>();
    events
        .append(Event::new("branching", json!({ "branches": branch })))
        .await;

    let batch = events.read_after(EventCursor::ZERO, 1).await.unwrap();
    assert!(retained_node_count(&batch.events[0].payload) <= MAX_EVENT_PAYLOAD_NODES);
    let serialized = serde_json::to_vec(&batch.events[0].payload).unwrap();
    assert!(serialized.len() <= MAX_EVENT_PAYLOAD_BYTES);
    let retained = String::from_utf8(serialized).unwrap();
    assert!(!retained.contains("branching-secret"));
    assert!(!retained.contains("Bearer"));
}

#[tokio::test]
async fn cursor_reads_preserve_order_limits_and_audiences_after_queue_wrap() {
    let store = EventStore::new(4);
    let owner = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000001"));
    let other = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000002"));
    for sequence in 1..=7 {
        let audience = if sequence % 2 == 0 { &other } else { &owner };
        store.append_for(audience.clone(), event(sequence)).await;
    }
    for (cursor, limit, expected) in [
        (3, 4, vec![4, 5, 6, 7]),
        (4, 1, vec![5]),
        (5, 4, vec![6, 7]),
        (6, 4, vec![7]),
    ] {
        let batch = store.read_after(EventCursor(cursor), limit).await.unwrap();
        assert_eq!(batch.latest_available, EventCursor(7));
        assert_eq!(
            batch
                .events
                .iter()
                .map(|event| event.cursor.0)
                .collect::<Vec<_>>(),
            expected
        );
    }
    let batch = store
        .read_after_for(&owner, EventCursor(4), 1)
        .await
        .unwrap();
    assert_eq!(batch.events[0].cursor, EventCursor(5));
    assert_eq!(batch.events.len(), 1);
    let batch = store
        .read_after_for(&other, EventCursor(4), 4)
        .await
        .unwrap();
    assert_eq!(
        batch
            .events
            .iter()
            .map(|event| event.cursor.0)
            .collect::<Vec<_>>(),
        vec![6]
    );
    assert_eq!(batch.latest_available, EventCursor(7));
    for (cursor, reason) in [
        (2, EventGapReason::HistoryLost),
        (8, EventGapReason::InvalidCursor),
    ] {
        let gap = store.read_after(EventCursor(cursor), 4).await.unwrap_err();
        assert_eq!(gap.reason, reason);
        assert_eq!(gap.earliest_available, EventCursor(4));
    }
}

fn cursors(batch: EventBatch) -> Vec<u64> {
    batch.events.iter().map(|event| event.cursor.0).collect()
}

fn history_lost(earliest_available: u64) -> EventGap {
    EventGap {
        reason: EventGapReason::HistoryLost,
        earliest_available: EventCursor(earliest_available),
    }
}

#[tokio::test]
async fn a_burst_for_one_principal_leaves_anothers_events_readable() {
    let store = EventStore::new(4);
    let quiet = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000001"));
    let noisy = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000002"));
    store.append_for(quiet.clone(), event(1)).await;
    for sequence in 2..=7 {
        store.append_for(noisy.clone(), event(sequence)).await;
    }

    let batch = store
        .read_after_for(&quiet, EventCursor::ZERO, 4)
        .await
        .unwrap();
    assert_eq!(batch.latest_available, EventCursor(7));
    assert_eq!(cursors(batch), vec![1]);

    let gap = store
        .read_after_for(&noisy, EventCursor::ZERO, 4)
        .await
        .unwrap_err();
    assert_eq!(gap, history_lost(5));
    let batch = store
        .read_after_for(&noisy, EventCursor(4), 4)
        .await
        .unwrap();
    assert_eq!(cursors(batch), vec![5, 6, 7]);

    let gap = store.read_after(EventCursor::ZERO, 4).await.unwrap_err();
    assert_eq!(gap, history_lost(5));
    let batch = store.read_after(EventCursor(4), 4).await.unwrap();
    assert_eq!(cursors(batch), vec![5, 6, 7]);
}

#[tokio::test]
async fn a_principal_keeps_its_share_when_another_fills_the_store() {
    let store = EventStore::new(4);
    let first = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000001"));
    let second = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000002"));
    for sequence in 1..=4 {
        store.append_for(first.clone(), event(sequence)).await;
    }
    for sequence in 5..=8 {
        store.append_for(second.clone(), event(sequence)).await;
    }

    for (principal, evicted_through, expected) in
        [(&first, 2, vec![3, 4]), (&second, 6, vec![7, 8])]
    {
        let batch = store
            .read_after_for(principal, EventCursor(evicted_through), 4)
            .await
            .unwrap();
        assert_eq!(cursors(batch), expected);
        let gap = store
            .read_after_for(principal, EventCursor::ZERO, 4)
            .await
            .unwrap_err();
        assert_eq!(gap, history_lost(evicted_through + 1));
    }
}

#[tokio::test]
async fn a_principal_reader_waits_through_another_principals_evictions() {
    let store = EventStore::new(2);
    let owner = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000001"));
    let other = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000002"));
    let second = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000003"));
    let third = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000004"));
    store.append_for(other, event(1)).await;
    store.append_for(second, event(2)).await;
    store.append_for(third, event(3)).await;

    let mut read = std::pin::pin!(store.read_after_for(&owner, EventCursor::ZERO, 4));
    assert!(
        futures::poll!(&mut read).is_pending(),
        "another principal's evictions ended the read"
    );

    store.append_for(owner.clone(), event(4)).await;
    let batch = timeout(Duration::from_secs(1), read)
        .await
        .expect("the principal's event must wake its reader")
        .unwrap();
    assert_eq!(cursors(batch), vec![4]);
}

#[tokio::test]
async fn a_principal_whose_events_were_all_evicted_is_told_history_was_lost() {
    let store = EventStore::new(2);
    let a = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000001"));
    let b = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000002"));
    let c = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000003"));
    store.append_for(a.clone(), event(1)).await;
    store.append_for(b.clone(), event(2)).await;
    store.append_for(c, event(3)).await;

    let gap = timeout(
        Duration::from_millis(100),
        store.read_after_for(&a, EventCursor::ZERO, 4),
    )
    .await
    .expect("lost history must not wait")
    .unwrap_err();
    assert_eq!(gap, history_lost(2));
    let batch = store
        .read_after_for(&b, EventCursor::ZERO, 4)
        .await
        .unwrap();
    assert_eq!(cursors(batch), vec![2]);

    store.append_for(a.clone(), event(4)).await;
    let gap = store
        .read_after_for(&a, EventCursor::ZERO, 4)
        .await
        .unwrap_err();
    assert_eq!(gap, history_lost(2));
    let batch = store.read_after_for(&a, EventCursor(1), 4).await.unwrap();
    assert_eq!(cursors(batch), vec![4]);
    let gap = store.read_after(EventCursor::ZERO, 4).await.unwrap_err();
    assert_eq!(gap, history_lost(3));
}
