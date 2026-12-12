use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use intent_engine::CorpusLine;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::upstream::ProposeInput;
use crate::wire::ProposeResponse;

/// Configuration for the vision data collector.
#[derive(Debug, Clone)]
pub struct DataCollectorConfig {
    /// Output directory for collected data (default: "data/vision/")
    pub output_dir: PathBuf,
    /// Enable data collection (default: false)
    pub enabled: bool,
    /// Collection interval in milliseconds (default: 1000)
    pub flush_interval_ms: u64,
}

impl Default for DataCollectorConfig {
    fn default() -> Self {
        Self {
            output_dir: PathBuf::from("data/vision/"),
            enabled: false,
            flush_interval_ms: 1000,
        }
    }
}

/// A single training example collected from a vision proposal.
#[derive(Debug, Serialize)]
pub struct VisionTrainingExample {
    pub privacy_version: u8,
    /// Base64 encoded PNG screenshot
    pub image_b64: String,
    /// User's stated purpose (e.g., "Fill login form")
    pub purpose: String,
    /// Intent type (locate, typeText, extractValue, etc.)
    pub intent_kind: String,
    /// Stuck reason (targetMissing, targetAmbiguous, etc.)
    pub stuck: String,
    /// Optional context: URL, candidates, recent commands
    pub context: Option<serde_json::Value>,
    /// Model's response (confidence + action)
    pub model_response: Option<serde_json::Value>,
    /// Whether the action succeeded (set by runtime)
    pub success: Option<bool>,
    /// Journey name
    pub journey: Option<String>,
    /// Step within journey
    pub step: Option<String>,
    /// Optional error message
    #[serde(skip_serializing)]
    pub error_message: Option<String>,
    /// Timestamp
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Run ID (groups examples from same run)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Model name used
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    /// SHA256 of image for deduplication
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_hash: Option<String>,
}

impl VisionTrainingExample {
    // A flat training record: every argument is one of the struct's own
    // fields, so the arity is the record's width rather than a signature
    // that wants splitting.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        input: &ProposeInput,
        response: Option<ProposeResponse>,
        journey: Option<String>,
        step: Option<String>,
        success: Option<bool>,
        error_message: Option<String>,
        run_id: Option<String>,
        model_name: Option<String>,
    ) -> Option<Self> {
        let screenshot_png_b64 = input.corpus_screenshot_png_b64.clone()?;
        // Compute image hash
        let image_hash = if !screenshot_png_b64.is_empty() {
            let bytes = base64::Engine::decode(
                &base64::engine::general_purpose::STANDARD,
                &screenshot_png_b64,
            )
            .unwrap_or_default();
            let hash = Sha256::digest(&bytes);
            Some(format!("{:02x?}", hash).replace([' ', ':'], ""))
        } else {
            None
        };

        // Extract model response
        let model_response = response.map(|r| {
            let action = serde_json::to_value(&r.action).unwrap_or_default();
            let action = intent_engine::sanitize_corpus_action(&action, None);
            serde_json::json!({
                "confidence": r.confidence,
                "action": action,
            })
        });

        // Extract context
        let context = input.context.as_ref().map(|c| {
            serde_json::json!({
                "url": c.url.as_deref().and_then(intent_engine::sanitize_corpus_url),
                "candidates": c.candidates.iter().map(|candidate| serde_json::json!({
                    "role": intent_engine::sanitize_corpus_label(&candidate.role),
                    "name": intent_engine::sanitize_corpus_label(&candidate.name),
                    "ordinal": candidate.ordinal,
                })).collect::<Vec<_>>(),
                "recentCommandKinds": c.recent_command_kinds.iter()
                    .map(|kind| intent_engine::sanitize_corpus_label(kind))
                    .collect::<Vec<_>>(),
            })
        });

        Some(Self {
            privacy_version: 1,
            image_b64: screenshot_png_b64,
            purpose: intent_engine::sanitize_corpus_label(&input.purpose),
            intent_kind: intent_engine::sanitize_corpus_label(&input.intent_kind),
            stuck: intent_engine::sanitize_corpus_label(&input.stuck),
            context,
            model_response,
            success,
            journey: journey.map(|value| intent_engine::sanitize_corpus_label(&value)),
            step: step.map(|value| intent_engine::sanitize_corpus_label(&value)),
            error_message: error_message.map(|_| "[redacted]".into()),
            timestamp: Some(types::WireTimestamp::now().rfc3339()),
            run_id: run_id.map(|value| intent_engine::sanitize_corpus_label(&value)),
            model_name: model_name.map(|value| intent_engine::sanitize_corpus_model(&value)),
            image_hash,
        })
    }
}

const MAX_PENDING_BYTES: usize = 32 * 1024 * 1024;
const MAX_PENDING_ROWS: usize = 100;
const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CollectionStats {
    pub written: usize,
    pub dropped: usize,
    pub pending: usize,
    pub pending_bytes: usize,
}

#[derive(Default)]
struct Queue {
    batch: Vec<(CorpusLine, bool)>,
    stats: CollectionStats,
    pending_success: usize,
    flush: bool,
    closed: bool,
}

#[derive(Default)]
struct Writer {
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Writer {
    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn enqueue(&self, row: CorpusLine, success: bool) {
        let mut queue = self.lock();
        if queue.stats.pending >= MAX_PENDING_ROWS
            || queue.stats.pending_bytes + row.buffered_bytes() > MAX_PENDING_BYTES
        {
            queue.stats.dropped += 1;
            return;
        }
        queue.stats.pending += 1;
        queue.stats.pending_bytes += row.buffered_bytes();
        queue.pending_success += usize::from(success);
        queue.batch.push((row, success));
        self.changed.notify_one();
    }

    fn run(&self, path: PathBuf, interval: Duration) {
        loop {
            let mut queue = self
                .changed
                .wait_while(self.lock(), |q| q.batch.is_empty() && !q.closed)
                .unwrap_or_else(|error| error.into_inner());
            if queue.batch.is_empty() {
                return;
            }
            queue = self
                .changed
                .wait_timeout_while(queue, interval, |q| {
                    !q.closed && !q.flush && q.stats.pending < MAX_PENDING_ROWS
                })
                .unwrap_or_else(|error| error.into_inner())
                .0;
            let batch = std::mem::take(&mut queue.batch);
            queue.flush = false;
            drop(queue);
            // Include rows being written in the byte limit and pending totals.
            for (row, success) in batch {
                let result = row.append(&path);
                let mut queue = self.lock();
                queue.stats.pending -= 1;
                queue.stats.pending_bytes -= row.buffered_bytes();
                queue.pending_success -= usize::from(success);
                match result {
                    Ok(()) => queue.stats.written += 1,
                    Err(error) => {
                        queue.stats.dropped += 1;
                        let dropped = queue.stats.dropped;
                        drop(queue);
                        if dropped.is_power_of_two() {
                            let _ = writeln!(
                                std::io::stderr(),
                                "vision collector write failed ({:?}), dropped {}",
                                error.kind(),
                                dropped
                            );
                        }
                    }
                }
                self.changed.notify_all();
            }
        }
    }

    fn drain(&self, close: bool) {
        let mut queue = self.lock();
        queue.closed |= close;
        queue.flush = true;
        self.changed.notify_all();
        let (queue, timeout) = self
            .changed
            .wait_timeout_while(queue, DRAIN_TIMEOUT, |q| q.stats.pending > 0)
            .unwrap_or_else(|error| error.into_inner());
        let pending = queue.stats.pending;
        drop(queue);
        if timeout.timed_out() && pending > 0 {
            let _ = writeln!(
                std::io::stderr(),
                "vision collector drain timed out with {} pending rows",
                pending
            );
        }
    }
}

/// Buffer complete privacy-filtered rows without holding the request open for disk I/O.
pub struct VisionDataCollector {
    config: DataCollectorConfig,
    active: bool,
    writer: Arc<Writer>,
}

impl VisionDataCollector {
    pub fn new(config: DataCollectorConfig) -> Self {
        let writer = Arc::new(Writer::default());
        let active = config.enabled && {
            let worker = Arc::clone(&writer);
            let path = config.output_dir.join("training_data.jsonl");
            let interval = Duration::from_millis(config.flush_interval_ms);
            let result = std::fs::create_dir_all(&config.output_dir)
                .and_then(|_| set_private_dir_permissions(&config.output_dir))
                .and_then(|_| {
                    std::thread::Builder::new()
                        .name("vision-collector".into())
                        .spawn(move || worker.run(path, interval))
                });
            if let Err(error) = result {
                let _ = writeln!(
                    std::io::stderr(),
                    "vision collector unavailable ({:?})",
                    error.kind()
                );
                false
            } else {
                true
            }
        };
        Self {
            config,
            active,
            writer,
        }
    }

    pub fn config(&self) -> &DataCollectorConfig {
        &self.config
    }

    /// Log a vision proposal for training data collection.
    // Mirrors `VisionTrainingExample::new`'s flat record, one argument per
    // field.
    #[allow(clippy::too_many_arguments)]
    pub fn log_proposal(
        &self,
        input: &ProposeInput,
        response: Option<ProposeResponse>,
        journey: Option<String>,
        step: Option<String>,
        success: Option<bool>,
        error_message: Option<String>,
        run_id: Option<String>,
        model_name: Option<String>,
    ) {
        if !self.config.enabled {
            return;
        }
        if !self.active
            || input
                .corpus_screenshot_png_b64
                .as_ref()
                .is_some_and(|s| s.len() > CorpusLine::LIMIT)
        {
            self.writer.lock().stats.dropped += 1;
            return;
        }

        let Some(example) = VisionTrainingExample::new(
            input,
            response,
            journey,
            step,
            success,
            error_message,
            run_id,
            model_name,
        ) else {
            return;
        };

        match CorpusLine::encode(&example) {
            Ok(row) => self.writer.enqueue(row, success == Some(true)),
            Err(_) => self.writer.lock().stats.dropped += 1,
        }
    }

    /// Request an immediate flush, waiting at most the shutdown deadline.
    pub fn flush(&self) {
        if self.active {
            self.writer.drain(false);
        }
    }

    pub fn collection_stats(&self) -> CollectionStats {
        self.writer.lock().stats
    }

    /// Pending examples and the subset marked successful.
    pub fn stats(&self) -> (usize, usize) {
        let queue = self.writer.lock();
        (queue.stats.pending, queue.pending_success)
    }
}

impl Drop for VisionDataCollector {
    fn drop(&mut self) {
        if self.active {
            self.writer.drain(true);
        }
    }
}

#[cfg(unix)]
fn set_private_dir_permissions(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn set_private_dir_permissions(_path: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_example_creation() {
        let example = VisionTrainingExample::new(
            &ProposeInput {
                purpose: "Enter maya@atlas.example in the email field".into(),
                intent_kind: "locate".into(),
                stuck: "targetMissing".into(),
                screenshot_png_b64: Some("dGVzdA==".to_string()),
                corpus_screenshot_png_b64: Some("dGVzdA==".to_string()),
                context: None,
            },
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("sanitized screenshot");

        assert_eq!(example.purpose, "Enter [redacted] in the email field");
        assert_eq!(example.intent_kind, "locate");
        assert!(example.image_hash.is_some());
    }

    #[test]
    fn candidate_actions_are_collected_as_index_only() {
        let input = ProposeInput {
            purpose: "select the target".into(),
            intent_kind: "fill".into(),
            stuck: "targetMissing".into(),
            screenshot_png_b64: Some("dGVzdA==".into()),
            corpus_screenshot_png_b64: Some("dGVzdA==".into()),
            context: None,
        };

        for action in [
            crate::wire::VisionAction::TypeIntoCandidate { index: 0 },
            crate::wire::VisionAction::ExtractFromCandidate { index: 1 },
        ] {
            let example = VisionTrainingExample::new(
                &input,
                Some(ProposeResponse {
                    confidence: 0.9,
                    action,
                }),
                None,
                None,
                Some(true),
                None,
                None,
                None,
            )
            .expect("sanitized screenshot");
            let action = &example.model_response.expect("response")["action"];
            assert!(matches!(
                action["kind"].as_str(),
                Some("typeIntoCandidate" | "extractFromCandidate")
            ));
            assert!(action["index"].is_u64());
            assert!(action.get("text").is_none());
            assert!(action.get("value").is_none());
            assert!(action.get("clear_first").is_none());
        }
    }

    #[test]
    fn legacy_payload_actions_are_not_persisted() {
        let input = ProposeInput {
            purpose: "fill password".into(),
            intent_kind: "fill".into(),
            stuck: "targetMissing".into(),
            screenshot_png_b64: Some("cmF3".into()),
            corpus_screenshot_png_b64: Some("c2FuaXRpemVk".into()),
            context: None,
        };
        let example = VisionTrainingExample::new(
            &input,
            Some(ProposeResponse {
                confidence: 0.9,
                action: crate::wire::VisionAction::TypeText {
                    text: "must-not-survive".into(),
                },
            }),
            None,
            None,
            Some(true),
            Some("Authorization: Bearer must-not-survive".into()),
            None,
            None,
        )
        .expect("sanitized screenshot");
        let encoded = serde_json::to_string(&example).unwrap();
        assert_eq!(example.model_response.unwrap()["action"]["kind"], "abstain");
        assert!(!encoded.contains("must-not-survive"));
        assert!(!encoded.contains("error_message"));
    }

    #[test]
    fn raw_only_input_is_not_collectable() {
        let input = ProposeInput {
            purpose: "fill password".into(),
            intent_kind: "fill".into(),
            stuck: "targetMissing".into(),
            screenshot_png_b64: Some("cmF3".into()),
            corpus_screenshot_png_b64: None,
            context: None,
        };
        assert!(
            VisionTrainingExample::new(&input, None, None, None, None, None, None, None,).is_none()
        );
    }

    #[test]
    fn collection_stays_disabled_when_private_storage_cannot_be_created() {
        let unique = format!(
            "bobby-vision-collector-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let output_dir = std::env::temp_dir().join(unique);
        std::fs::write(&output_dir, b"not a directory").unwrap();
        let collector = VisionDataCollector::new(DataCollectorConfig {
            output_dir: output_dir.clone(),
            enabled: true,
            flush_interval_ms: 0,
        });
        let input = ProposeInput {
            purpose: "select the target".into(),
            intent_kind: "locate".into(),
            stuck: "targetMissing".into(),
            screenshot_png_b64: Some("cmF3".into()),
            corpus_screenshot_png_b64: Some("c2FuaXRpemVk".into()),
            context: None,
        };

        collector.log_proposal(&input, None, None, None, None, None, None, None);

        assert_eq!(collector.stats(), (0, 0));
        assert_eq!(std::fs::read(&output_dir).unwrap(), b"not a directory");
        std::fs::remove_file(output_dir).unwrap();
    }
    #[test]
    fn disabled_collection_is_idle_and_shutdown_drains_only_accepted_rows() {
        let dir = std::env::temp_dir().join(format!(
            "collector-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let input = ProposeInput {
            purpose: "Save".into(),
            intent_kind: "locate".into(),
            stuck: "targetMissing".into(),
            screenshot_png_b64: None,
            corpus_screenshot_png_b64: Some("dGVzdA==".into()),
            context: None,
        };
        let log = |collector: &VisionDataCollector| {
            collector.log_proposal(&input, None, None, None, None, None, None, None);
        };
        let mut config = DataCollectorConfig {
            enabled: false,
            output_dir: dir.clone(),
            flush_interval_ms: 60_000,
        };
        let disabled = VisionDataCollector::new(config.clone());
        log(&disabled);
        assert_eq!(disabled.collection_stats(), CollectionStats::default());
        assert!(!dir.exists());

        config.enabled = true;
        let path = dir.join("training_data.jsonl");
        let collector = VisionDataCollector::new(config);
        std::fs::create_dir(&path).unwrap();
        log(&collector);
        collector.flush();
        assert_eq!(collector.collection_stats().dropped, 1);
        std::fs::remove_dir(&path).unwrap();
        log(&collector);
        assert_eq!(collector.collection_stats().pending, 1);
        drop(collector);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn writer_limits_buffered_bytes_and_row_count() {
        let writer = Writer::default();
        let large = "x".repeat(11 * 1024 * 1024);
        for _ in 0..3 {
            writer.enqueue(CorpusLine::encode(&large).unwrap(), false);
        }
        let stats = writer.lock().stats;
        assert!(stats.pending_bytes <= MAX_PENDING_BYTES);
        assert!(stats.dropped > 0);
        assert_eq!(stats.pending + stats.dropped, 3);
        for _ in 0..=MAX_PENDING_ROWS {
            writer.enqueue(CorpusLine::encode(&"x").unwrap(), false);
        }
        let stats = writer.lock().stats;
        assert!(stats.pending <= MAX_PENDING_ROWS);
        assert_eq!(stats.pending + stats.dropped, MAX_PENDING_ROWS + 4);
    }
}
