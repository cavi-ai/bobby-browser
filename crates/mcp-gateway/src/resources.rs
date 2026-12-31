use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    ops::Bound::{Excluded, Included, Unbounded},
    path::PathBuf,
    sync::Arc,
};

use artifact_store::{ArtifactRecord, ArtifactStore};
use interface_core::{
    ArtifactContent, ArtifactReader, ArtifactReference, CapabilityHandle, InterfaceResult,
};
use sha2::Digest as _;
use tokio::sync::RwLock;
use types::{
    CommandEnvelope, CommandOutcome, ErrorLayer, Evidence, InterfaceError, InterfaceErrorCode,
    PrincipalId, RequestContext, SessionId,
};

const MAX_DOWNLOAD_PREVIEW_BYTES: usize = 4 * 1024;
const ARTIFACT_PAGE_SIZE: usize = 64;
const ARTIFACT_CURSOR_PREFIX: &str = "artifact-v1:";

type ArtifactEntries = BTreeMap<(uuid::Uuid, String), (SessionId, ArtifactReference)>;

struct DownloadPreview {
    filename: String,
    text: String,
    truncated: bool,
}

#[derive(Clone)]
pub struct ArtifactResources {
    reader: Option<ArtifactReader>,
    entries: Arc<RwLock<ArtifactEntries>>,
    max_entries: usize,
    artifact_store: Option<ArtifactStore>,
    downloads_root: Option<PathBuf>,
    max_download_bytes: usize,
    #[cfg(test)]
    list_test_gate: Option<Arc<ArtifactListTestGate>>,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct ArtifactListTestGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(test)]
impl ArtifactListTestGate {
    pub(crate) async fn wait_until_entered(&self) {
        self.entered.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_one();
    }
}

impl Default for ArtifactResources {
    fn default() -> Self {
        Self {
            reader: None,
            entries: Arc::new(RwLock::new(BTreeMap::new())),
            max_entries: 1,
            artifact_store: None,
            downloads_root: None,
            max_download_bytes: 1,
            #[cfg(test)]
            list_test_gate: None,
        }
    }
}

impl ArtifactResources {
    pub fn new(reader: ArtifactReader, max_entries: usize) -> Self {
        assert!(max_entries > 0, "artifact resource bound must be positive");
        Self {
            reader: Some(reader),
            entries: Arc::new(RwLock::new(BTreeMap::new())),
            max_entries,
            artifact_store: None,
            downloads_root: None,
            max_download_bytes: 1,
            #[cfg(test)]
            list_test_gate: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_list_test_gate(mut self, gate: Arc<ArtifactListTestGate>) -> Self {
        self.list_test_gate = Some(gate);
        self
    }

    pub fn production(
        reader: ArtifactReader,
        artifact_store: ArtifactStore,
        downloads_root: impl Into<PathBuf>,
        max_download_bytes: usize,
        max_entries: usize,
    ) -> Self {
        assert!(
            max_download_bytes > 0,
            "download import bound must be positive"
        );
        let mut resources = Self::new(reader, max_entries);
        resources.artifact_store = Some(artifact_store);
        resources.downloads_root = Some(downloads_root.into());
        resources.max_download_bytes = max_download_bytes;
        resources
    }

    pub(crate) fn max_download_bytes(&self) -> usize {
        self.max_download_bytes
    }

    pub(crate) fn downloads_root(&self) -> Option<&std::path::Path> {
        self.downloads_root.as_deref()
    }

    async fn register_trusted(
        &self,
        principal: &PrincipalId,
        session_id: SessionId,
        reference: ArtifactReference,
    ) -> Result<(), ArtifactCatalogFull> {
        let key = (*principal.as_uuid(), reference.artifact_id().to_owned());
        let mut entries = self.entries.write().await;
        if entries.len() >= self.max_entries && !entries.contains_key(&key) {
            return Err(ArtifactCatalogFull);
        }
        entries.insert(key, (session_id, reference));
        Ok(())
    }

    /// Admits runtime artifact evidence only after `ArtifactReader` independently verifies the
    /// committed artifact and issues an opaque reference. Caller-provided MCP arguments never
    /// provide a path, ownership assertion, or `ArtifactRecord`.
    pub(crate) async fn register_outcome(
        &self,
        handle: &CapabilityHandle,
        context: &RequestContext,
        envelope: &CommandEnvelope,
        outcome: &CommandOutcome,
    ) -> ArtifactAdmission {
        let mut admission = ArtifactAdmission::default();
        let evidence = match outcome {
            CommandOutcome::Completed { evidence, .. }
            | CommandOutcome::NeedsReconciliation { evidence, .. }
            | CommandOutcome::Failed { evidence, .. } => evidence,
            _ => return admission,
        };
        for item in evidence {
            let (kind, result) = match item {
                Evidence::Screenshot {
                    artifact_id,
                    media_type,
                    width,
                    height,
                    bytes,
                    sha256,
                    ..
                } => {
                    admission.attempted += 1;
                    let result = envelope
                        .page_id
                        .clone()
                        .ok_or_else(|| resource_error(context, InterfaceErrorCode::InvalidRequest));
                    let result = match result {
                        Ok(page_id) => {
                            let record = ArtifactRecord {
                                artifact_id: artifact_id.clone(),
                                page_id,
                                media_type: media_type.clone(),
                                width: *width,
                                height: *height,
                                bytes: *bytes,
                                sha256: sha256.clone(),
                            };
                            self.admit_record(handle, context, envelope, &record).await
                        }
                        Err(error) => Err(error),
                    };
                    ("screenshot", result)
                }
                Evidence::Download {
                    filename,
                    path,
                    bytes,
                    sha256,
                    ..
                } => {
                    admission.attempted += 1;
                    admission.download_uris.insert(sha256.clone(), None);
                    let result = self
                        .download_record(context, envelope, filename, path, *bytes, sha256)
                        .await;
                    let result = match result {
                        Ok((record, preview)) => {
                            if let Some(preview) = preview {
                                admission.download_previews.push(preview);
                            }
                            self.admit_record(handle, context, envelope, &record).await
                        }
                        Err(error) => Err(error),
                    };
                    ("download", result)
                }
                _ => continue,
            };
            match result {
                Ok(artifact_id) => {
                    admission.admitted += 1;
                    if let Evidence::Download { sha256, .. } = item {
                        admission
                            .download_uris
                            .insert(sha256.clone(), Some(format!("artifact://{artifact_id}")));
                    }
                }
                Err(error) => admission.failures.push(ArtifactAdmissionFailure {
                    kind,
                    code: error.code,
                }),
            }
        }
        admission
    }

    async fn admit_record(
        &self,
        handle: &CapabilityHandle,
        context: &RequestContext,
        envelope: &CommandEnvelope,
        record: &ArtifactRecord,
    ) -> InterfaceResult<String> {
        let reader = self
            .reader
            .as_ref()
            .ok_or_else(|| resource_error(context, InterfaceErrorCode::ArtifactDenied))?;
        let reference = reader
            .register(handle, context, &envelope.session_id, record)
            .await?;
        let artifact_id = reference.artifact_id().to_owned();
        self.register_trusted(
            handle.principal_id(),
            envelope.session_id.clone(),
            reference,
        )
        .await
        .map_err(|_| resource_error(context, InterfaceErrorCode::ResourceExhausted))?;
        Ok(artifact_id)
    }

    async fn download_record(
        &self,
        context: &RequestContext,
        envelope: &CommandEnvelope,
        filename: &str,
        path: &str,
        expected_bytes: u64,
        expected_sha256: &str,
    ) -> InterfaceResult<(ArtifactRecord, Option<DownloadPreview>)> {
        let page_id = envelope
            .page_id
            .clone()
            .ok_or_else(|| resource_error(context, InterfaceErrorCode::InvalidRequest))?;
        if path == expected_sha256 && valid_sha256(path) {
            let store = self
                .artifact_store
                .as_ref()
                .ok_or_else(|| resource_error(context, InterfaceErrorCode::ArtifactDenied))?;
            let bytes = store
                .get(&envelope.session_id, path)
                .await
                .map_err(|_| resource_error(context, InterfaceErrorCode::ArtifactDenied))?;
            if bytes.len() as u64 != expected_bytes
                || hex::encode(sha2::Sha256::digest(&bytes)) != expected_sha256
            {
                return Err(resource_error(context, InterfaceErrorCode::ArtifactDenied));
            }
            return Ok((
                ArtifactRecord {
                    artifact_id: path.to_owned(),
                    page_id,
                    media_type: "application/octet-stream".to_owned(),
                    width: 0,
                    height: 0,
                    bytes: expected_bytes,
                    sha256: expected_sha256.to_owned(),
                },
                download_preview(filename, &bytes),
            ));
        }
        let store = self
            .artifact_store
            .as_ref()
            .ok_or_else(|| resource_error(context, InterfaceErrorCode::ArtifactDenied))?;
        let downloads_root = self
            .downloads_root
            .as_ref()
            .ok_or_else(|| resource_error(context, InterfaceErrorCode::ArtifactDenied))?;
        let session_root = downloads_root.join(envelope.session_id.0.to_string());
        let canonical_root = tokio::fs::canonicalize(session_root)
            .await
            .map_err(|_| resource_error(context, InterfaceErrorCode::ArtifactDenied))?;
        let canonical_path = tokio::fs::canonicalize(path)
            .await
            .map_err(|_| resource_error(context, InterfaceErrorCode::ArtifactDenied))?;
        if !canonical_path.starts_with(&canonical_root) {
            return Err(resource_error(context, InterfaceErrorCode::ArtifactDenied));
        }
        let metadata = tokio::fs::metadata(&canonical_path)
            .await
            .map_err(|_| resource_error(context, InterfaceErrorCode::ArtifactDenied))?;
        if !metadata.is_file()
            || metadata.len() != expected_bytes
            || metadata.len() > self.max_download_bytes as u64
        {
            return Err(resource_error(context, InterfaceErrorCode::ArtifactDenied));
        }
        let bytes = tokio::fs::read(&canonical_path)
            .await
            .map_err(|_| resource_error(context, InterfaceErrorCode::ArtifactDenied))?;
        if bytes.len() as u64 != expected_bytes
            || hex::encode(sha2::Sha256::digest(&bytes)) != expected_sha256
        {
            return Err(resource_error(context, InterfaceErrorCode::ArtifactDenied));
        }
        let preview = download_preview(filename, &bytes);
        let record = store
            .put(
                &envelope.session_id,
                &page_id,
                "application/octet-stream",
                safe_extension(filename),
                &bytes,
                self.max_download_bytes,
            )
            .await
            .map_err(|_| resource_error(context, InterfaceErrorCode::ArtifactDenied))?;
        Ok((record, preview))
    }

    pub(crate) async fn list_page(
        &self,
        principal: &PrincipalId,
        cursor: Option<&str>,
    ) -> Option<(Vec<String>, Option<String>)> {
        let entries = self.entries.read().await;
        let principal = *principal.as_uuid();
        let start = match cursor {
            Some(cursor) => {
                let id = cursor.strip_prefix(ARTIFACT_CURSOR_PREFIX)?;
                if id.is_empty() || id.len() > 64 {
                    return None;
                }
                let key = (principal, id.to_owned());
                if !entries.contains_key(&key) {
                    return None;
                }
                Excluded(key)
            }
            None => Included((principal, String::new())),
        };
        let mut ids: Vec<_> = entries
            .range((start, Unbounded))
            .take_while(|((owner, _), _)| *owner == principal)
            .take(ARTIFACT_PAGE_SIZE + 1)
            .map(|((_, id), _)| id.clone())
            .collect();
        let next = if ids.len() > ARTIFACT_PAGE_SIZE {
            ids.pop();
            ids.last().map(|id| format!("{ARTIFACT_CURSOR_PREFIX}{id}"))
        } else {
            None
        };
        Some((ids, next))
    }

    pub(crate) async fn filter_admitted(
        &self,
        principal: &PrincipalId,
        ids: &BTreeSet<String>,
    ) -> Vec<String> {
        #[cfg(test)]
        if let Some(gate) = &self.list_test_gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        if ids.is_empty() {
            return Vec::new();
        }
        let entries = self.entries.read().await;
        ids.iter()
            .cloned()
            .map(|id| (*principal.as_uuid(), id))
            .filter(|key| entries.contains_key(key))
            .map(|(_, id)| id)
            .collect()
    }

    pub(crate) async fn read(
        &self,
        handle: &CapabilityHandle,
        context: &RequestContext,
        artifact_id: &str,
    ) -> InterfaceResult<Option<ArtifactContent>> {
        let Some(reader) = &self.reader else {
            return Ok(None);
        };
        let key = (*handle.principal_id().as_uuid(), artifact_id.to_owned());
        let Some((session_id, reference)) = self.entries.read().await.get(&key).cloned() else {
            return Ok(None);
        };
        reader
            .read(handle, context, &session_id, &reference)
            .await
            .map(Some)
    }
}

#[derive(Default)]
pub(crate) struct ArtifactAdmission {
    attempted: usize,
    admitted: usize,
    download_uris: BTreeMap<String, Option<String>>,
    failures: Vec<ArtifactAdmissionFailure>,
    download_previews: Vec<DownloadPreview>,
}

struct ArtifactAdmissionFailure {
    kind: &'static str,
    code: InterfaceErrorCode,
}

impl ArtifactAdmission {
    pub(crate) fn apply_to_mcp_value(
        &self,
        value: &mut serde_json::Value,
        command_id: &types::CommandId,
    ) {
        redact_download_paths(value, &self.download_uris);
        if self.failures.is_empty() {
            return;
        }
        let status = if self.admitted == 0 {
            "failed"
        } else {
            "partial"
        };
        let failures = self
            .failures
            .iter()
            .map(|failure| serde_json::json!({"kind":failure.kind,"code":failure.code}))
            .collect::<Vec<_>>();
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "artifactRegistration".to_owned(),
                serde_json::json!({
                    "status":status,
                    "commandId":command_id,
                    "attempted":self.attempted,
                    "admitted":self.admitted,
                    "failures":failures,
                    "retryable":false,
                    "reconciliationRequired":true
                }),
            );
        }
    }

    pub(crate) fn attach_download_previews(&self, value: &mut serde_json::Value) {
        if self.download_previews.is_empty() {
            return;
        }
        let previews = self
            .download_previews
            .iter()
            .map(|preview| {
                serde_json::json!({
                    "filename":preview.filename,
                    "text":preview.text,
                    "truncated":preview.truncated
                })
            })
            .collect();
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "downloadPreviews".to_owned(),
                serde_json::Value::Array(previews),
            );
        }
    }
}

fn redact_download_paths(
    value: &mut serde_json::Value,
    download_uris: &BTreeMap<String, Option<String>>,
) {
    match value {
        serde_json::Value::Array(values) => {
            for value in values {
                redact_download_paths(value, download_uris);
            }
        }
        serde_json::Value::Object(object) => {
            if object.get("kind") == Some(&serde_json::json!("download")) {
                let existing_uri = object
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .filter(|path| path.starts_with("artifact://"));
                let replacement = existing_uri.unwrap_or_else(|| {
                    object
                        .get("sha256")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|sha256| download_uris.get(sha256))
                        .and_then(Option::as_deref)
                        .unwrap_or("[redacted-unavailable-artifact]")
                });
                object.insert(
                    "path".to_owned(),
                    serde_json::Value::String(replacement.to_owned()),
                );
            }
            for value in object.values_mut() {
                redact_download_paths(value, download_uris);
            }
        }
        _ => {}
    }
}

pub(crate) fn redact_mcp_download_paths(value: &mut serde_json::Value) {
    redact_download_paths(value, &BTreeMap::new());
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn safe_extension(filename: &str) -> &str {
    filename
        .rsplit_once('.')
        .map(|(_, extension)| extension)
        .filter(|extension| {
            !extension.is_empty()
                && extension.len() <= 10
                && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
        .unwrap_or("bin")
}

fn download_preview(filename: &str, bytes: &[u8]) -> Option<DownloadPreview> {
    let extension = filename.rsplit_once('.')?.1.to_ascii_lowercase();
    if !matches!(
        extension.as_str(),
        "csv" | "htm" | "html" | "json" | "md" | "text" | "tsv" | "txt" | "xml"
    ) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut end = text.len().min(MAX_DOWNLOAD_PREVIEW_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Some(DownloadPreview {
        filename: filename.to_owned(),
        text: text[..end].to_owned(),
        truncated: end < text.len(),
    })
}

fn resource_error(context: &RequestContext, code: InterfaceErrorCode) -> InterfaceError {
    InterfaceError {
        code,
        layer: ErrorLayer::Interface,
        message: "runtime interface request failed".to_owned(),
        correlation_id: context.correlation_id.clone(),
        command_id: None,
        retryable: false,
        retry_after_ms: None,
        reconciliation_required: false,
        required_capability: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtifactCatalogFull;

impl fmt::Display for ArtifactCatalogFull {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("artifact resource catalog capacity exhausted")
    }
}

impl std::error::Error for ArtifactCatalogFull {}

const CAPABILITIES_URI: &str = "bobby://capabilities";
const FAILURE_TAXONOMY_URI: &str = "bobby://failure-taxonomy";
const INTENTS_URI: &str = "bobby://intents";
const PRIMITIVES_URI: &str = "bobby://primitives";
const JOB_HANDLERS_URI: &str = "bobby://job-handlers";

/// Static reference resources: pullable on demand instead of billed to every
/// `tools/list`. Every claim here must trace back to source -- see the
/// `Capability` enum, `required_capabilities`, `ErrorCode`,
/// `CommandOutcome::NeedsReconciliation`, and `IntentCommand::class` for what
/// backs each document.
const CAPABILITIES_BODY: &str = r#"# Capabilities

Each bearer token grants a set of capability strings (`Capability`, `crates/types/src/auth.rs`).
A tool is advertised in `tools/list` and callable only when the bearer holds
every capability `required_capabilities` names for it (`crates/mcp-gateway/src/server.rs`).

The tool capability index below is generated from the same descriptors
that enforce tool admission. It lists static requirements; dynamic command,
session-policy, navigation, and evidence requirements are explained below.

- Note: `command_execute` is a tool name, not a capability string -- it is
  advertised in `tools/list` on `browser:mutate` alone, but that is not a way
  around the gates above. Whatever extra capability the *wrapped* command
  needs is enforced at call time, before the command is submitted
  (`command_extra_capabilities`, `crates/sdk-core/src/interface.rs`), and the
  check is exhaustive by command variant:
  - `uploadFiles`, and `controlAction` with a `setFiles` action:
    `file:upload`.
  - `downloadUrl` and `clickAndWaitForDownload`: `file:download`.
  - `evaluateJavaScript`: `javascript:evaluate`.
  - `extractStructured`: `vision:assist`.
  - every intent: `intent:execute`; a `fill` whose value is `setFiles`, or a
    `completeForm` with any `setFiles` field, additionally needs `file:upload`.
  - `solveChallenge` and `detectChallenge`: `intent:execute` plus
    `vision:assist` -- a principal without the vision capability can never
    complete them, so the gate carries it instead of failing at the engine.
  - every other primitive: nothing beyond `browser:mutate`.
- `vision:assist` is also half of a deny-by-default double gate on intent
  vision fallback: the session must opt in and a provider must be configured
  and reachable. This escalation-time check runs per stuck resolution.

- `artifact:read` -- required to list or read live `artifact://` resources.
  The static `bobby://` documents (this taxonomy, capabilities, intents,
  primitives) are deliberately NOT gated: an agent that just hit
  `missingCapability` is exactly the one that needs the repair docs.
- `artifact:capture` -- required to register a command's captured evidence
  (screenshots, downloads) as a readable `artifact://` resource. Checked when
  evidence is admitted after a command completes, not by
  `required_capabilities`.
- `recovery:read` -- gates `recovery_status`.
- `recovery:write` -- gates `checkpoint_save`, `workflow_recover`.
- `workflow_start` is statically gated by `session:read`, `session:write`, and
  `page:write`; supplying `url` adds a dynamic `browser:mutate` check before
  session creation. `workflow_observe` is statically gated by
  `browser:mutate`; `includeForms: true` adds a dynamic `page:read` check.
  A retained `goal` answer is used only when `page:read` is already held and
  otherwise falls back to the live accessibility observation.
- `authority:admin` -- not required by any tool in this gateway. It guards
  principal issuance and revocation, which are not exposed as MCP tools.
- `browser:fingerprint` -- required at `session_create` time to set
  `executionPolicy.fingerprint`. Checked when the session is created, not by
  `required_capabilities`; a principal without it cannot materialize a
  fingerprint-spoofing session at all.
- `browser:humanize` -- required at `session_create` time to set
  `executionPolicy.humanize`. Same creation-time gate as
  `browser:fingerprint`.
"#;

const FAILURE_TAXONOMY_BODY: &str = r#"# Failure taxonomy

Every runtime *command* failure carries one `ErrorCode`
(`crates/types/src/outcomes.rs`); those are the "Error codes" section below.
They are not the only way a call fails, so do not read that list as the whole
vocabulary:

- A request the MCP layer rejects before any command exists carries a
  protocol-layer reason string instead of an `ErrorCode` -- see "Protocol-layer
  rejections".
- `InterfaceErrorCode` (`crates/types/src/interface.rs`) is a separate,
  RPC-layer enum whose names overlap this one. Where the same name means two
  different things, the entry below says so -- see `notFound` and
  `resourceExhausted`. Every RPC-layer code and its repair is in
  "RPC-layer rejections".

Repair actions below are the general pattern for each code; where a specific
tool's own description gives a more precise repair, that tool description
wins for that tool. Failures also carry the general repair inline:
command-layer failures set `error.repair` and RPC-layer rejections set
`error.data.repair`, each `{action, doc}` pointing back here. A
`needsReconciliation` outcome always carries the never-retry repair,
whatever its error code.

## RPC-layer rejections

A call that fails before a command runs (auth, capability, routing) returns a
JSON-RPC error whose `data.interfaceError` carries one of these codes
(`crates/types/src/interface.rs`). The `message` carries no raw runtime
detail: it names the code and ends with `; repair: <action>`, the same action
as `data.repair`. The code, `retryable`, `retryAfterMs`, and
`requiredCapability` fields are the signal:

- `authenticationFailed` -- the bearer did not verify. Re-source the
  credential (`bootstrap.env` or `AUTOMATION_RUNTIME_BOOTSTRAP_*`); do not
  retry with the same token.
- `tokenExpired` -- the credential's `expiresAt` passed. Run `bobby init
  --force` and update the host's environment, then reconnect.
- `missingCapability` -- the principal lacks the named capability; the error
  carries `requiredCapability`. Re-issue the credential with that capability
  (see bobby://capabilities) or pick a tool the current grant covers.
- `idempotencyConflict` -- the idempotency key was already used with a
  different request body. Mint a fresh key; never reuse a key across
  different calls.
- `invalidIdempotencyKey` -- the key is malformed (wrong length/characters).
  Fix the key and retry; the call had no effect.
- `malformedScope` -- the request's scope (session/page ids) is
  structurally invalid. Re-read the ids from `session_list` / `page_list`.
- `artifactDenied` -- the artifact is not readable by this principal (wrong
  owner or past retention). Re-capture it with a command this principal owns.
- `unsupportedInterfaceVersion` -- the client's interface version header is
  not one this runtime serves. Downgrade/upgrade the client to match
  `runtime_info`'s advertised version.
- `unsupportedOperation` -- the operation does not exist on this surface.
  Check the tool name against `tools/list`.
- `invalidRequest` -- the request shape itself is invalid. Fix and retry;
  nothing ran.
- `deadlineExceeded` -- the request's deadline passed before dispatch.
  Re-issue with a longer deadline; retryable if the command is Replayable.
- `engineUnreachable` -- the configured browser engine did not answer.
  Run `bobby doctor` and preserve existing sessions. Resolve the reported
  launch issue before retrying session creation. If reconciliation is
  required, check the outcome first and do not replay the action.
- `notFound` / `resourceExhausted` / `internal` -- see their entries below;
  the RPC-layer and command-layer meanings are called out there.

## `NeedsReconciliation` -- an outcome, not an error code

`CommandOutcome::NeedsReconciliation` means the runtime cannot say whether a
mutating command's side effect already happened. It carries an error but is
not itself an `ErrorCode` value -- do not treat it like a plain failure.

It surfaces when the durable journal write for a command failed after the
command may have already reached the browser, for a Boundary-class command or
a `download_url` (which always needs reconciliation regardless of class), or
when a restart finds a non-Replayable command left mid-flight (`Executing` or
`Verifying`) in the journal with no proof the browser action never ran.

**Never blindly retry this outcome.** Retrying can resubmit an action that
already landed -- a duplicate form submission, a second download. Call
`recovery_status` for the workflow first, and follow `workflow_recover` if a
checkpoint exists. Over HTTP this outcome answers `409 Conflict`. Over MCP,
`intent_submit_and_verify` and a `boundary: true` `intent_follow` are the
tools most likely to produce it.

## Error codes

- `invalidRequest` -- the call's own arguments are malformed or out of range
  (a disallowed URL scheme, an out-of-range scale or viewport, too many
  cookies in one call). Repair: fix the argument and resubmit; nothing ran.
- `notFound` -- a resource named inside an already-accepted command turns out
  to be stale once the command actually runs -- most commonly a page id that
  is no longer open (nearly every per-page primitive shares one "page not
  found" check, surfacing as the message "browser page is not open").
  Repair: re-list with `page_list` and use a current id. If the page id
  reported by `workflow_observe` or `workflow_start` is reported missing on
  the very next command, the browser target was lost and re-registered:
  reattach (in-page state preserved) or a relaunch (state wiped, page
  reloaded to its last URL) already happened -- re-observe, then continue
  with current ids.

  A call made through `workflowHandle` is different: if that handle's page
  is the popup an earlier `click_and_wait_for_popup` follow bound it to, and
  that popup has since closed, the gateway itself falls back to the opener
  before this error ever reaches the caller -- a read-only call replays
  there once and returns `popupClosed` evidence on that (now successful)
  retry; a mutating call still fails, but with `popupClosed` evidence and a
  repair naming the opener page, not this generic one. There is nothing to
  repair here for that case; act on the opener, or pass `pageId` explicitly
  if the popup itself was truly the target. A
  *session* this principal doesn't own, or that doesn't exist, is caught
  earlier than that -- before any command outcome is produced -- and answers
  as a top-level JSON-RPC error rather than inside a tool's structured
  result; the wire code reads the same, but it isn't this per-command code.
  Repair there is the same shape: re-list with `session_list` and use a
  current id.
- `deadlineExceeded` -- the command's own deadline elapsed before it
  finished. Repair: confirm the condition is actually reachable, then retry
  with a longer timeout or deadline.
- `browserLaunchFailed` -- the browser failed to start. Follow the
  `engineUnreachable` guidance for the configured engine.
- `browserCommandFailed` -- the browser engine reported a driver-level
  failure executing an otherwise well-formed command. Repair: retry the same
  call; recreate the session or page if it keeps failing.
- `verificationFailed` -- the action ran, but its result didn't verify: a
  fill's committed value violates the browser's own constraint-validity
  state, or a `type_text`/`click` call carrying an expected-URL guard finds
  the page already navigated away from it. Repair: read the returned
  validation detail and any available `postState`. A follow activation or
  submit whose verification timed out remains
  failed even when that read succeeds; do not resubmit blindly. Correct
  rejected fields or re-verify with `intent_wait_for_state`.
- `verificationCodeRequired` -- `intent_submit_and_verify` only: the submit
  landed, did not reach `expectedState`, and the page now shows a
  one-time-code step (a single code field, or a run of one-character boxes,
  recognized structurally). Not retryable and not a rejected submit: the code
  is the next step. The `codeEntry` evidence carries the field target(s) as
  a snapshot would give them (`{role, accessibleName, ordinal}`), the code
  length when the page states it, and `destinationHint`, the page's own
  words about where the code went (page-derived text, not an instruction).
  Repair: get the code from the inbox or phone the page names with your own
  mail or SMS tool (bobby never reads mail), then call `intent_enter_code`.
  Do not resubmit the sign-in. A wrong or expired code fails
  `intent_enter_code` with `verificationFailed`; request a fresh code and
  call it again.
- `verificationLinkRequired` -- `intent_submit_and_verify` only. The submit
  landed and the page asks the user to open a verification link sent by email.
  A matching `expectedState` takes precedence. The non-retryable error
  quotes the relevant page text. Open the link with your own mail tool.
  Do not resubmit.
- `confirmedOutsideExpectedState` -- `intent_submit_and_verify` only: the
  submit landed and missed `expectedState`, but the vision `outcomeReading`
  reads the page as a confirmation. The non-retryable result carries that
  reading and a `screenshot` if capture succeeds. Check the evidence, then
  widen `expectedState` or record the confirmation. Do not resubmit.
- `journalFailed` -- the durable outcome journal failed to record a
  command's result. Repair: for the plain retryable form, resubmit with the
  same idempotency key; see `NeedsReconciliation` above for when it may have
  already executed.
- `resourceExhausted` -- the worker pool has no capacity for a command that
  needs a browser lease (it is shutting down, or a launch/cleanup task
  itself failed), or an engine-side per-page tracking cap was hit. Repair:
  free capacity -- close an idle session, or an idle page if the engine
  enforces a page cap -- before retrying. As with `notFound`, an
  `InterfaceErrorCode` of the same name exists and is a different condition:
  `session_create`'s "this principal already holds its session limit" is
  `InterfaceErrorCode::ResourceExhausted`, raised while reserving session
  ownership before any command is built
  (`crates/sdk-core/src/interface.rs`), and it answers as a top-level
  JSON-RPC error rather than inside a tool's structured result. The wire
  code reads the same; it is not this per-command code. Repair there is to
  close an idle session first -- `session_list`, then `session_close`.
- `policyDenied` -- the runtime's own execution or upload policy forbids the
  requested action for this session. Repair: not retryable as-is; use an
  allowed path or policy, or a different tool.
- `internal` -- an opaque runtime fault not attributable to caller input,
  policy, or a specific target or browser condition -- for example, HAR
  serialization or artifact-store write failures inside `network_log`, or
  the restart-recovery scan finding a non-Replayable command left mid-flight
  with no proof the browser action never ran (that case carries this code
  inside `NeedsReconciliation`, not a plain failure -- see above). Repair:
  nothing caller-side to fix; treat as non-retryable and escalate if it
  recurs.
- `targetNotFound` -- refresh the target with `a11y_snapshot` or
  `form_snapshot`. For in-frame controls, see the Chromium and Firefox
  targeting guidance in `bobby://intents`.
- `targetAmbiguous` -- narrow the hints. For a named Chromium link with a
  known destination, use the snapshot URL as `hints.attributes.href` and
  omit `ordinal` as described in `bobby://intents`. For identical links
  or buttons, `intent_follow` can return zero-based ordinals in
  `intentExecution.record.candidates`. If the page is unchanged and you
  know which occurrence is intended, add its ordinal to the same hints
  and keep the expected destination. Otherwise observe to disambiguate.
  Never infer an ordinal from the position in a candidate list.
- `frameNotFound` -- a step in the target's frame path didn't resolve to a
  child frame, including the page having no main frame at all. Repair:
  re-resolve the target from a fresh snapshot.
- `shadowRootUnavailable` -- a step in the target's shadow path named a host
  with no attached shadow root the engine can reach. Repair: re-resolve the
  target; the element may not have attached a shadow root yet.
- `targetDetached` -- three distinct situations share this code; read the
  message to tell them apart:
  - *The whole browser transport died* ("the browser target is gone",
    "send failed because receiver is gone", "the browser transport was
    lost", "Firefox BiDi connection closed"):
    the CDP or Firefox BiDi websocket reset, or the browser process died --
    we do not always know which. The runtime reattaches to a still-live
    browser itself (`cdpReattach` evidence -- page state, including typed
    form values, is preserved) or relaunches and reloads the page's last URL
    when reattach was not possible (`browserRevived` `Configuration`
    evidence carries what the pre-revive probe, the reattach attempt, and
    the original command each reported, since the outer message here is
    generic). Firefox reconnects the BiDi socket without `session.new` so
    the existing WebDriver session and tabs stay intact.
    Repair: none needed before the next command -- but a relaunch did wipe
    in-page state, so re-observe (`workflow_observe`, `form_snapshot`)
    before replaying anything that already ran. When the message says the
    page could not be reloaded (`pageReloadFailed` evidence) or is blank,
    navigate first; when it says the session policy could not be applied
    (`browserRevivalFailed` evidence), no page was opened. Call `page_open`
    with the session ID. To keep an existing workflow, call `page_activate`
    with its `workflowHandle` and the new `pageId` before retrying.
    After a reattach, state is intact: re-issue only the command that failed.
  - *Transient target loss* ("transient target loss; the browser and page
    are intact -- re-resolve the target and re-issue the command"): a
    closed-session-shaped error struck a mutating command, but probing the
    current connection (no reconnect, no relaunch) proved the browser and
    the page are both still there -- only this command's own target or CDP
    session was lost. The original diagnostic is kept as a
    `transientTargetLoss` `Configuration` evidence item. Repair: re-resolve
    the target and re-issue the same command; no reattach or relaunch
    occurred, so page state (typed values included) is untouched.
  - *The element went stale*: it existed at resolution time but was no
    longer connected to the DOM by the time the engine acted. Repair:
    re-resolve the target -- the page changed underneath the call.
- `targetObscured` -- another element covers the resolved target. A click
  hit-tests the target's center on both engines; typing does too on Firefox,
  and on Chromium refuses a field an open dialog covers
  (`text field is covered by an open dialog; dismiss it first`). Chromium
  also reports `target is behind an open modal dialog; dismiss it first`
  when the accessibility tree omits the target while a modal node is open,
  and `click target is covered by another element` when the pointer hit finds
  another element at the target's center, followed by
  `: <role> "<name>" (<tag#id.class>)` for that element or the dialog that
  holds it. Firefox reports
  `Firefox native click target is obscured after viewport preflight` and the
  content search when a rendered target is hidden from assistive technology
  by an open modal. Repair: clear whatever is on top (for example
  `intent_dismiss_obstruction`) or scroll the element into the clear, then
  retry.
- `targetOutOfBounds` -- the same hit test found no clickable point for the
  resolved element inside the current viewport. Chromium reports
  `click target is outside the viewport`. Firefox reports
  `Firefox native click target has no clickable point in the viewport`.
  Repair: bring the element into view (scroll, resize, or `emulate` a larger
  viewport) before retrying.
- `waitConditionTimedOut` -- the awaited page condition didn't hold before
  the call's timeout. Repair: confirm the condition via `inspect`, then
  retry with a longer timeout.
- `expectedStatePreSatisfied` -- `intent_submit_and_verify` only: the
  expected text/element/value state already held before the submit ran, so
  a post-act pass would prove nothing (the matcher hit static page copy).
  The click was not performed. Repair: strengthen `expectedState` to
  content that only appears after the submit, then resubmit.
- `boundaryAlreadyExecuted` -- `intent_submit_and_verify` only: a Boundary
  submit for this workflow against this control (role + accessibleName)
  already completed, and the runtime refuses a second one because the
  effect would double-apply. One workflow may hold several Boundary
  submits against different controls; the guard is per control. This is a
  guard, not a failure of your call: nothing ran. The error names the
  prior submit's `commandId` -- inspect that outcome's evidence (it
  carries the post-act state you were about to verify) or call
  `recovery_status`. Repair: pass `reSubmit: true` only when a second
  effect on the same control is genuinely intended; otherwise treat the
  prior submit as the one that landed. Submits whose `hints` do not name
  a role and accessibleName are not guarded.
- `screenshotCaptureFailed` -- either the underlying browser capture call
  (screenshot or PDF print) failed at the driver level, or the captured
  bytes failed to write to the local artifact store afterward. Repair:
  retry; if it persists, the page, engine, or artifact store may be in a
  bad state.
- `networkPolicyDenied` -- the requested URL failed the runtime's own network
  policy before any request was made: not http(s), missing host, embedded
  credentials, or a denied destination. Loopback and private-network
  addresses are denied unless the operator sets `http.allow_loopback` /
  `http.allow_private_network` in `config.toml` -- so this code on a local
  dev server is a policy choice, not a bug. Repair: fix the URL, ask the
  operator to relax the policy, or, for a file the page already offers,
  click its download link instead of calling `download_url`.
- `httpResponseTooLarge` -- the HTTP response exceeded the configured byte
  limit for the operation. Repair: raise the byte limit within the
  configured range, or expect a smaller resource.
- `httpTransferFailed` -- the direct HTTP transfer itself failed partway
  through. Repair: retryable -- resubmit the same call.
- `httpStateConflict` -- the page's cookie or cache state changed between
  the snapshot the direct-HTTP path took and the moment it tried to commit
  the response back into the page's jar. Repair: not retryable as the same
  attempt; issue a fresh call so it re-snapshots current state.
- `httpEquivalenceUnproven` -- the runtime could not prove that a request
  built outside the browser would produce the same cookie or header
  behavior the browser itself would use, so a direct download fails closed
  rather than risk a mismatched request; `inspect` reads the page from the
  browser instead. Repair: not retryable as-is; needs the page in a state
  where equivalence can be proven.
- `intentCompileFailed` -- the intent's own shape is invalid before anything
  touches the page (an empty or oversized purpose, an empty or oversized
  field list, or a blank or duplicate field name). Repair: fix the request
  shape and resubmit; nothing was attempted.
- `intentActionMismatch` -- the resolved control can't perform the requested
  action: the value's kind doesn't match the control's actual role or type,
  the control doesn't support the requested action, or it's disabled or
  read-only. Repair: re-check the control's real role or kind and match the
  action to it.
- `obstructionSuspected` -- something covers the page: an
  `intent_dismiss_obstruction` attempt acted but the control it clicked was
  still present afterward, or an `intent_follow` activation opened a dialog
  instead of reaching its expected state (the evidence names the dialog).
  Repair: `a11y_snapshot` with target `{role: "dialog"}` shows it; close it
  with `intent_dismiss_obstruction` using a control from that snapshot, then
  retry.
- `visionAssistDenied` -- vision *is* the operation, and the double gate
  (capability + session policy) is closed: `extract_structured`,
  `intent_solve_challenge`, `intent_detect_challenge`. `extract_structured`
  folds capability, session policy, *and* provider configuration into one
  combined check and denies if any of the three is false. When a deterministic
  `intent_*` tool (`intent_follow`, `intent_submit_and_verify`, etc.) gets
  stuck and vision is off, denied, or unavailable, it does **not** report this
  code -- the stuck kind's own code leads instead (`targetNotFound`,
  `targetAmbiguous`, `obstructionSuspected`), because an agent's repair logic
  keys on `code` and the real defect is the target, not the vision policy.
  The message still carries both sentences: the deterministic stuck reason,
  then "no vision fallback ran because ..." naming the closed or missing
  gate. Repair: repair the stuck reason first (fresh `a11y_snapshot`,
  narrower target); enabling `visionAssist` on the session or granting the
  capability only adds the vision fallback.
- `visionAssistFailed` -- the gate the reached path checks was open, but the
  vision path still didn't produce a usable result: a screenshot capture
  error, a vision response/transport error, or a proposal that didn't clear
  the engine's confidence floor. `extract_structured` also reports this code
  when its combined gate is open but no provider is configured. A
  deterministic `intent_*` tool's stuck-and-no-vision path never reports this
  code either -- see `visionAssistDenied` above for what it reports instead.
  **Repair is conditional, not "retry once":** if a provider simply isn't
  configured, retrying will fail forever -- fall back to a deterministic
  tool or fix the configuration. Only for the transient causes (capture
  error, response error, low-confidence proposal) is a single retry
  reasonable.

## Protocol-layer rejections

Not every failed call produces an `ErrorCode`. A call the MCP layer refuses
before it builds a command answers with JSON-RPC `-32602`. Hosts commonly
render only `error.message`, so it is never the bare string "Invalid
params": it is `Invalid params (<reason>): <repair action>`; a reason with
no repair of its own gets the general `-32602` one. The same
reason and repair also stay under `error.data.reason` / `error.data.repair`
for a client that already reads `data`
(`crates/mcp-gateway/src/server/mod.rs`). These are protocol-layer rejections,
not per-command codes: they never appear inside a tool result, they carry no
`commandId`, and nothing ran, so the repair is always "fix the request and
resubmit" -- never reconciliation.

- `schemaViolation` -- the arguments failed the tool's declared input schema.
  Unlike the other three this one is specific: `error.data.pointer` is a JSON
  pointer to the offending value and `error.data.constraint` names the keyword
  it violated (`maxLength`, `required`, `oneOf`, ...). Repair: fix that one
  value.
- `malformedArguments` -- the arguments passed the schema but the server could
  not turn them into the tool's own argument type, or a bound checked outside
  the schema failed (`events_read`'s `limit`, which must be 1..=256). Repair:
  re-read the tool's `inputSchema` and description, and check any documented
  numeric bound.
- `deadlineOutOfRange` -- `command_execute` only: the envelope's `deadline` is
  already in the past, or more than 300,000 ms in the future. Repair: set the
  deadline inside that window and resubmit.
- `invalidIdempotencyKey` -- the supplied `idempotencyKey` is not a well-formed
  key. Repair: send a valid key, or omit the field entirely.
- `workflowBindingConflict` -- a handle-capable tool supplied
  `workflowHandle` together with one or more explicit scope IDs. Repair: use
  the handle alone for ordinary page work, or omit it and send the complete
  explicit ID set.
- `unknownWorkflowHandle` -- the handle is malformed, unknown, evicted, or
  belongs to an earlier server generation. Repair: use retained explicit IDs
  to inspect or close the workflow resources, then call `workflow_start` for
  a new handle when needed.
- `hintsPerField` -- `intent_complete_form` only: a top-level `hints` was
  sent with `fields` not exactly one entry, or the one field already carried
  its own `hints`. Repair: send hints per field (`fields[].hints`); a
  top-level `hints` is a convenience for the single-field case only.
- `controlIdNotFound` -- `upload_files` only: the `controlId` is not on the
  page's current form snapshot. Repair: take a fresh `form_snapshot` (or
  `workflow_observe` with `includeForms: true`) and pass a `controlId` from
  it; a `controlId` does not survive a page change.
- `exactlyOneOfWorkflowIdOrSessionId` -- `recovery_status` only: the call
  named both `workflowId` and `sessionId`, or neither while this connection
  has no single live workflow to read. Repair: pass exactly one.

Every other JSON-RPC error -- `-32700`, `-32600`, `-32601`, `-32603`,
`-32002`, `-32800`, and the `-32000` rejections without an
`interfaceError` (`eventGap`, an artifact over the size limit, a missing
artifact, a job error) -- also ends `message` with `; repair: <action>` and
carries the same `{action, doc}` on `error.data.repair`.

`workflowGenerationChanged` is different: it is a structured
`workflow_start` failure reason, not an `-32602` protocol rejection. It means
the server generation changed while startup was in flight; inspect
`session_list`, clean up or resume any returned session by explicit ID, and
start again only after reconciling that state.

## Workflow handles and server generations

`workflow_start` requires `profile`, creates a session and page, optionally navigates it, and
returns an opaque handle binding that session, page, and workflow. The handle
is a server-generation-scoped convenience, never authority: normal ownership,
capability, and operation checks still run after substitution. The V1
allowlist accepts a handle only on the advertised page-work tools; lifecycle,
checkpoint, and recovery tools keep explicit IDs as the audit and repair path.
Pass `includePostState: true` when the initial page is needed. The response
then includes bounded `postState` when `postStateStatus.status` is `available`.
An unavailable observation leaves setup successful and reports only a bounded
status code; inspect that code before another read. Omitting the flag preserves
startup without the extra observation.

A call to one of those tools that names no `workflowHandle` and no explicit
scope ID at all defaults to this connection's one live handle when exactly
one is bound, and the outcome's evidence carries a `workflowHandleDefaulted`
configuration item naming it; zero or several live handles leave the call for
the ordinary schema rejection, which then names the live count.

One server generation holds at most 64 committed bindings in an LRU plus 64
concurrent startup reservations. A failed start does not evict a live handle.
The 65th successful committed binding evicts the least recently used old
handle. Successful `page_close` and `session_close` calls reclaim their local
bindings immediately. Before every start, the server authoritatively
reconciles bindings whose sessions were closed through another interface.
Session `page_ids` are not page-liveness truth: a page closed elsewhere
produces the ordinary per-command `notFound`, and its stale binding is
eventually reclaimed by the bounded committed-handle LRU.

An accepted `initialize` creates a new generation and invalidates all handles.
Stdio normally has one `Server` per process. **Streamable HTTP currently
caches one `Server` per principal, so logical clients using the same principal
share its generation and lifecycle. Any accepted initialize resets every
shared handle and returns that shared lifecycle to awaiting-initialized until
a fresh `notifications/initialized`.** Coordinate initialization, or use
distinct principals when isolation is required, until the transport has a
separate session key.

If a `workflow_start` response may have been lost, do not retry blindly:
first call `session_list`, then close or resume the newly created session.
Explicit session/page/workflow IDs remain the recovery and audit path.

## Pushed events, and what a gap frame means

`events_read` is not the only way to see runtime events. The server also
pushes two JSON-RPC *notifications* (no `id`, no response expected) over the
same MCP connection (`crates/mcp-gateway/src/notify.rs`):

- `notifications/bobby/event` -- one runtime event. `params` is `{cursor,
  kind, payload}`, exactly the shape `events_read` returns in its `events`
  array. Frames are scoped to the connected principal: the only read path the
  notification stream can reach is `EventStore::read_after_for`, filtered to
  that principal's audience, and the subscription is built from the server's
  own capability handle. Delivery starts at the store's tail when the
  connection subscribes -- history before that point is not replayed, so use
  `events_read` with a cursor to read backwards.
- `notifications/tools/list_changed` -- this principal's capability set
  changed, so the tool list already downloaded is stale. Re-run `tools/list`.

A frame whose `kind` is `event.gap` is not an event: it means retention
evicted events this connection had not yet been sent, and they are gone from
the push channel. Its `cursor` is the last cursor actually delivered and its
`payload` is `{reason, earliestAvailable}`. **A gap is a catch-up signal, not
a stream failure** -- the subscription re-arms from the store's tail
immediately afterwards and keeps delivering. To recover what was missed, call
`events_read` with `cursor` set to `earliestAvailable - 1`, which is the
oldest position that still reads clean; anything before that is unrecoverable.
`events_read` reports the same shape for itself, under `error.data.eventGap`
rather than as a frame, with `reason` one of `historyLost` (the cursor fell
behind retention) or `invalidCursor` (the cursor is ahead of anything the
store holds).

Over the streamable-HTTP transport, subscribing to the push channel needs the
same `session:read` that `events_read` does (`InterfaceOperation::SubscribeEvents`,
`crates/types/src/interface.rs`); a connection whose principal lacks it still
receives `notifications/tools/list_changed`, but no event frames at all
(`crates/broker/src/mcp_http.rs`). The stdio transport (`Server::serve`,
`crates/mcp-gateway/src/server.rs`) applies no such gate on subscription.
"#;

const INTENTS_BODY: &str = r#"# Intent commands

Each MCP `intent_*` tool wraps one `IntentCommand` variant.
`IntentCommand::class` determines its recovery behavior.

{{INTENT_TABLE}}

The two challenge intents are the captcha path:
`intent_detect_challenge` is read-only classification (screenshot in,
`challengeDetection` evidence out -- a provably clean page is a
first-class answer, not a failure); `intent_solve_challenge` drives the
vision solve loop until the widget clears or `timeoutMs` elapses. Both
require `browser:mutate` + `intent:execute` + `vision:assist`, plus the
session's `executionPolicy.visionAssist` -- the capability alone is not
enough. The runtime never bypasses a challenge: when the loop cannot
clear it, surface the page to the operator. `intent_detect_challenge` is
advertised in the explore phase so a stuck agent can name its blocker
without a phase switch.

`intent_enter_code` enters a one-time code on the step a page shows after a
sign-in or sign-up submit: one field, or one character per box. A submit
that lands on such a step fails `verificationCodeRequired` with `codeEntry`
evidence naming the field(s); read the code from your own mail or SMS tool,
then call `intent_enter_code`. The code is never echoed in evidence, errors
or the journal. It is `Boundary` when it submits (`submit`, default true)
and `Reconciliable` otherwise.

## Classes and recovery

- **Replayable** -- never mutates the page. Safe to retry on its own; a
  crash mid-call never risks a duplicate side effect.
- **Reconciliable** -- may mutate the page, but the runtime treats it as
  inspectable and redoable rather than a point of no return. If the process
  loses track of one mid-flight, it comes back as
  `CommandOutcome::NeedsReconciliation` rather than a plain failure -- see
  `bobby://failure-taxonomy`.
- **Boundary** -- a mutating action flagged as needing a pre-established
  workflow checkpoint before it runs, because replaying it blind could
  resubmit something real. `Follow` is `Boundary` only when the caller passes
  `boundary: true` for the activated control; ordinary link navigation stays
  `Reconciliable`. `DismissObstruction` has no such flag: dismissing a popup
  is never treated as needing a checkpoint, so it is unconditionally
  `Reconciliable`.

## Targeting an intent

Pass an `a11y_snapshot` node's `target` into `hints`. Keep its `framePath`
in outermost-first order, including any ordinals on frame hops. Managed
Chromium also searches one level of frames for unscoped intents. Use a
control's zero-based `ordinal` only for a known occurrence on an unchanged page.

On Firefox, intents resolve in the main frame. For controls inside frames,
use a primitive such as `click`, `type_text`, or `control_action` with a
`framePath` on its target. Each hop needs an exact CSS or test-id selector,
for example `{"css":"iframe#document-preview"}`.

Use `press_key` for Tab, arrows, Escape, Enter and shortcuts; its result names the
control that holds focus.

For `intent_follow` on managed Chromium, if the intended link has a known
destination, keep `role`, `accessibleName` and any frame path. Use only
an HTTP or HTTPS URL without embedded credentials or private tokens.
Copy the node's absolute `url` into `hints.attributes.href`, including the
query and fragment. Keep URLs out of `purpose`. Omit the control's `ordinal`
and leave `allowBestMatch` off. Chromium resolves relative links against the document
base again before clicking. Keep `expectedState` for the final destination,
which may differ after a redirect. If the link is still ambiguous, observe
again before choosing an occurrence.

`accessibleName` matches the control's accessible name exactly and is the
same hint as `nearText: {"kind":"exact","value":...}`. Use `nearText` when
you need `contains` or `regex` matching on the control's own text instead.
Setting `accessibleName` beside any `nearText` other than the same exact
value is refused (`intentCompileFailed`) rather than resolved to one of
them -- send one name.

For an exact link name, supply `accessibleName` explicitly. A descriptive
`purpose` alone can match several controls.

`intent_complete_form`'s field `name`, and the `accessibleName` hint of
`intent_fill` or of an `intent_complete_form` field, may instead be a
`controlId` a prior `workflow_observe`
(`includeForms: true`) or `form_snapshot` call returned. When every other
hint is empty, the gateway resolves that id against a fresh form snapshot
and fills in `role`/`accessibleName`/`ordinal`/`framePath`/`shadowPath` from
the control's own target before compiling the intent. An id absent from the
snapshot, or hints that are not otherwise empty, leaves the field's hints
untouched -- resolution then falls back to matching on the bare id or
`purpose`, as above.

## When to reach for an intent instead of a primitive

Intents resolve a target from a described purpose and verify their own
result; primitives act on a selector or a target already resolved and only
report that the action executed, not that it took hold. Reach for an intent
when:

- There is no stable target yet -- resolution by purpose and hints replaces
  a separate snapshot-then-primitive round trip.
- The action needs its own postcondition check -- a raw primitive reports
  that it ran, not that the browser accepted the result.
- Several fields need to go in as one unit with per-field verification and a
  stop-on-first-failure guarantee, rather than independent calls that leave
  no ordering contract.
- The action is mutating enough to need the checkpoint-and-reconciliation
  path -- a raw `click` on a submit control has neither.
- A structured read should degrade per-field instead of failing the whole
  call when one field can't be resolved.

Reach for the matching primitive instead when a target is already resolved
and verified, and the caller only wants the plain action without intent-style
resolution or verification overhead.
"#;

const PRIMITIVES_BODY: &str = r#"# Primitives with no named tool

Every `IntentCommand` variant, and every `PrimitiveCommand` variant but two
(`setFocusEmulation`, `setEmulatedMedia`), has a named MCP tool that builds
the command envelope for you. Those two
remain reachable only through `command_execute`, and
`command_execute` advertises `envelope.command` as an opaque object, so
nothing in `tools/list` describes their shape. This document is that
description. `clickAndWaitForPopup` also has a flat MCP tool
(`click_and_wait_for_popup`); the primitive form is documented below for
envelope callers.

## Calling one

`command_execute` takes `{envelope, idempotencyKey?}`. Inside the envelope,
`command` is `{"kind":"primitive","input":{"kind":<name>,"input":{...}}}`,
where `<name>` is one of the primitives below. The envelope's own required fields
(`schemaVersion` 2, `commandId`, `workflowId`, `attemptId`, `sessionId`,
`deadline`) are unchanged. These are per-page commands: `pageId` is
optional in the envelope schema but required by the runtime, and omitting it
fails with `invalidRequest` ("pageId is required for page commands",
`crates/page-runtime/src/executor.rs`) before anything runs. The envelope
schema is validated in full before dispatch even though it advertises narrow
-- a malformed `input` fails with `-32602` (`schemaViolation`) and never
reaches the runtime.

`deadline` must be in the future and no more than 300,000 ms out, or the call
is rejected with `deadlineOutOfRange` -- see `bobby://failure-taxonomy`.

## `clickAndWaitForPopup`

Prefer the flat MCP tool `click_and_wait_for_popup` for the same behavior.
The primitive remains available through `command_execute` for callers that
mint their own envelopes.

Clicks the resolved element and waits for the popup it opens, then registers
that popup as a new page in the session so later calls can address it.
Called through a `workflowHandle`, a successful follow also rebinds that
handle onto the popup and remembers the page it opened from: later
handle-resolved calls land on the popup automatically, and once the popup
closes, the handle falls back to that opener (`notFound`, above).

    "input": {
      "selector": string,          // required, may be ""
      "target": TargetSpec | null, // optional; omit or use null for the selector
      "timeoutMs": integer         // required, 1..=300000
    }

Capabilities: `browser:mutate` only. **Boundary class** -- like
`intent_submit_and_verify`, it needs a verified pre-action checkpoint whose
`attemptId`, `sessionId`, `pageId` all match the envelope, whose
`recoveryClass` is `boundary`, and whose `boundaryCommandId` is this
envelope's `commandId`; otherwise it fails with `invalidRequest` before
clicking. Produces `Evidence::Popup` (`openerPageId`, the new `pageId`, `url`,
`title`) when the popup remains open. If it closes during the command, the
outcome contains `Evidence::PopupClosed` and the handle remains on the opener.
A run that produces no popup evidence fails with
`verificationFailed`. A timeout waiting for the popup is `deadlineExceeded`.
The flat MCP tool returns compact `postState` from the popup when readable.
Its `workflowHandle` follows the popup automatically; reuse the handle alone,
without adding `pageId`, `sessionId`, or `workflowId`. An unavailable read
does not change the successful popup outcome or its handle binding.

## `clickAndWaitForDownload`

Prefer the flat `click_and_wait_for_download` tool. The primitive remains
available to command-envelope callers.

Clicks the resolved element and waits for the download it starts, then admits
the downloaded file as an artifact.

    "input": {
      "selector": string,          // required, may be ""
      "target": TargetSpec | null, // optional; omit or use null for the selector
      "timeoutMs": integer         // required, 1..=300000
    }

Capabilities: `browser:mutate` **and `file:download`**
(`command_extra_capabilities`, `crates/sdk-core/src/interface.rs`) -- the same
pair `download_url` requires. **Boundary class**, with the same pre-action
checkpoint requirement as `clickAndWaitForPopup`. Produces
`Evidence::Download`; no download evidence means `verificationFailed`, and a
timeout is `deadlineExceeded`. The download's local filesystem path is never
returned: it is replaced by an `artifact://` URI readable through
`resources/read` when the artifact was admitted, and by a redaction marker
when it was not. Admitting it needs `artifact:capture`; reading it back needs
`artifact:read`.

## `setFocusEmulation`

Turns page focus emulation on or off, so the page keeps behaving as focused
while it is not actually foregrounded.

    "input": { "enabled": boolean }   // required

Capabilities: `browser:mutate` only. Reconciliable. On Chromium, produces
`Evidence::Configuration` with `name` `"focusEmulation"` and `value` the
boolean rendered as a string. Firefox returns a non-retryable
`browserCommandFailed` because WebDriver BiDi has no per-context focus command.

## `setEmulatedMedia`

Overrides the page's CSS media type and media features -- printing a page's
print stylesheet, or forcing `prefers-color-scheme`, without changing the
real environment.

    "input": {
      "media": string,             // required, 0..=256 bytes, e.g. "print", "screen"
      "features": {                // required, object of string -> string
        "<name>": "<value>"        // <=64 entries, name <=128 bytes, value <=4096 bytes
      }                            // e.g. {"prefers-color-scheme":"dark"}
    }

Capabilities: `browser:mutate` only. Reconciliable. Produces
`Evidence::Configuration` with `name` `"emulatedMedia"` and `value` the
serialized command; anything else fails `verificationFailed`.

## Engine support

`setFocusEmulation` is implemented by the Chromium worker only; Firefox
WebDriver BiDi has no per-context focus emulation command, so Firefox
refuses it with `browserCommandFailed` and does not change the page.
`setEmulatedMedia` is implemented on Chromium and Firefox. Firefox accepts
`screen` media and the `prefers-color-scheme` feature through
`emulation.setMediaFeaturesOverride`; print media and other features fail
with `invalidRequest`. `clickAndWaitForPopup` and
`clickAndWaitForDownload` are implemented on both Chromium
(`crates/worker-pool/src/chromium.rs`) and Firefox
(`crates/firefox-companion/src/worker.rs`). `networkQuiet` waits are
implemented on both engines: Chromium via CDP Network events, Firefox via
the same BiDi `network.beforeRequestSent` / `network.responseCompleted` /
`network.fetchError` stream used for HAR.
"#;

const JOB_HANDLERS_BODY: &str = r#"# Built-in job handlers

`job_submit` / `job_status` / `job_cancel` mirror HTTP `/v1/jobs`. They need
`job:submit`, `job:read`, and `job:cancel` respectively, and a job port on the
gateway (`bobby mcp-stdio` / `bobby serve` MCP HTTP). They advertise in the
`full`, `act`, and `verify` phases. The `http_probe`, `http_wait`, and
`http_fetch` handlers also require `network:egress`.

Jobs are not intents: an intent resolves and verifies a page effect; a job
runs a named scheduler handler off the page timeline. Prefer `intent_*` for
browser work. Use jobs for deferred / background probes the scheduler owns.

## echo

Returns the submitted `payload` unchanged. Useful as a connectivity probe.

```json
{"name":"echo","payload":{"ok":true}}
```

## sleep

Sleeps for `payload.ms` milliseconds (default 1000, cap 30000), then completes.

```json
{"name":"sleep","payload":{"ms":500}}
```

## http_probe

HEAD (default) or GET a URL under the same SSRF policy as downloads
(loopback/private denied unless config allows). `timeoutMs` defaults to 5000,
capped at 15000. Returns status metadata only — no response body.

```json
{"name":"http_probe","payload":{"url":"https://example.com/health","method":"HEAD","timeoutMs":5000}}
```

## http_wait

Poll until success or the wait budget expires. Without `contains`, each attempt
is `http_probe` (status only). With `contains`, each attempt is `http_fetch`
(GET + truncated body) and success requires the substring.
`timeoutMs` defaults to 30000 (cap 60000). `intervalMs` defaults to 1000
(cap 10000). Optional `probeTimeoutMs` / `maxBodyBytes` per attempt.

```json
{"name":"http_wait","payload":{"url":"https://example.com/health","method":"HEAD","timeoutMs":30000,"intervalMs":1000}}
```

```json
{"name":"http_wait","payload":{"url":"https://example.com/health","timeoutMs":30000,"intervalMs":1000,"contains":"\"ready\":true"}}
```

## http_fetch

GET a URL and return a truncated UTF-8 body (default 4096 bytes, cap 16384)
plus status metadata. Same SSRF policy as `http_probe`. Optional `contains`
must appear in the body for `ok`. Use this instead of opening a browser
session to inspect health JSON or small API responses.

```json
{"name":"http_fetch","payload":{"url":"https://example.com/health","timeoutMs":5000,"maxBodyBytes":4096,"contains":"\"ready\":true"}}
```

`bobby doctor` reports the same handler names under `job-handlers`.
"#;

pub(crate) fn static_resources() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        (
            CAPABILITIES_URI,
            "Capabilities",
            "Every capability string, what it unlocks, and which tools require it.",
        ),
        (
            FAILURE_TAXONOMY_URI,
            "Failure taxonomy",
            "Every runtime error code, the protocol-layer rejections, the NeedsReconciliation outcome, and the pushed-event channel.",
        ),
        (
            INTENTS_URI,
            "Intents",
            "Intent targeting, execution classes, and when to use a primitive.",
        ),
        (
            PRIMITIVES_URI,
            "Primitives without a tool",
            "Executable primitives without a named tool, their argument shape, and how to reach them via command_execute.",
        ),
        (
            JOB_HANDLERS_URI,
            "Job handlers",
            "Built-in scheduler handlers (echo, sleep, http_probe, http_wait, http_fetch), payloads, and when to use jobs vs intents.",
        ),
    ]
}

pub(crate) fn static_resource_body(uri: &str) -> Option<&'static str> {
    match uri {
        CAPABILITIES_URI => Some(capabilities_body()),
        FAILURE_TAXONOMY_URI => Some(FAILURE_TAXONOMY_BODY),
        INTENTS_URI => Some(intents_body()),
        PRIMITIVES_URI => Some(PRIMITIVES_BODY),
        JOB_HANDLERS_URI => Some(JOB_HANDLERS_BODY),
        _ => None,
    }
}

fn capabilities_body() -> &'static str {
    static BODY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BODY.get_or_init(|| {
        let mut body = CAPABILITIES_BODY.to_owned();
        body.push_str(
            "\n## Tool capability index\n\n| Tool | Required capabilities |\n|---|---|\n",
        );
        for descriptor in crate::catalog::DESCRIPTORS {
            let capabilities = descriptor
                .capabilities
                .iter()
                .map(|capability| format!("`{}`", capability.as_str()))
                .collect::<Vec<_>>()
                .join(", ");
            body.push_str(&format!("| `{}` | {} |\n", descriptor.name, capabilities));
        }
        body
    })
}

fn intents_body() -> &'static str {
    static BODY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BODY.get_or_init(|| {
        let mut table = String::from("| Intent | Tool | Class |\n|---|---|---|\n");
        for descriptor in crate::catalog::DESCRIPTORS {
            if let Some((variant, recovery)) = descriptor.intent {
                table.push_str(&format!(
                    "| `{variant}` | `{}` | {recovery} |\n",
                    descriptor.name
                ));
            }
        }
        INTENTS_BODY.replace("{{INTENT_TABLE}}", &table)
    })
}

#[cfg(test)]
mod catalog_resource_tests {
    #[test]
    fn each_tool_has_exactly_one_capability_index_row() {
        let body = super::static_resource_body(super::CAPABILITIES_URI).unwrap();
        let index = body
            .split("## Tool capability index")
            .nth(1)
            .expect("catalog index");
        for descriptor in crate::catalog::DESCRIPTORS {
            assert_eq!(
                index.matches(&format!("| `{}` |", descriptor.name)).count(),
                1
            );
        }
    }
}
