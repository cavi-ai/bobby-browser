//! Interface versioning, correlation, errors, and operation authority.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    ArtifactId, Capability, CapabilitySet, CommandId, CommandOutcome, ErrorLayer, PrincipalId,
};

/// Value of the `x-interface-version` header for this release.
pub const CURRENT_INTERFACE_VERSION: &str = "2026-08-19";

/// Send this header with value `true` to include lost sessions in runtime info.
pub const INCLUDE_LOST_SESSIONS_HEADER: &str = "x-bobby-include-lost-sessions";

/// Marker for the sole supported interface version ([`CURRENT_INTERFACE_VERSION`]).
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct InterfaceVersion;

impl InterfaceVersion {
    pub const CURRENT: Self = Self;
}

impl TryFrom<&str> for InterfaceVersion {
    type Error = InterfaceValidationError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        if value == CURRENT_INTERFACE_VERSION {
            Ok(Self)
        } else {
            Err(InterfaceValidationError::UnsupportedInterfaceVersion(
                value.to_owned(),
            ))
        }
    }
}

impl TryFrom<String> for InterfaceVersion {
    type Error = InterfaceValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}

impl Serialize for InterfaceVersion {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(CURRENT_INTERFACE_VERSION)
    }
}

impl<'de> Deserialize<'de> for InterfaceVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_from(value).map_err(serde::de::Error::custom)
    }
}

/// Correlation id for a single request (`x-correlation-id`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct CorrelationId(Uuid);

impl CorrelationId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn from_uuid(value: Uuid) -> Self {
        Self(value)
    }

    pub fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl Default for CorrelationId {
    fn default() -> Self {
        Self::new()
    }
}

/// Caller-provided key that identifies a repeated request (`idempotency-key`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for IdempotencyKey {
    type Error = InterfaceValidationError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        if !(1..=128).contains(&value.len())
            || !value
                .as_bytes()
                .iter()
                .all(|byte| (0x20..=0x7e).contains(byte))
        {
            return Err(InterfaceValidationError::InvalidIdempotencyKey);
        }
        Ok(Self(value.to_owned()))
    }
}

impl TryFrom<String> for IdempotencyKey {
    type Error = InterfaceValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}

impl Serialize for IdempotencyKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for IdempotencyKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_from(value).map_err(serde::de::Error::custom)
    }
}

#[derive(
    Debug, Clone, Copy, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct EventCursor(pub u64);

impl EventCursor {
    pub const ZERO: Self = Self(0);
}

impl From<u64> for EventCursor {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

/// One runtime event; the store assigns `cursor` on append.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub cursor: EventCursor,
    pub kind: String,
    pub payload: serde_json::Value,
}

impl Event {
    pub fn new(kind: impl Into<String>, payload: serde_json::Value) -> Self {
        Self {
            cursor: EventCursor::ZERO,
            kind: kind.into(),
            payload,
        }
    }
}

/// Events after a cursor, oldest first, with the latest cursor in the store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct EventBatch {
    pub events: Vec<Event>,
    pub latest_available: EventCursor,
}

/// Why an event read could not continue from its cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum EventGapReason {
    HistoryLost,
    InvalidLimit,
    InvalidCursor,
}

/// A refused event read and the earliest cursor still available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct EventGap {
    pub reason: EventGapReason,
    pub earliest_available: EventCursor,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RequestContext {
    pub interface_version: InterfaceVersion,
    pub correlation_id: CorrelationId,
    pub principal_id: PrincipalId,
    pub capabilities: CapabilitySet,
    pub deadline: crate::WireTimestamp,
    pub idempotency_key: Option<IdempotencyKey>,
}

impl RequestContext {
    pub fn new_for_test(
        principal_id: PrincipalId,
        capabilities: impl IntoIterator<Item = Capability>,
        deadline: crate::WireTimestamp,
    ) -> Self {
        Self {
            interface_version: InterfaceVersion::CURRENT,
            correlation_id: CorrelationId::new(),
            principal_id,
            capabilities: CapabilitySet::new(capabilities),
            deadline,
            idempotency_key: None,
        }
    }

    /// Checks values whose validity depends on the instant an adapter dispatches the request.
    pub fn validate_at(
        &self,
        dispatch_time: crate::WireTimestamp,
    ) -> Result<(), InterfaceValidationError> {
        if self.deadline <= dispatch_time {
            return Err(InterfaceValidationError::ExpiredDeadline);
        }
        Ok(())
    }
}

/// Transport-neutral interface operations and their required capabilities.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InterfaceOperation {
    RuntimeInfo,
    CreateSession,
    ReadSession,
    DeleteSession,
    OpenPage,
    ReadPage,
    ClosePage,
    SubmitCommand,
    CreateCheckpoint,
    ReadCheckpoint,
    RecoverWorkflow,
    ReadArtifact,
    ReadContext,
    CaptureArtifact,
    SubscribeEvents,
    SubmitJob,
    ReadJob,
    CancelJob,
    ResolveJob,
    IssuePrincipal,
    RevokePrincipal,
}

impl InterfaceOperation {
    pub const ALL: [Self; 21] = [
        Self::RuntimeInfo,
        Self::CreateSession,
        Self::ReadSession,
        Self::DeleteSession,
        Self::OpenPage,
        Self::ReadPage,
        Self::ClosePage,
        Self::SubmitCommand,
        Self::CreateCheckpoint,
        Self::ReadCheckpoint,
        Self::RecoverWorkflow,
        Self::ReadArtifact,
        Self::ReadContext,
        Self::CaptureArtifact,
        Self::SubscribeEvents,
        Self::SubmitJob,
        Self::ReadJob,
        Self::CancelJob,
        Self::ResolveJob,
        Self::IssuePrincipal,
        Self::RevokePrincipal,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RuntimeInfo => "runtimeInfo",
            Self::CreateSession => "createSession",
            Self::ReadSession => "readSession",
            Self::DeleteSession => "deleteSession",
            Self::OpenPage => "openPage",
            Self::ReadPage => "readPage",
            Self::ClosePage => "closePage",
            Self::SubmitCommand => "submitCommand",
            Self::CreateCheckpoint => "createCheckpoint",
            Self::ReadCheckpoint => "readCheckpoint",
            Self::RecoverWorkflow => "recoverWorkflow",
            Self::ReadArtifact => "readArtifact",
            Self::ReadContext => "readContext",
            Self::CaptureArtifact => "captureArtifact",
            Self::SubscribeEvents => "subscribeEvents",
            Self::SubmitJob => "submitJob",
            Self::ReadJob => "readJob",
            Self::CancelJob => "cancelJob",
            Self::ResolveJob => "resolveJob",
            Self::IssuePrincipal => "issuePrincipal",
            Self::RevokePrincipal => "revokePrincipal",
        }
    }

    pub const fn required(self) -> &'static [Capability] {
        match self {
            Self::RuntimeInfo => &[Capability::SessionRead],
            Self::CreateSession => &[Capability::SessionWrite],
            Self::ReadSession => &[Capability::SessionRead],
            Self::DeleteSession => &[Capability::SessionWrite],
            Self::OpenPage => &[Capability::PageWrite],
            Self::ReadPage => &[Capability::PageRead],
            Self::ClosePage => &[Capability::PageWrite],
            Self::SubmitCommand => &[Capability::BrowserMutate],
            Self::CreateCheckpoint => &[Capability::RecoveryWrite],
            Self::ReadCheckpoint => &[Capability::RecoveryRead],
            Self::RecoverWorkflow => &[Capability::RecoveryWrite],
            Self::ReadArtifact => &[Capability::ArtifactRead],
            Self::ReadContext => &[Capability::ContextRead],
            Self::CaptureArtifact => &[Capability::ArtifactCapture],
            Self::SubscribeEvents => &[Capability::SessionRead],
            Self::SubmitJob => &[Capability::JobSubmit],
            Self::ReadJob => &[Capability::JobRead],
            Self::CancelJob => &[Capability::JobCancel],
            Self::ResolveJob => &[
                Capability::JobRead,
                Capability::JobCancel,
                Capability::AuthorityAdmin,
            ],
            Self::IssuePrincipal => &[Capability::AuthorityAdmin],
            Self::RevokePrincipal => &[Capability::AuthorityAdmin],
        }
    }
}

#[cfg(test)]
mod interface_operation_tests {
    use super::InterfaceOperation;
    use std::collections::HashSet;

    #[test]
    fn all_is_exhaustive_and_unique() {
        let expected_names = [
            "runtimeInfo",
            "createSession",
            "readSession",
            "deleteSession",
            "openPage",
            "readPage",
            "closePage",
            "submitCommand",
            "createCheckpoint",
            "readCheckpoint",
            "recoverWorkflow",
            "readArtifact",
            "readContext",
            "captureArtifact",
            "subscribeEvents",
            "submitJob",
            "readJob",
            "cancelJob",
            "resolveJob",
            "issuePrincipal",
            "revokePrincipal",
        ];

        fn listed(operation: InterfaceOperation) {
            match operation {
                InterfaceOperation::RuntimeInfo
                | InterfaceOperation::CreateSession
                | InterfaceOperation::ReadSession
                | InterfaceOperation::DeleteSession
                | InterfaceOperation::OpenPage
                | InterfaceOperation::ReadPage
                | InterfaceOperation::ClosePage
                | InterfaceOperation::SubmitCommand
                | InterfaceOperation::CreateCheckpoint
                | InterfaceOperation::ReadCheckpoint
                | InterfaceOperation::RecoverWorkflow
                | InterfaceOperation::ReadArtifact
                | InterfaceOperation::ReadContext
                | InterfaceOperation::CaptureArtifact
                | InterfaceOperation::SubscribeEvents
                | InterfaceOperation::SubmitJob
                | InterfaceOperation::ReadJob
                | InterfaceOperation::CancelJob
                | InterfaceOperation::ResolveJob
                | InterfaceOperation::IssuePrincipal
                | InterfaceOperation::RevokePrincipal => {}
            }
            assert!(InterfaceOperation::ALL.contains(&operation));
        }

        for (operation, expected_name) in InterfaceOperation::ALL.into_iter().zip(expected_names) {
            listed(operation);
            assert_eq!(operation.as_str(), expected_name);
        }
        assert_eq!(
            InterfaceOperation::ALL
                .into_iter()
                .collect::<HashSet<_>>()
                .len(),
            InterfaceOperation::ALL.len()
        );
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum InterfaceEvent {
    CommandOutcome {
        cursor: EventCursor,
        command_id: CommandId,
        outcome: CommandOutcome,
    },
    ArtifactCaptured {
        cursor: EventCursor,
        artifact_id: ArtifactId,
    },
    EventGap {
        earliest_available_cursor: EventCursor,
    },
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum InterfaceErrorCode {
    InvalidRequest,
    UnsupportedInterfaceVersion,
    InvalidIdempotencyKey,
    IdempotencyConflict,
    DeadlineExceeded,
    AuthenticationFailed,
    TokenExpired,
    MissingCapability,
    MalformedScope,
    ArtifactDenied,
    UnsupportedOperation,
    NotFound,
    ResourceExhausted,
    EngineUnreachable,
    /// A browser command on a page failed; `retryable` says whether the same
    /// call can succeed when resent.
    BrowserCommandFailed,
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InterfaceError {
    pub code: InterfaceErrorCode,
    pub layer: ErrorLayer,
    pub message: String,
    pub correlation_id: CorrelationId,
    pub command_id: Option<CommandId>,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    pub reconciliation_required: bool,
    pub required_capability: Option<Capability>,
}

#[derive(Debug, Clone, Error, Eq, PartialEq)]
pub enum InterfaceValidationError {
    #[error("unsupported interface version: {0}")]
    UnsupportedInterfaceVersion(String),
    #[error("idempotency key must contain 1-128 printable ASCII characters")]
    InvalidIdempotencyKey,
    #[error("request deadline must be after dispatch time")]
    ExpiredDeadline,
}
