use std::sync::Arc;

use tokio::io::AsyncWriteExt;
use types::{CommandId, CommandPhase};
use workflow_journal::{CommandJournal, JournalRecord, JsonlJournal};

/// A journal line as written before `ea42d97` bumped `CommandEnvelope::SCHEMA_VERSION`
/// to 2: the command is tagged `navigate` instead of `primitive`.
fn v1_navigate_line(sequence: u64, command_id: &CommandId) -> String {
    let id = command_id.0;
    format!(
        r#"{{"sequence":{sequence},"recordedAt":"2026-07-22T16:31:49.071530Z","commandId":"{id}","phase":"accepted","envelope":{{"schemaVersion":1,"commandId":"{id}","workflowId":"d92e7a46-e0b8-4072-a0a2-bf60afec1729","attemptId":"f03ae64b-e1c0-409d-a41f-64ed1834e218","sessionId":"9a81df15-5046-4bc8-9a53-a3059d7a6126","pageId":"440af7d2-4798-4d56-9edc-cd23f66652b5","deadline":"2026-07-22T16:32:49Z","command":{{"kind":"navigate","input":{{"url":"https://example.com/","waitUntil":"interactive","timeoutMs":30000}}}}}},"outcome":null}}"#
    )
}

fn record(command_id: &CommandId, phase: CommandPhase) -> JournalRecord {
    JournalRecord {
        sequence: 0,
        recorded_at: types::WireTimestamp::now(),
        bobby_version: None,
        tool_call: None,
        command_id: command_id.clone(),
        phase,
        envelope: None,
        outcome: None,
        prepared_result: None,
    }
}

#[tokio::test]
async fn reopens_completed_inspections_with_historical_execution_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let mut bytes = Vec::new();
    let mut expected = Vec::new();
    for (sequence, (execution_path, reason)) in [
        ("directHttp", "eligibleStaticDocument"),
        ("browserFallback", "semanticTargetRequired"),
        ("chromiumFallback", "javascriptRequired"),
        ("browserFallback", "unsupportedContentType"),
        ("browserFallback", "stateConflict"),
        ("browserFallback", "policyRequired"),
        ("browserFallback", "pageMutated"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = CommandId::new();
        let line = serde_json::json!({
            "sequence": sequence,
            "recordedAt": "2026-07-22T16:31:49Z",
            "commandId": id,
            "phase": "completed",
            "envelope": null,
            "outcome": {
                "status": "completed",
                "commandId": id,
                "evidence": [{
                    "kind": "executionPath",
                    "path": execution_path,
                    "reason": reason,
                    "stateVersion": 1,
                    "elapsedMs": 2,
                    "bytes": null,
                    "sha256": null
                }]
            }
        });
        serde_json::to_writer(&mut bytes, &line).unwrap();
        bytes.push(b'\n');
        expected.push((id, line));
    }
    tokio::fs::write(&path, &bytes).await.unwrap();

    let journal = JsonlJournal::open(&path).await.unwrap();

    assert!(journal.archives().await.is_empty());
    for (id, mut line) in expected {
        let scan = journal.history(id).await.unwrap();
        assert_eq!(scan.incompatible_records, 0);
        assert_eq!(scan.records.len(), 1);
        if line["outcome"]["evidence"][0]["path"] == "chromiumFallback" {
            line["outcome"]["evidence"][0]["path"] = "browserFallback".into();
        }
        assert_eq!(serde_json::to_value(&scan.records[0]).unwrap(), line);
    }
    assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes);
}

#[tokio::test]
async fn storage_bounds_archive_keeps_records_after_oversized_lines() {
    for extra in [1, 100] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.jsonl");
        let limit = 512;
        let id = CommandId::new();
        let mut bytes = vec![b'x'; limit + extra - 1];
        bytes.push(b'\n');
        serde_json::to_writer(&mut bytes, &record(&id, CommandPhase::Accepted)).unwrap();
        bytes.push(b'\n');
        tokio::fs::write(&path, &bytes).await.unwrap();
        let journal = JsonlJournal::open_with_max_record_bytes(&path, limit)
            .await
            .unwrap();
        assert_eq!(
            tokio::fs::read(&journal.archives().await[0]).await.unwrap(),
            bytes
        );
        let scan = journal.history(id.clone()).await.unwrap();
        assert_eq!(scan.records.len(), 1);
        assert!(scan.incompatible_records > 0);
        assert!(matches!(
            journal.append(record(&id, CommandPhase::Accepted)).await,
            Err(workflow_journal::JournalError::UncertainCommand)
        ));
        let fresh = CommandId::new();
        journal
            .append(record(&fresh, CommandPhase::Accepted))
            .await
            .unwrap();
        drop(journal);
        let reopened = JsonlJournal::open_with_max_record_bytes(&path, limit)
            .await
            .unwrap();
        assert_eq!(
            reopened.history(fresh).await.unwrap().records[0].sequence,
            0
        );
        assert_eq!(reopened.history(id).await.unwrap().records.len(), 1);
    }
}

#[tokio::test]
async fn storage_bounds_append_rejection_preserves_bytes_and_sequence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let id = CommandId::new();
    let mut first = record(&id, CommandPhase::Accepted);
    first.bobby_version = Some(env!("BOBBY_BUILD_VERSION").into());
    let limit = serde_json::to_vec(&first).unwrap().len() + 1;
    let journal = JsonlJournal::open_with_max_record_bytes(&path, limit)
        .await
        .unwrap();
    journal.append(first.clone()).await.unwrap();
    let original = tokio::fs::read(&path).await.unwrap();
    assert_eq!(original.len(), limit);
    let mut large = first.clone();
    large.outcome = Some(types::CommandOutcome::Completed {
        command_id: id.clone(),
        evidence: vec![],
    });
    assert!(journal.append(large).await.is_err());
    assert_eq!(tokio::fs::read(&path).await.unwrap(), original);
    journal.append(first).await.unwrap();
    drop(journal);
    let reopened = JsonlJournal::open_with_max_record_bytes(&path, limit)
        .await
        .unwrap();
    let scan = reopened.history(id).await.unwrap();
    assert_eq!(scan.incompatible_records, 0);
    assert!(!scan.torn_tail);
    assert_eq!(scan.records.len(), 2);
    assert_eq!(scan.records[1].sequence, 1);
}

async fn replace_preserving_length_and_modified(path: &std::path::Path, bytes: &[u8]) {
    let before = std::fs::metadata(path).unwrap();
    assert_eq!(before.len(), bytes.len() as u64);
    let replacement = path.with_extension("replacement");
    std::fs::write(&replacement, bytes).unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&replacement)
        .unwrap();
    file.set_times(std::fs::FileTimes::new().set_modified(before.modified().unwrap()))
        .unwrap();
    file.sync_all().unwrap();
    drop(file);
    tokio::fs::rename(replacement, path).await.unwrap();
    let after = std::fs::metadata(path).unwrap();
    assert_eq!(after.len(), before.len());
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
}

fn rewrite_in_place_preserving_metadata(path: &std::path::Path, bytes: &[u8]) {
    use std::io::Write;

    let before = std::fs::metadata(path).unwrap();
    assert_eq!(before.len(), bytes.len() as u64);
    let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
    file.set_times(std::fs::FileTimes::new().set_modified(before.modified().unwrap()))
        .unwrap();
    file.sync_all().unwrap();
    let after = file.metadata().unwrap();
    assert_eq!(after.len(), before.len());
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    }
}

async fn assert_indexed_mutation_is_archived(edit: fn(&str, &CommandId) -> String) {
    // Exercise indexes populated by both append and reopening existing records.
    for reopen in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.jsonl");
        let id = CommandId::new();
        let mut journal = JsonlJournal::open(&path).await.unwrap();
        journal
            .append(record(&id, CommandPhase::Accepted))
            .await
            .unwrap();
        journal
            .append(record(&id, CommandPhase::Prepared))
            .await
            .unwrap();
        if reopen {
            drop(journal);
            journal = JsonlJournal::open(&path).await.unwrap();
        }
        let original = tokio::fs::read_to_string(&path).await.unwrap();
        let damaged = edit(&original, &id);
        assert_ne!(damaged, original);
        rewrite_in_place_preserving_metadata(&path, damaged.as_bytes());

        let scan = journal.history(id.clone()).await.unwrap();
        assert!(
            scan.incompatible_records > 0,
            "changed indexed bytes must be diagnostic only"
        );
        assert!(scan.records.iter().all(|entry| entry.command_id == id));
        let archives = journal.archives().await;
        assert_eq!(archives.len(), 1);
        assert_eq!(
            tokio::fs::read(&archives[0]).await.unwrap(),
            damaged.as_bytes()
        );
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"");

        let fresh = CommandId::new();
        journal
            .append(record(&fresh, CommandPhase::Accepted))
            .await
            .unwrap();
        drop(journal);
        let reopened = JsonlJournal::open(&path).await.unwrap();
        let scan = reopened.history(fresh).await.unwrap();
        assert_eq!(scan.records.len(), 1);
        assert_eq!(scan.records[0].sequence, 0);
        assert_eq!(scan.incompatible_records, 0);
        assert!(reopened.history(id).await.unwrap().incompatible_records > 0);
    }
}

#[tokio::test]
async fn indexed_history_archives_in_place_command_identity_changes() {
    assert_indexed_mutation_is_archived(|bytes, id| {
        bytes.replace(&id.0.to_string(), &CommandId::new().0.to_string())
    })
    .await;
}

#[tokio::test]
async fn indexed_history_archives_in_place_sequence_changes() {
    assert_indexed_mutation_is_archived(|bytes, _| {
        bytes.replace("\"sequence\":1", "\"sequence\":2")
    })
    .await;
}

#[tokio::test]
async fn indexed_history_archives_in_place_phase_changes() {
    assert_indexed_mutation_is_archived(|bytes, _| bytes.replace("accepted", "prepared")).await;
}

#[tokio::test]
async fn indexed_history_archives_in_place_malformed_json() {
    assert_indexed_mutation_is_archived(|bytes, _| {
        let mut bytes = bytes.to_owned();
        bytes.replace_range(0..1, "!");
        bytes
    })
    .await;
}

#[tokio::test]
async fn indexed_history_archives_in_place_missing_record_delimiter() {
    assert_indexed_mutation_is_archived(|bytes, _| {
        let mut bytes = bytes.to_owned();
        bytes.replace_range(bytes.len() - 1.., " ");
        bytes
    })
    .await;
}

#[tokio::test]
async fn replacement_with_unchanged_metadata_rebuilds_command_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let journal = JsonlJournal::open(&path).await.unwrap();
    let old = CommandId::new();
    let new = CommandId::new();
    journal
        .append(record(&old, CommandPhase::Accepted))
        .await
        .unwrap();
    let original = tokio::fs::read_to_string(&path).await.unwrap();
    let replacement = original.replace(&old.0.to_string(), &new.0.to_string());
    replace_preserving_length_and_modified(&path, replacement.as_bytes()).await;

    assert!(journal.history(old).await.unwrap().records.is_empty());
    let scan = journal.history(new.clone()).await.unwrap();
    assert_eq!(scan.records.len(), 1);
    assert_eq!(scan.records[0].command_id, new);
    assert_eq!(scan.records[0].sequence, 0);
    assert_eq!(scan.incompatible_records, 0);
}

#[tokio::test]
async fn replacement_with_unchanged_metadata_rebinds_durable_appends() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let journal = JsonlJournal::open(&path).await.unwrap();
    let id = CommandId::new();
    journal
        .append(record(&id, CommandPhase::Accepted))
        .await
        .unwrap();
    let original = tokio::fs::read(&path).await.unwrap();
    replace_preserving_length_and_modified(&path, &original).await;

    journal
        .append(record(&id, CommandPhase::Prepared))
        .await
        .unwrap();
    drop(journal);
    let scan = JsonlJournal::open(&path)
        .await
        .unwrap()
        .history(id)
        .await
        .unwrap();
    assert_eq!(
        scan.records.len(),
        2,
        "successful append must survive reopening the current path"
    );
    assert_eq!(scan.records[1].sequence, 1);
    assert_eq!(scan.records[1].phase, CommandPhase::Prepared);
}

#[tokio::test]
async fn damaged_replacement_with_unchanged_metadata_is_archived() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let journal = JsonlJournal::open(&path).await.unwrap();
    let id = CommandId::new();
    journal
        .append(record(&id, CommandPhase::Accepted))
        .await
        .unwrap();
    let mut damaged = tokio::fs::read(&path).await.unwrap();
    damaged[0] = b'!';
    replace_preserving_length_and_modified(&path, &damaged).await;

    let scan = journal.history(id).await.unwrap();
    assert!(scan.incompatible_records > 0);
    let archives = journal.archives().await;
    assert_eq!(archives.len(), 1);
    assert_eq!(tokio::fs::read(&archives[0]).await.unwrap(), damaged);
    assert_eq!(tokio::fs::read(&path).await.unwrap(), b"");
    let fresh = CommandId::new();
    journal
        .append(record(&fresh, CommandPhase::Accepted))
        .await
        .unwrap();
    drop(journal);
    let scan = JsonlJournal::open(&path)
        .await
        .unwrap()
        .history(fresh)
        .await
        .unwrap();
    assert_eq!(scan.records.len(), 1);
    assert_eq!(scan.incompatible_records, 0);
}

#[tokio::test]
async fn reopens_committed_history_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let command_id = CommandId::new();
    let journal = JsonlJournal::open(&path).await.unwrap();
    journal
        .append(record(&command_id, CommandPhase::Accepted))
        .await
        .unwrap();
    journal
        .append(record(&command_id, CommandPhase::Prepared))
        .await
        .unwrap();
    drop(journal);

    let reopened = JsonlJournal::open(&path).await.unwrap();
    let scan = reopened.history(command_id).await.unwrap();
    assert_eq!(scan.records.len(), 2);
    assert_eq!(scan.records[0].sequence, 0);
    assert_eq!(scan.records[1].sequence, 1);
    assert!(!scan.torn_tail);
}

#[tokio::test]
async fn archived_history_preserves_discovery_order_across_files_and_sparse_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let requested = CommandId::new();
    let unrelated = CommandId::new();
    for (name, first_sequence) in [("first", 20), ("second", 10)] {
        let archive = dir.path().join(format!("commands.jsonl.archive-{name}"));
        let mut bytes = Vec::new();
        for (id, sequence) in [
            (&requested, first_sequence),
            (&unrelated, 99),
            (&requested, first_sequence + 1),
        ] {
            let mut entry = record(id, CommandPhase::Accepted);
            entry.sequence = sequence;
            serde_json::to_writer(&mut bytes, &entry).unwrap();
            bytes.push(b'\n');
        }
        tokio::fs::write(archive, bytes).await.unwrap();
    }
    let journal = JsonlJournal::open(&path).await.unwrap();
    let archives = journal.archives().await;
    let mut expected = Vec::new();
    for archive in &archives {
        for line in tokio::fs::read_to_string(archive).await.unwrap().lines() {
            let entry: JournalRecord = serde_json::from_str(line).unwrap();
            if entry.command_id == requested {
                expected.push(entry.sequence);
            }
        }
    }
    assert_eq!(archives.len(), 2);
    let scan = journal.history(requested.clone()).await.unwrap();
    assert_eq!(scan.records.len(), 4);
    assert_eq!(
        scan.records
            .iter()
            .map(|entry| entry.sequence)
            .collect::<Vec<_>>(),
        expected
    );
    assert!(scan
        .records
        .iter()
        .all(|entry| entry.command_id == requested));
    assert!(scan.incompatible_records > 0);
    assert!(!scan.torn_tail);
}

#[tokio::test]
async fn non_regular_archive_directory_does_not_block_new_commands() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let archive = dir.path().join("commands.jsonl.archive-directory");
    tokio::fs::create_dir(&archive).await.unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();
    assert_eq!(journal.archives().await, vec![archive.clone()]);
    assert!(
        journal
            .history(CommandId::new())
            .await
            .unwrap()
            .incompatible_records
            > 0
    );

    let fresh = CommandId::new();
    journal
        .append(record(&fresh, CommandPhase::Accepted))
        .await
        .unwrap();
    let scan = journal.history(fresh.clone()).await.unwrap();
    assert_eq!(scan.records.len(), 1);
    assert_eq!(scan.incompatible_records, 0);
    assert!(archive.is_dir());
    drop(journal);
    let reopened = JsonlJournal::open(&path).await.unwrap();
    assert_eq!(reopened.history(fresh).await.unwrap().records.len(), 1);
}

#[tokio::test]
async fn storage_bounds_inspection_marks_oversized_records_incompatible() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(64 * 1024 * 1024 + 1).unwrap();
    let health = JsonlJournal::inspect(&path).await.unwrap();
    assert!(health.incompatible_records > 0);
    assert!(!health.torn_tail);
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        64 * 1024 * 1024 + 1
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn non_regular_journal_directory_is_preserved_before_starting_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    tokio::fs::create_dir(&path).await.unwrap();
    tokio::fs::write(path.join("preserved"), b"repair data")
        .await
        .unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();
    let archives = journal.archives().await;
    assert_eq!(archives.len(), 1);
    assert!(archives[0].is_dir());
    assert_eq!(
        tokio::fs::read(archives[0].join("preserved"))
            .await
            .unwrap(),
        b"repair data"
    );
    assert!(path.is_file());
    assert!(
        journal
            .history(CommandId::new())
            .await
            .unwrap()
            .incompatible_records
            > 0
    );
    let fresh = CommandId::new();
    journal
        .append(record(&fresh, CommandPhase::Accepted))
        .await
        .unwrap();
    drop(journal);
    let reopened = JsonlJournal::open(&path).await.unwrap();
    let scan = reopened.history(fresh).await.unwrap();
    assert_eq!(scan.records.len(), 1);
    assert_eq!(scan.incompatible_records, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn hardlinked_journal_is_archived_without_changing_the_other_link() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let alias = dir.path().join("other-history.jsonl");
    let old = CommandId::new();
    let bytes = format!(
        "{}\n",
        serde_json::to_string(&record(&old, CommandPhase::Accepted)).unwrap()
    );
    tokio::fs::write(&alias, &bytes).await.unwrap();
    std::fs::hard_link(&alias, &path).unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();
    let fresh = CommandId::new();
    journal
        .append(record(&fresh, CommandPhase::Accepted))
        .await
        .unwrap();
    assert_eq!(tokio::fs::read_to_string(&alias).await.unwrap(), bytes);
    let archives = journal.archives().await;
    assert_eq!(archives.len(), 1);
    assert_eq!(
        tokio::fs::read_to_string(&archives[0]).await.unwrap(),
        bytes
    );
    assert!(
        journal
            .history(old.clone())
            .await
            .unwrap()
            .incompatible_records
            > 0
    );
    assert!(matches!(
        journal.append(record(&old, CommandPhase::Prepared)).await,
        Err(workflow_journal::JournalError::UncertainCommand)
    ));
    drop(journal);
    let reopened = JsonlJournal::open(&path).await.unwrap();
    let scan = reopened.history(fresh).await.unwrap();
    assert_eq!(scan.records.len(), 1);
    assert_eq!(scan.records[0].sequence, 0);
    assert_eq!(scan.incompatible_records, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn hardlinked_journal_refresh_invalidates_authority_before_reading_or_appending() {
    for read_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.jsonl");
        let alias = dir.path().join("other-history.jsonl");
        let old = CommandId::new();
        let journal = JsonlJournal::open(&path).await.unwrap();
        journal
            .append(record(&old, CommandPhase::Accepted))
            .await
            .unwrap();
        let bytes = tokio::fs::read(&path).await.unwrap();
        std::fs::hard_link(&path, &alias).unwrap();
        if read_first {
            assert!(
                journal
                    .history(old.clone())
                    .await
                    .unwrap()
                    .incompatible_records
                    > 0
            );
        }
        let fresh = CommandId::new();
        journal
            .append(record(&fresh, CommandPhase::Accepted))
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&alias).await.unwrap(), bytes);
        assert_eq!(journal.archives().await.len(), 1);
        assert!(
            journal
                .history(old.clone())
                .await
                .unwrap()
                .incompatible_records
                > 0
        );
        assert!(matches!(
            journal.append(record(&old, CommandPhase::Prepared)).await,
            Err(workflow_journal::JournalError::UncertainCommand)
        ));
        let scan = journal.history(fresh).await.unwrap();
        assert_eq!(scan.records.len(), 1);
        assert_eq!(scan.records[0].sequence, 0);
        assert_eq!(scan.incompatible_records, 0);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn non_regular_journal_symlink_never_redirects_durable_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let target = dir.path().join("other-history.jsonl");
    let bytes = format!(
        "{}\n",
        serde_json::to_string(&record(&CommandId::new(), CommandPhase::Accepted)).unwrap()
    );
    tokio::fs::write(&target, &bytes).await.unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();
    let fresh = CommandId::new();
    journal
        .append(record(&fresh, CommandPhase::Accepted))
        .await
        .unwrap();
    assert_eq!(tokio::fs::read_to_string(&target).await.unwrap(), bytes);
    assert!(!tokio::fs::symlink_metadata(&path)
        .await
        .unwrap()
        .file_type()
        .is_symlink());
    let archives = journal.archives().await;
    assert_eq!(archives.len(), 1);
    assert_eq!(std::fs::read_link(&archives[0]).unwrap(), target);
    let scan = journal.history(fresh).await.unwrap();
    assert_eq!(scan.records.len(), 1);
    assert_eq!(scan.records[0].sequence, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn non_regular_journal_inspection_rejects_symlinks_without_mutating_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let target = dir.path().join("other-history.jsonl");
    tokio::fs::write(&target, b"not a journal").await.unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(matches!(
        JsonlJournal::inspect(&path).await,
        Err(workflow_journal::JournalError::Io(_))
    ));
    assert_eq!(std::fs::read_link(&path).unwrap(), target);
    assert_eq!(tokio::fs::read(&target).await.unwrap(), b"not a journal");
}

#[cfg(unix)]
#[tokio::test]
async fn non_regular_journal_fifo_is_archived_without_blocking() {
    const CHILD: &str = "BOBBY_TEST_JOURNAL_FIFO_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // A broken read/write FIFO holds its own writer open. Isolate the
        // regression so cancellation cannot strand a runtime blocking thread.
        let child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "non_regular_journal_fifo_is_archived_without_blocking",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let output =
            tokio::time::timeout(std::time::Duration::from_secs(5), child.wait_with_output())
                .await
                .expect("FIFO must not block journal startup or refresh")
                .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("starting a fresh journal"));
        return;
    }
    use std::os::unix::{ffi::OsStrExt, fs::FileTypeExt};
    for refresh in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.jsonl");
        let old = CommandId::new();
        let journal = if refresh {
            let journal = JsonlJournal::open(&path).await.unwrap();
            journal
                .append(record(&old, CommandPhase::Accepted))
                .await
                .unwrap();
            tokio::fs::rename(&path, dir.path().join("commands.jsonl.archive-original"))
                .await
                .unwrap();
            Some(journal)
        } else {
            None
        };
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let journal = match journal {
            Some(journal) => journal,
            None => JsonlJournal::open(&path).await.unwrap(),
        };
        let fresh = CommandId::new();
        journal
            .append(record(&fresh, CommandPhase::Accepted))
            .await
            .unwrap();
        let scan = journal.history(fresh.clone()).await.unwrap();
        assert_eq!(scan.records.len(), 1);
        assert_eq!(scan.records[0].sequence, 0);
        assert_eq!(scan.incompatible_records, 0);
        let archives = journal.archives().await;
        let fifo = archives
            .iter()
            .find(|archive| {
                std::fs::symlink_metadata(archive)
                    .unwrap()
                    .file_type()
                    .is_fifo()
            })
            .unwrap();
        assert!(matches!(
            JsonlJournal::inspect(fifo).await,
            Err(workflow_journal::JournalError::Io(_))
        ));
        if refresh {
            assert!(
                journal
                    .history(old.clone())
                    .await
                    .unwrap()
                    .incompatible_records
                    > 0
            );
            assert!(matches!(
                journal.append(record(&old, CommandPhase::Prepared)).await,
                Err(workflow_journal::JournalError::UncertainCommand)
            ));
        }
        drop(journal);
        let reopened = JsonlJournal::open(&path).await.unwrap();
        assert_eq!(reopened.history(fresh).await.unwrap().records.len(), 1);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn non_regular_archive_symlink_is_preserved_without_reading_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let target = dir.path().join("other-history.jsonl");
    let archive = dir.path().join("commands.jsonl.archive-symlink");
    let id = CommandId::new();
    let bytes = format!(
        "{}\n",
        serde_json::to_string(&record(&id, CommandPhase::Accepted)).unwrap()
    );
    tokio::fs::write(&target, &bytes).await.unwrap();
    std::os::unix::fs::symlink(&target, &archive).unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();
    let scan = journal.history(id).await.unwrap();
    assert!(scan.records.is_empty());
    assert!(scan.incompatible_records > 0);
    assert_eq!(std::fs::read_link(&archive).unwrap(), target);
    assert_eq!(tokio::fs::read_to_string(&target).await.unwrap(), bytes);
}

#[cfg(unix)]
#[tokio::test]
async fn non_regular_archive_fifo_does_not_wait_for_a_writer() {
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let archive = dir.path().join("commands.jsonl.archive-fifo");
    let name = std::ffi::CString::new(archive.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    // Keep a writer present so a broken blocking reader can be released after
    // the bounded assertion, rather than stranding a runtime blocking thread.
    let keeper = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&archive)
        .unwrap();
    let opened =
        tokio::time::timeout(std::time::Duration::from_secs(1), JsonlJournal::open(&path)).await;
    drop(keeper);
    let journal = opened
        .expect("archive FIFO must not block startup")
        .unwrap();
    assert!(
        journal
            .history(CommandId::new())
            .await
            .unwrap()
            .incompatible_records
            > 0
    );
    assert_eq!(journal.archives().await, vec![archive]);
}

#[tokio::test]
async fn non_regular_archive_replacement_remains_diagnostic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let archive = dir.path().join("commands.jsonl.archive-fixture");
    let id = CommandId::new();
    let bytes = format!(
        "{}\n",
        serde_json::to_string(&record(&id, CommandPhase::Accepted)).unwrap()
    );
    tokio::fs::write(&archive, bytes).await.unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();
    tokio::fs::remove_file(&archive).await.unwrap();
    tokio::fs::create_dir(&archive).await.unwrap();
    let scan = journal.history(id.clone()).await.unwrap();
    assert!(scan.records.is_empty());
    assert!(scan.incompatible_records > 0);
    assert!(matches!(
        journal.append(record(&id, CommandPhase::Prepared)).await,
        Err(workflow_journal::JournalError::UncertainCommand)
    ));
    assert!(archive.is_dir());
}

#[tokio::test]
async fn archived_history_seeks_to_the_next_indexed_record_after_an_early_newline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let archive = dir.path().join("commands.jsonl.archive-fixture");
    let requested = CommandId::new();
    let first = record(&requested, CommandPhase::Accepted);
    let mut second = first.clone();
    second.sequence = 1;
    second.phase = CommandPhase::Prepared;
    let first_line = format!("{}\n", serde_json::to_string(&first).unwrap());
    let second_line = format!("{}\n", serde_json::to_string(&second).unwrap());
    let original = format!("{first_line}{second_line}");
    tokio::fs::write(&archive, &original).await.unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();

    let mut changed = original.into_bytes();
    changed[..first_line.len()].fill(b' ');
    changed[0] = b'\n';
    tokio::fs::write(&archive, &changed).await.unwrap();
    let scan = journal.history(requested.clone()).await.unwrap();
    assert_eq!(scan.records.len(), 1);
    assert_eq!(scan.records[0].sequence, second.sequence);
    assert_eq!(scan.records[0].phase, second.phase);
    assert_eq!(scan.records[0].command_id, requested);
    assert!(scan.incompatible_records > 0);
    assert_eq!(tokio::fs::read(&archive).await.unwrap(), changed);
}

#[tokio::test]
async fn archived_history_never_returns_another_commands_record_from_a_stale_offset() {
    for prepend in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.jsonl");
        let archive = dir.path().join("commands.jsonl.archive-fixture");
        let requested = CommandId::new();
        let other = CommandId::new();
        let first = record(&requested, CommandPhase::Accepted);
        let mut second = first.clone();
        second.phase = CommandPhase::Prepared;
        second.sequence = 1;
        let first_line = format!("{}\n", serde_json::to_string(&first).unwrap());
        let second_line = format!("{}\n", serde_json::to_string(&second).unwrap());
        let original = format!("{first_line}{second_line}");
        tokio::fs::write(&archive, &original).await.unwrap();
        let journal = JsonlJournal::open(&path).await.unwrap();
        assert_eq!(
            journal
                .history(requested.clone())
                .await
                .unwrap()
                .records
                .len(),
            2
        );

        // Exercise an in-place ID rewrite and an insertion that shifts offsets.
        let other_line = first_line.replace(&requested.0.to_string(), &other.0.to_string());
        let changed = if prepend {
            format!("{other_line}{original}")
        } else {
            format!("{other_line}{second_line}")
        };
        tokio::fs::write(&archive, &changed).await.unwrap();
        let scan = journal.history(requested.clone()).await.unwrap();
        assert_eq!(scan.records.len(), 1);
        assert!(scan
            .records
            .iter()
            .all(|record| record.command_id == requested));
        assert!(scan.incompatible_records > 0);
        assert!(matches!(
            journal
                .append(record(&requested, CommandPhase::Executing))
                .await,
            Err(workflow_journal::JournalError::UncertainCommand)
        ));
        assert_eq!(tokio::fs::read(&archive).await.unwrap(), changed.as_bytes());
        let fresh = CommandId::new();
        journal
            .append(record(&fresh, CommandPhase::Accepted))
            .await
            .unwrap();
        let scan = journal.history(fresh).await.unwrap();
        assert_eq!(scan.records.len(), 1);
        assert_eq!(scan.incompatible_records, 0);
    }
}

#[tokio::test]
async fn archive_identity_probe_preserves_duplicate_key_and_invalid_record_handling() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let archive = dir.path().join("commands.jsonl.archive-fixture");
    let replaced = CommandId::new();
    let retained = CommandId::new();
    let invalidated = CommandId::new();
    let nested = CommandId::new();
    let malformed = CommandId::new();
    let non_object = CommandId::new();
    let contents = format!(
        concat!(
            "{{\"commandId\":\"{}\",\"commandId\":\"{}\",\"unused\":[null,{{\"x\":true}}]}}\n",
            "{{\"commandId\":\"{}\",\"commandId\":{{\"invalid\":true}}}}\n",
            "{{\"unused\":{{\"commandId\":\"{}\"}}}}\n",
            "{{\"commandId\":\"{}\",\"unused\":[}}\n",
            "[{{\"commandId\":\"{}\"}}]\n"
        ),
        replaced.0, retained.0, invalidated.0, nested.0, malformed.0, non_object.0
    );
    tokio::fs::write(&archive, contents.as_bytes())
        .await
        .unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();
    assert!(matches!(
        journal
            .append(record(&retained, CommandPhase::Accepted))
            .await,
        Err(workflow_journal::JournalError::UncertainCommand)
    ));
    assert_eq!(
        journal
            .history(retained)
            .await
            .unwrap()
            .incompatible_records,
        5
    );
    for id in [replaced, invalidated, nested, malformed, non_object] {
        journal
            .append(record(&id, CommandPhase::Accepted))
            .await
            .unwrap();
        assert_eq!(journal.history(id).await.unwrap().incompatible_records, 0);
    }
    assert_eq!(
        tokio::fs::read(&archive).await.unwrap(),
        contents.as_bytes()
    );
}

#[tokio::test]
async fn incompatible_archive_records_reserve_command_ids_without_blocking_new_commands() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let archive = dir.path().join("commands.jsonl.archive-fixture");
    let legacy = CommandId::new();
    let incompatible = CommandId::new();
    let torn = CommandId::new();
    let contents = format!(
        "{}\n\n{}\n{}",
        v1_navigate_line(0, &legacy),
        serde_json::json!({"commandId": incompatible, "sequence": "legacy"}),
        serde_json::json!({"commandId": torn})
    );
    tokio::fs::write(&archive, contents.as_bytes())
        .await
        .unwrap();

    let journal = JsonlJournal::open(&path).await.unwrap();
    for id in [&legacy, &incompatible, &torn] {
        let scan = journal.history(id.clone()).await.unwrap();
        assert!(scan.records.is_empty());
        assert_eq!(scan.incompatible_records, 3);
        assert!(scan.torn_tail);
        assert!(matches!(
            journal.append(record(id, CommandPhase::Accepted)).await,
            Err(workflow_journal::JournalError::UncertainCommand)
        ));
    }
    let fresh = CommandId::new();
    journal
        .append(record(&fresh, CommandPhase::Accepted))
        .await
        .unwrap();
    let scan = journal.history(fresh.clone()).await.unwrap();
    assert_eq!(scan.records.len(), 1);
    assert_eq!(scan.records[0].sequence, 0);
    assert_eq!(scan.incompatible_records, 0);
    assert!(!scan.torn_tail);
    assert_eq!(
        tokio::fs::read(&archive).await.unwrap(),
        contents.as_bytes()
    );
    drop(journal);
    let reopened = JsonlJournal::open(&path).await.unwrap();
    assert_eq!(reopened.history(fresh).await.unwrap().records.len(), 1);
    assert!(matches!(
        reopened
            .append(record(&legacy, CommandPhase::Accepted))
            .await,
        Err(workflow_journal::JournalError::UncertainCommand)
    ));
}

#[tokio::test]
async fn archives_and_reports_a_torn_final_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let command_id = CommandId::new();
    let journal = JsonlJournal::open(&path).await.unwrap();
    journal
        .append(record(&command_id, CommandPhase::Accepted))
        .await
        .unwrap();
    drop(journal);

    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .await
        .unwrap();
    file.write_all(br#"{"sequence":1,"recordedAt":"#)
        .await
        .unwrap();
    file.flush().await.unwrap();
    drop(file);

    let reopened = JsonlJournal::open(&path).await.unwrap();
    let scan = reopened.history(command_id.clone()).await.unwrap();
    assert_eq!(scan.records.len(), 1);
    assert!(scan.torn_tail);

    assert!(reopened
        .append(record(&command_id, CommandPhase::Prepared))
        .await
        .is_err());
    let fresh = CommandId::new();
    reopened
        .append(record(&fresh, CommandPhase::Accepted))
        .await
        .unwrap();
    drop(reopened);
    let recovered = JsonlJournal::open(&path).await.unwrap();
    let scan = recovered.history(command_id).await.unwrap();
    assert_eq!(scan.records.len(), 1);
    assert!(scan.torn_tail);
    assert!(scan.incompatible_records > 0);
    assert_eq!(
        recovered.history(fresh).await.unwrap().incompatible_records,
        0
    );
}

#[tokio::test]
async fn skips_records_written_under_an_older_schema_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let command_id = CommandId::new();
    let id = command_id.0;
    let contents = format!(
        "{}\n{}\n",
        v1_navigate_line(0, &command_id),
        format_args!(
            r#"{{"sequence":1,"recordedAt":"2026-07-22T16:31:49.077540Z","commandId":"{id}","phase":"prepared","envelope":null,"outcome":null}}"#
        )
    );
    tokio::fs::write(&path, contents).await.unwrap();

    let journal = JsonlJournal::open(&path).await.unwrap();
    let scan = journal.history(command_id.clone()).await.unwrap();
    assert_eq!(scan.incompatible_records, 1);
    assert_eq!(scan.records.len(), 1);
    assert_eq!(scan.records[0].phase, CommandPhase::Prepared);
    assert!(!scan.torn_tail);

    assert!(journal
        .append(record(&command_id, CommandPhase::Executing))
        .await
        .is_err());
    assert_eq!(JsonlJournal::inspect(&path).await.unwrap().bytes, 0);
}

#[tokio::test]
async fn skips_a_line_it_cannot_decode_and_keeps_appending() {
    let dir = tempfile::tempdir().unwrap();
    let command_id = CommandId::new();
    let id = command_id.0;

    let current_version = dir.path().join("current.jsonl");
    tokio::fs::write(
        &current_version,
        format!(
            r#"{{"sequence":0,"recordedAt":"2026-07-22T16:31:49.071530Z","commandId":"{id}","phase":"accepted","envelope":{{"schemaVersion":2,"commandId":"{id}","workflowId":"d92e7a46-e0b8-4072-a0a2-bf60afec1729","attemptId":"f03ae64b-e1c0-409d-a41f-64ed1834e218","sessionId":"9a81df15-5046-4bc8-9a53-a3059d7a6126","pageId":null,"deadline":"2026-07-22T16:32:49Z","command":{{"kind":"nonsense","input":{{}}}}}},"outcome":null}}
"#
        ),
    )
    .await
    .unwrap();
    let journal = JsonlJournal::open(&current_version)
        .await
        .expect("an unreadable line must not stop the journal from opening");
    let next = CommandId::new();
    journal
        .append(record(&next, CommandPhase::Accepted))
        .await
        .unwrap();
    assert_eq!(journal.history(next).await.unwrap().records[0].sequence, 0);
    let health = JsonlJournal::inspect(&current_version).await.unwrap();
    assert_eq!((health.records, health.incompatible_records), (1, 0));

    let no_version = dir.path().join("no-version.jsonl");
    tokio::fs::write(
        &no_version,
        "{\"sequence\":0,\"phase\":\"accepted\"}\nnot json at all\n",
    )
    .await
    .unwrap();
    JsonlJournal::open(&no_version)
        .await
        .expect("damaged lines must not stop the journal from opening");
    let health = JsonlJournal::inspect(&no_version).await.unwrap();
    assert_eq!((health.records, health.incompatible_records), (0, 0));
}

#[tokio::test]
async fn inspect_reports_torn_tail_without_truncating() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let command_id = CommandId::new();
    let journal = JsonlJournal::open(&path).await.unwrap();
    journal
        .append(record(&command_id, CommandPhase::Accepted))
        .await
        .unwrap();
    drop(journal);

    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .await
        .unwrap();
    file.write_all(br#"{"sequence":1,"recordedAt":"#)
        .await
        .unwrap();
    file.flush().await.unwrap();
    drop(file);

    let before = tokio::fs::read(&path).await.unwrap();
    let health = JsonlJournal::inspect(&path).await.unwrap();
    assert!(health.exists);
    assert!(health.torn_tail);
    assert_eq!(health.records, 1);
    let after = tokio::fs::read(&path).await.unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
async fn inspect_missing_file_is_empty_health() {
    let dir = tempfile::tempdir().unwrap();
    let health = JsonlJournal::inspect(dir.path().join("nope.jsonl"))
        .await
        .unwrap();
    assert!(!health.exists);
    assert_eq!(health.bytes, 0);
    assert!(!health.torn_tail);
}

#[tokio::test]
async fn inspection_counts_decodable_records_without_hiding_integrity_damage() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("commands.jsonl");
    let id = CommandId::new();
    let mut entry = record(&id, CommandPhase::Accepted);
    let mut bytes = b"\n \t\r\n".to_vec();
    // Both decodable records count, even though their sequence is duplicated.
    for _ in 0..2 {
        serde_json::to_writer(&mut bytes, &entry).unwrap();
        bytes.push(b'\n');
    }
    entry.sequence = 1;
    serde_json::to_writer(&mut bytes, &entry).unwrap();
    bytes.extend_from_slice(b"\n\xff\n");
    bytes.extend_from_slice(v1_navigate_line(2, &id).as_bytes());
    bytes.extend_from_slice(b"\n{\"sequence\":3");
    tokio::fs::write(&path, &bytes).await.unwrap();

    let health = JsonlJournal::inspect(&path).await.unwrap();
    assert!(health.exists);
    assert_eq!(health.records, 3);
    assert_eq!(health.incompatible_records, 3);
    assert!(health.torn_tail);
    assert_eq!(health.bytes, bytes.len() as u64);
    assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes);
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn command_decode_failure_sequence_hint_stays_high_water() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("commands.jsonl");
    let id = CommandId::new();
    let mut entry = record(&id, CommandPhase::Accepted);
    entry.sequence = 8;
    let mut bytes = b"{\"sequence\":9}\n".to_vec();
    serde_json::to_writer(&mut bytes, &entry).unwrap();
    bytes.push(b'\n');
    tokio::fs::write(&path, &bytes).await.unwrap();
    let health = JsonlJournal::inspect(&path).await.unwrap();
    assert_eq!(health.records, 1);
    assert_eq!(health.incompatible_records, 2);
    assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes);
}

#[tokio::test]
async fn serializes_concurrent_appends_with_unique_sequences() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let command_id = CommandId::new();
    let journal = Arc::new(JsonlJournal::open(&path).await.unwrap());

    let mut tasks = Vec::new();
    for _ in 0..32 {
        let journal = journal.clone();
        let command_id = command_id.clone();
        tasks.push(tokio::spawn(async move {
            journal
                .append(record(&command_id, CommandPhase::Accepted))
                .await
                .unwrap();
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    drop(journal);

    let reopened = JsonlJournal::open(&path).await.unwrap();
    let scan = reopened.history(command_id).await.unwrap();
    let sequences: Vec<_> = scan.records.iter().map(|record| record.sequence).collect();
    assert_eq!(sequences, (0..32).collect::<Vec<_>>());
}

#[tokio::test]
async fn hot_history_tracks_durable_appends_and_cold_records_remain_recoverable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let journal = JsonlJournal::open(&path).await.unwrap();
    let old = CommandId::new();
    journal
        .append(record(&old, CommandPhase::Accepted))
        .await
        .unwrap();
    assert_eq!(journal.history(old.clone()).await.unwrap().records.len(), 1);
    for _ in 0..130 {
        let id = CommandId::new();
        journal
            .append(record(&id, CommandPhase::Accepted))
            .await
            .unwrap();
        assert_eq!(journal.history(id).await.unwrap().records.len(), 1);
    }
    journal
        .append(record(&old, CommandPhase::Prepared))
        .await
        .unwrap();
    let history = journal.history(old.clone()).await.unwrap();
    assert_eq!(history.records.len(), 2);
    assert_eq!(history.records[0].sequence, 0);
    assert_eq!(history.records[1].sequence, 131);
    drop(journal);
    assert_eq!(
        JsonlJournal::open(path)
            .await
            .unwrap()
            .history(old)
            .await
            .unwrap()
            .records
            .len(),
        2
    );
}

#[tokio::test]
async fn a_corrupt_external_append_archives_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let journal = JsonlJournal::open(&path).await.unwrap();
    let id = CommandId::new();
    journal
        .append(record(&id, CommandPhase::Accepted))
        .await
        .unwrap();
    journal.history(id.clone()).await.unwrap();
    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .await
        .unwrap();
    file.write_all(b"bad-json\n").await.unwrap();
    file.sync_all().await.unwrap();
    let scan = journal.history(id).await.unwrap();
    assert_eq!(scan.records.len(), 1);
    assert!(scan.incompatible_records > 0);
    assert_eq!(JsonlJournal::inspect(&path).await.unwrap().bytes, 0);
}

#[tokio::test]
async fn corruption_is_archived_intact_and_new_commands_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let damaged = b"bad-json\nunfinished";
    tokio::fs::write(&path, damaged).await.unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();
    assert_eq!(tokio::fs::read(&path).await.unwrap(), b"");
    let mut files = tokio::fs::read_dir(dir.path()).await.unwrap();
    let mut archived = false;
    while let Some(file) = files.next_entry().await.unwrap() {
        if file.path() != path {
            assert_eq!(tokio::fs::read(file.path()).await.unwrap(), damaged);
            archived = true;
        }
    }
    assert!(archived, "damage must be preserved for later repair");
    let old = CommandId::new();
    assert!(
        journal
            .history(old.clone())
            .await
            .unwrap()
            .incompatible_records
            > 0
    );
    let fresh = CommandId::new();
    journal
        .append(record(&fresh, CommandPhase::Accepted))
        .await
        .unwrap();
    drop(journal);
    let reopened = JsonlJournal::open(&path).await.unwrap();
    let scan = reopened.history(fresh).await.unwrap();
    assert_eq!(scan.records.len(), 1);
    assert_eq!(scan.incompatible_records, 0);
    assert!(reopened.history(old).await.unwrap().incompatible_records > 0);
}
