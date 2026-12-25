"""HTTP client for the Bobby Browser ``/v1`` runtime interface.

Mirrors ``packages/typescript-sdk/src/client.ts``: every request sends
``Authorization``, ``x-interface-version``, ``x-correlation-id``, and
``x-deadline``; mutating calls accept an idempotency key; failures raise
:class:`~bobby_browser.errors.RuntimeClientError`. Stdlib only
(``urllib``, ``json``, ``dataclasses``, ``typing``) -- no third-party HTTP
client.
"""

from __future__ import annotations

import hashlib
import json
import re
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from http.client import IncompleteRead
from typing import Any, Dict, Iterator, List, Mapping, Optional, Sequence

from .errors import RuntimeClientError
from .session_capabilities import is_session_capabilities

# Interface version negotiated via the `x-interface-version` request header.
# Keep aligned with packages/typescript-sdk/src/contracts.ts INTERFACE_VERSION.
INTERFACE_VERSION = "2026-08-19"

_DEFAULT_TIMEOUT_MS = 30_000
_DEFAULT_MAX_JSON_RESPONSE_BYTES = 64 * 1024 * 1024
_MAX_SDK_RESPONSE_BYTES = 256 * 1024 * 1024
_JSON_CONTENT_TYPE = re.compile(r"^application/json(?:\s*;|$)", re.IGNORECASE)

# CommandOutcome.status -> expected HTTP status, mirroring client.ts's
# commandStatus().
_COMMAND_STATUS_HTTP: Dict[str, int] = {
    "completed": 200,
    "restarted": 200,
    "retryableFailure": 503,
    "needsReconciliation": 409,
    "policyDenied": 403,
    "resourceExhausted": 429,
}

# RecoveryDecision.status -> expected HTTP status, mirroring client.ts's
# `recover()` mapping.
_RECOVERY_STATUS_HTTP: Dict[str, int] = {
    "resumed": 200,
    "needsReconciliation": 409,
    "restarted": 200,
}

_MAX_SAFE_INTEGER = 2**53 - 1
_MAX_EVENT_LIMIT = 256
_MAX_EVENT_TRANSPORT_RETRIES = 10
_MAX_EVENT_RETRY_DELAY_MS = 60_000
_EVENT_GAP_REASONS = ("historyLost", "invalidLimit", "invalidCursor")
_TIMESTAMP = re.compile(
    r"(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(?:\.\d{1,9})?(Z|[+-]\d{2}:\d{2})", re.ASCII
)


def _bounded_int(value: object, minimum: int, maximum: int) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and minimum <= value <= maximum


def _is_event_gap(value: object) -> bool:
    return (
        isinstance(value, dict)
        and set(value) == {"reason", "earliestAvailable"}
        and value["reason"] in _EVENT_GAP_REASONS
        and _bounded_int(value["earliestAvailable"], 0, _MAX_SAFE_INTEGER)
    )


def _is_event_batch(value: object, after: int, limit: int) -> bool:
    if not isinstance(value, dict) or set(value) != {"events", "latestAvailable"}:
        return False
    latest = value["latestAvailable"]
    events = value["events"]
    if not _bounded_int(latest, after, _MAX_SAFE_INTEGER) or not isinstance(events, list):
        return False
    if not events or len(events) > limit:
        return False
    previous = after
    for event in events:
        if not isinstance(event, dict) or set(event) != {"cursor", "kind", "payload"}:
            return False
        cursor = event["cursor"]
        if not _bounded_int(cursor, previous + 1, latest) or not isinstance(event["kind"], str):
            return False
        previous = cursor
    return True


def _is_uuid(value: object) -> bool:
    try:
        return isinstance(value, str) and str(uuid.UUID(value)) == value
    except ValueError:
        return False


def _is_timestamp(value: object) -> bool:
    match = _TIMESTAMP.fullmatch(value) if isinstance(value, str) else None
    if match is None:
        return False
    try:
        datetime.fromisoformat(match[1] + match[2].replace("Z", "+00:00"))
    except ValueError:
        return False
    return True


def _is_principal(value: object, *extra: str) -> bool:
    """Whether ``value`` has exactly the principal request fields plus ``extra``."""
    return (
        isinstance(value, Mapping)
        and set(value) == {"principalId", "capabilities", "expiresAt", *extra}
        and _is_uuid(value["principalId"])
        and isinstance(value["capabilities"], (list, tuple))
        and len(value["capabilities"]) > 0
        and all(isinstance(capability, str) and capability for capability in value["capabilities"])
        and _is_timestamp(value["expiresAt"])
    )


@dataclass
class RequestOptions:
    """Per-call overrides. All fields are optional.

    Attributes:
        timeout_ms: Relative timeout in milliseconds (default 30_000).
        deadline: Absolute RFC3339 deadline string; combined with
            ``timeout_ms`` as the earlier of the two, same as the TS client.
        correlation_id: Value for ``x-correlation-id`` (a UUID4 is
            generated when omitted).
        idempotency_key: Value for ``idempotency-key`` on mutating POSTs.
    """

    timeout_ms: Optional[int] = None
    deadline: Optional[str] = None
    correlation_id: Optional[str] = None
    idempotency_key: Optional[str] = None


def _uuid4() -> str:
    return str(uuid.uuid4())


def _effective_deadline(options: Optional[RequestOptions], default_timeout_ms: int) -> tuple[datetime, float]:
    now = datetime.now(timezone.utc)
    monotonic_now = time.monotonic()
    timeout_ms = options.timeout_ms if options else None
    absolute = options.deadline if options else None
    try:
        deadlines = []
        if absolute is not None:
            deadline = datetime.fromisoformat(absolute.replace("Z", "+00:00"))
            if deadline.tzinfo is None:
                raise ValueError("deadline requires a timezone")
            deadlines.append(deadline.astimezone(timezone.utc))
        if timeout_ms is not None or absolute is None:
            relative = default_timeout_ms if timeout_ms is None else timeout_ms
            if isinstance(relative, bool) or not isinstance(relative, int) or relative <= 0:
                raise ValueError("timeout_ms must be a positive integer")
            deadlines.append(now + timedelta(milliseconds=relative))
        deadline = min(deadlines)
        remaining = (deadline - now).total_seconds()
        if remaining <= 0:
            raise ValueError("deadline has elapsed")
    except (ValueError, TypeError, AttributeError, OverflowError) as error:
        raise RuntimeClientError("deadline", message="Request deadline is invalid or has already elapsed") from error
    return deadline, monotonic_now + remaining


def _format_deadline(deadline: datetime) -> str:
    return deadline.isoformat(timespec="milliseconds").replace("+00:00", "Z")


def _deadline_header(options: Optional[RequestOptions], default_timeout_ms: int) -> str:
    return _format_deadline(_effective_deadline(options, default_timeout_ms)[0])


def _remaining(deadline: float) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise RuntimeClientError("deadline", message="Request deadline exceeded")
    return remaining


def _read_response(response: Any, deadline: float, maximum: int) -> bytes:
    # urllib's socket timeout covers one blocking read, not the entire body.
    # read1 performs at most one raw read; renew its timeout from the remaining
    # monotonic budget so a trickling peer cannot extend the request forever.
    read = getattr(response, "read1", response.read)
    _remaining(deadline)
    headers = response.headers or {}
    length = _header_get(headers, "content-length")
    expected_length = None
    if length is not None:
        try:
            if re.fullmatch(r"[0-9]+", length) is None:
                raise ValueError()
            declared = int(length)
        except ValueError:
            raise RuntimeClientError("protocol", status=response.code, message="response content length is invalid") from None
        if declared > maximum:
            raise RuntimeClientError("protocol", status=response.code, message="response exceeds the client byte limit")
        if response.code not in (204, 304) and _header_get(headers, "transfer-encoding") is None:
            expected_length = declared
    data = bytearray()
    while True:
        remaining = _remaining(deadline)
        # HTTPResponse can close its socket as the final chunk is consumed.
        # Re-resolve it each time instead of retaining a closed descriptor.
        stream = response
        for _ in range(5):
            sock = getattr(stream, "_sock", None)
            if sock is not None:
                sock.settimeout(remaining)
                break
            stream = getattr(stream, "fp", None) or getattr(stream, "raw", None)
            if stream is None:
                break
        chunk = read(min(64 * 1024, maximum - len(data) + 1))
        _remaining(deadline)
        if not chunk:
            if expected_length is not None and len(data) < expected_length:
                raise IncompleteRead(b"", expected_length - len(data))
            return bytes(data)
        if len(chunk) > maximum - len(data):
            raise RuntimeClientError("protocol", status=response.code, message="response exceeds the client byte limit")
        data.extend(chunk)


def _header_get(headers: Mapping[str, str], name: str) -> Optional[str]:
    lowered = name.lower()
    for key, value in headers.items():
        if key.lower() == lowered:
            return value
    return None


def _content_type(headers: Mapping[str, str]) -> str:
    raw = _header_get(headers, "content-type") or ""
    return raw.split(";", 1)[0].strip().lower()


def _media_type_essence(value: str) -> Optional[str]:
    essence = value.split(";", 1)[0].strip().lower()
    if essence and re.match(r"^[!#$%&'*+.^_`|~0-9a-z-]+/[!#$%&'*+.^_`|~0-9a-z-]+$", essence):
        return essence
    return None


class BrowserRuntimeClient:
    """Authenticated HTTP client for a Bobby Browser runtime (``bobby serve``).

    Args:
        base_url: Runtime origin. A trailing slash and a trailing ``/v1``
            are stripped, so either ``http://127.0.0.1:7777`` or
            ``http://127.0.0.1:7777/v1`` works.
        bearer_token: Bearer credential for ``Authorization``. Never sent
            anywhere but that header, never logged, never put in a URL.
        timeout_ms: Default relative timeout for calls that do not pass
            ``options`` (default 30_000).
        max_json_response_bytes: JSON response body limit before parsing,
            including error bodies (default 64 MiB, maximum 256 MiB).
        opener: Override ``urllib.request`` opener (tests only).
    """

    def __init__(
        self,
        base_url: str,
        bearer_token: str,
        *,
        timeout_ms: int = _DEFAULT_TIMEOUT_MS,
        max_json_response_bytes: int = _DEFAULT_MAX_JSON_RESPONSE_BYTES,
        opener: Optional[urllib.request.OpenerDirector] = None,
    ) -> None:
        if not base_url or not bearer_token:
            raise ValueError("base_url and bearer_token are required")
        if isinstance(max_json_response_bytes, bool) or not isinstance(max_json_response_bytes, int) or not 0 < max_json_response_bytes <= _MAX_SDK_RESPONSE_BYTES:
            raise ValueError("max_json_response_bytes must be a positive integer within the SDK allocation cap")
        stripped = base_url.rstrip("/")
        if stripped.endswith("/v1"):
            stripped = stripped[: -len("/v1")]
        self._base_url = stripped
        self._bearer_token = bearer_token
        self._timeout_ms = timeout_ms
        self._max_json_response_bytes = max_json_response_bytes
        self._opener = opener or urllib.request.build_opener()

    def __repr__(self) -> str:  # never print the bearer token
        return "BrowserRuntimeClient(bearer_token=[redacted])"

    # ---- sessions ---------------------------------------------------

    def runtime_info(self, options: Optional[RequestOptions] = None) -> Dict[str, Any]:
        """``GET /v1/runtime`` -- version, capabilities, load and any lost sessions."""
        return self._json("GET", "/v1/runtime", None, options, expected_status=200)

    def runtime_info_for_engine(
        self, engine: str, options: Optional[RequestOptions] = None
    ) -> Dict[str, Any]:
        """``GET /v1/runtime?engine=`` -- guarantees for one engine's candidates.

        ``engine`` is ``chromium``, ``firefox``, or ``webKit``, the same
        tokens the Rust and TypeScript clients send. Includes lost sessions
        when available.
        """
        if engine not in ("chromium", "firefox", "webKit"):
            raise self._protocol("engine must be chromium, firefox, or webKit")
        return self._json(
            "GET", f"/v1/runtime?engine={engine}", None, options, expected_status=200
        )

    def events(
        self,
        cursor: int,
        options: Optional[RequestOptions] = None,
        *,
        limit: int = 100,
        max_transport_retries: int = 2,
        retry_delay_ms: int = 50,
    ) -> Iterator[Dict[str, Any]]:
        """``GET /v1/events`` -- yield events after ``cursor``.

        A cursor gap is HTTP 409 with ``error`` and ``gap``. That raises
        :class:`RuntimeClientError` with ``event_gap`` set and stops the
        iterator. Transport failures retry up to ``max_transport_retries``.
        The iterator shares one deadline across all polls and retries.
        """
        if not _bounded_int(cursor, 0, _MAX_SAFE_INTEGER):
            raise self._protocol("event cursor is outside SDK bounds")
        if not _bounded_int(limit, 1, _MAX_EVENT_LIMIT):
            raise self._protocol("event limit is outside SDK bounds")
        if not _bounded_int(max_transport_retries, 0, _MAX_EVENT_TRANSPORT_RETRIES):
            raise self._protocol("event retry count is outside SDK bounds")
        if not _bounded_int(retry_delay_ms, 0, _MAX_EVENT_RETRY_DELAY_MS):
            raise self._protocol("event retry delay is outside SDK bounds")
        deadline_budget = _effective_deadline(options, self._timeout_ms)
        after = cursor
        failures = 0
        while True:
            try:
                status, payload = self._request(
                    "GET",
                    f"/v1/events?after={after}&limit={limit}",
                    None,
                    options,
                    deadline_budget=deadline_budget,
                )
            except RuntimeClientError as error:
                if error.kind != "transport" or failures >= max_transport_retries:
                    raise
                failures += 1
                time.sleep(min(retry_delay_ms / 1000, _remaining(deadline_budget[1])))
                continue
            failures = 0
            if status == 409 and isinstance(payload, dict) and set(payload) == {"error", "gap"}:
                gap = payload["gap"]
                error_body = payload["error"]
                if not _is_event_gap(gap) or not isinstance(error_body, dict):
                    raise self._protocol("event gap response has an unexpected shape", status)
                raise RuntimeClientError(
                    "http",
                    status=status,
                    code=error_body.get("code") if isinstance(error_body.get("code"), str) else None,
                    message="event history has a cursor gap",
                    event_gap=gap,
                )
            if status != 200:
                raise self._response_error(status, payload)
            if not _is_event_batch(payload, after, limit):
                raise self._protocol("event batch has an unexpected shape", status)
            for event in payload["events"]:
                after = event["cursor"]
                yield event

    def create_session(
        self, input: Mapping[str, Any], options: Optional[RequestOptions] = None
    ) -> Dict[str, Any]:
        """``POST /v1/sessions`` -- create a browser session."""
        return self._json("POST", "/v1/sessions", input, options, expected_status=200)

    def read_session(
        self, session_id: Optional[str] = None, options: Optional[RequestOptions] = None
    ) -> Any:
        """Read session state.

        There is no ``GET /v1/sessions/{id}`` on the wire, only
        ``GET /v1/sessions`` (full array, no pagination). With
        ``session_id`` omitted this returns that full list; with it set,
        this filters client-side and returns the one matching
        :class:`SessionState`, raising :class:`RuntimeClientError` with
        ``kind="protocol"`` if no session with that id is active.
        """
        sessions = self._json("GET", "/v1/sessions", None, options, expected_status=200)
        if not isinstance(sessions, list):
            raise self._protocol("sessions response has an unexpected shape")
        if session_id is None:
            return sessions
        for session in sessions:
            if isinstance(session, dict) and session.get("id") == session_id:
                return session
        raise self._protocol(f"no active session with id {session_id!r}", 200)

    def session_capabilities(self, session_id: str, options: Optional[RequestOptions] = None) -> Dict[str, Any]:
        """Read passive availability observations for a session; requires session:read."""
        try:
            identifier = str(uuid.UUID(session_id))
        except (ValueError, TypeError, AttributeError):
            raise self._protocol("session id must be a UUID") from None
        report = self._json("GET", f"/v1/sessions/{identifier}/capabilities", None, options, expected_status=200)
        if not is_session_capabilities(report) or report["sessionId"] != identifier:
            raise self._protocol("session capability response has an unexpected version, session, or shape", 200)
        return report

    def delete_session(self, session_id: str, options: Optional[RequestOptions] = None) -> None:
        """``DELETE /v1/sessions/{id}`` -- tear down a session (204 on success)."""
        self._empty("DELETE", f"/v1/sessions/{urllib.parse.quote(session_id)}", options)

    # ---- pages --------------------------------------------------------

    def open_page(
        self, input: Mapping[str, Any], options: Optional[RequestOptions] = None
    ) -> Dict[str, Any]:
        """``POST /v1/pages`` -- open a page in a session."""
        return self._json("POST", "/v1/pages", input, options, expected_status=200)

    def read_page(
        self,
        session_id: str,
        page_id: str,
        *,
        max_controls: Optional[int] = None,
        options: Optional[RequestOptions] = None,
    ) -> Dict[str, Any]:
        """``GET /v1/sessions/{session}/pages/{page}/forms`` -- read-only
        ``FormSnapshot`` (the PageRead HTTP surface; same contract as MCP
        ``form_snapshot``). Page-derived controls carry ``pageDerived: true``.
        ``max_controls`` is optional, 1 through 512.
        """
        if max_controls is not None and not (1 <= max_controls <= 512):
            raise self._protocol("max_controls must be between 1 and 512")
        query = f"?maxControls={max_controls}" if max_controls is not None else ""
        path = (
            f"/v1/sessions/{urllib.parse.quote(session_id)}"
            f"/pages/{urllib.parse.quote(page_id)}/forms{query}"
        )
        return self._json("GET", path, None, options, expected_status=200)

    # ---- commands -------------------------------------------------------

    def submit_command(
        self, envelope: Mapping[str, Any], options: Optional[RequestOptions] = None
    ) -> Dict[str, Any]:
        """``POST /v1/commands`` -- submit a raw ``CommandEnvelope``.

        Returns the ``CommandOutcome`` body unmodified (its ``status``
        discriminator field is preserved exactly as the server sent it --
        ``completed``, ``retryableFailure``, ``needsReconciliation``,
        ``policyDenied``, ``resourceExhausted``, ``restarted``, or
        ``failed``) after checking the HTTP status matches the documented
        mapping for that status.
        Page-derived inspection, accessibility, form, and extraction evidence
        retains its ``pageDerived: true`` marker in the returned dictionary.
        """
        status, payload = self._request("POST", "/v1/commands", envelope, options)
        if not isinstance(payload, dict) or "status" not in payload:
            raise self._response_error(status, payload)
        expected = _command_outcome_http_status(payload)
        if expected is None:
            raise self._protocol("command outcome has an invalid status or failure code", status)
        if expected != status:
            raise self._protocol(
                "command outcome status does not match HTTP mapping", status
            )
        return payload

    # ---- checkpoints / recovery ------------------------------------------

    def create_checkpoint(
        self, input: Mapping[str, Any], options: Optional[RequestOptions] = None
    ) -> Dict[str, Any]:
        """``POST /v1/checkpoints`` -- persist a workflow checkpoint."""
        return self._json("POST", "/v1/checkpoints", input, options, expected_status=200)

    def recovery_status(
        self, workflow_id: str, options: Optional[RequestOptions] = None
    ) -> Dict[str, Any]:
        """``GET /v1/recovery/{workflowId}`` -- current recovery status."""
        path = f"/v1/recovery/{urllib.parse.quote(workflow_id)}"
        return self._json("GET", path, None, options, expected_status=200)

    def recover_workflow(
        self, workflow_id: str, options: Optional[RequestOptions] = None
    ) -> Dict[str, Any]:
        """``POST /v1/recovery/{workflowId}`` -- resume, reconcile, or
        restart a workflow. ``needsReconciliation`` maps to HTTP 409;
        ``resumed`` and ``restarted`` map to 200.
        """
        path = f"/v1/recovery/{urllib.parse.quote(workflow_id)}"
        status, payload = self._request("POST", path, None, options)
        if not isinstance(payload, dict) or "status" not in payload:
            raise self._response_error(status, payload)
        decision = payload["status"]
        if not isinstance(decision, str) or decision not in _RECOVERY_STATUS_HTTP:
            raise self._protocol("recovery decision has an invalid status", status)
        expected = _RECOVERY_STATUS_HTTP[decision]
        if expected != status:
            raise self._protocol(
                "recovery decision status does not match HTTP mapping", status
            )
        return payload

    # ---- context --------------------------------------------------------

    def workflow_run(
        self,
        session_id: str,
        page_id: str,
        workflow: str,
        inputs: Optional[Mapping[str, Any]] = None,
        options: Optional[RequestOptions] = None,
        *,
        workflow_id: Optional[str] = None,
        run_id: Optional[str] = None,
        from_step: Optional[str] = None,
    ) -> Dict[str, Any]:
        """``POST /v1/workflows/run`` -- run a named workflow.

        ``run_id`` and ``from_step`` resume a stopped file workflow on the
        same connection. ``from_step`` is sent as the wire field ``from``.
        """
        body: Dict[str, Any] = {
            "sessionId": session_id,
            "pageId": page_id,
            "workflow": workflow,
            "inputs": dict(inputs or {}),
        }
        if workflow_id is not None:
            body["workflowId"] = workflow_id
        if run_id is not None:
            body["runId"] = run_id
        if from_step is not None:
            body["from"] = from_step
        return self._json("POST", "/v1/workflows/run", body, options, expected_status=200)

    def context_ask(
        self,
        session_id: str,
        page_id: str,
        description: str,
        options: Optional[RequestOptions] = None,
    ) -> Dict[str, Any]:
        """``GET /v1/context/ask`` -- remembered target for a description.

        The result carries ``pageDerived: true`` on either a hit or miss.
        """
        encoded = len(description.encode("utf-8"))
        if not (1 <= encoded <= 256):
            raise self._protocol("description must contain between 1 and 256 bytes")
        query = urllib.parse.urlencode(
            {"sessionId": session_id, "pageId": page_id, "description": description}
        )
        return self._json("GET", f"/v1/context/ask?{query}", None, options, expected_status=200)

    def context_neighbors(
        self,
        session_id: str,
        page_id: str,
        description: str,
        options: Optional[RequestOptions] = None,
    ) -> Dict[str, Any]:
        """``GET /v1/context/neighbors`` -- remembered form around a control.

        The result carries ``pageDerived: true`` on either a hit or miss.
        """
        encoded = len(description.encode("utf-8"))
        if not (1 <= encoded <= 256):
            raise self._protocol("description must contain between 1 and 256 bytes")
        query = urllib.parse.urlencode(
            {"sessionId": session_id, "pageId": page_id, "description": description}
        )
        return self._json(
            "GET", f"/v1/context/neighbors?{query}", None, options, expected_status=200
        )

    def context_site(
        self, site_key: str, options: Optional[RequestOptions] = None
    ) -> Dict[str, Any]:
        """``GET /v1/context/site/{key}`` -- durable per-site context view."""
        if not site_key:
            raise self._protocol("site key must not be empty")
        path = f"/v1/context/site/{urllib.parse.quote(site_key, safe='')}"
        return self._json("GET", path, None, options, expected_status=200)

    # ---- artifacts --------------------------------------------------------

    def read_artifact(
        self, reference: Mapping[str, Any], options: Optional[RequestOptions] = None
    ) -> bytes:
        """``GET /v1/artifacts/{artifactId}`` -- verified artifact bytes.

        ``reference`` is an ``ArtifactReference``: ``artifactId``,
        ``sha256``, ``bytes``, and ``mediaType``. Checks ``Content-Type``
        and ``Content-Length`` against the reference, then verifies
        SHA-256 before returning anything -- no bytes are handed back on a
        mismatch.
        """
        artifact_id = reference.get("artifactId")
        if not artifact_id or not isinstance(artifact_id, str):
            raise self._protocol("artifact reference is missing artifactId")
        expected_bytes = reference.get("bytes")
        if isinstance(expected_bytes, bool) or not isinstance(expected_bytes, int) or not 0 <= expected_bytes <= _MAX_SDK_RESPONSE_BYTES:
            raise self._protocol("artifact reference is outside the client hard bound")
        path = f"/v1/artifacts/{urllib.parse.quote(artifact_id)}"
        status, content_type, headers, raw = self._request_raw("GET", path, None, options, max_bytes=expected_bytes)
        if status != 200:
            raise self._response_error(status, self._decode_json_or_none(raw, content_type))
        expected_media_type = _media_type_essence(str(reference.get("mediaType", "")))
        if expected_media_type is None or content_type != expected_media_type:
            raise self._protocol("artifact media type does not match its reference", status)
        content_length = _header_get(headers, "content-length")
        if (
            content_length is None
            or not content_length.isdigit()
            or int(content_length) != expected_bytes
            or len(raw) != expected_bytes
        ):
            raise self._protocol("artifact content length does not match its reference", status)
        digest = hashlib.sha256(raw).hexdigest()
        expected_sha256 = str(reference.get("sha256", "")).lower()
        if digest != expected_sha256:
            raise self._protocol("artifact digest does not match its reference", status)
        return raw

    # ---- jobs --------------------------------------------------------

    def submit_job(
        self, input: Mapping[str, Any], options: Optional[RequestOptions] = None
    ) -> Dict[str, Any]:
        """``POST /v1/jobs`` -- submit a bounded runtime job."""
        return self._json("POST", "/v1/jobs", input, options, expected_status=201)

    def job_status(self, job_id: str, options: Optional[RequestOptions] = None) -> Dict[str, Any]:
        """``GET /v1/jobs/{jobId}`` -- read the authenticated principal's job."""
        path = f"/v1/jobs/{urllib.parse.quote(job_id)}"
        return self._json("GET", path, None, options, expected_status=200)

    def resolve_job(self, job_id: str, input: Mapping[str, Any], options: Optional[RequestOptions] = None) -> Dict[str, Any]:
        """Record an owner-scoped operator attestation without replaying the job."""
        try:
            valid_id = job_id.startswith("job_") and str(uuid.UUID(job_id[4:])) == job_id[4:]
        except (ValueError, AttributeError):
            valid_id = False
        digest = input.get("evidenceSha256")
        if not valid_id or set(input) != {"decision", "evidenceSha256"} or input.get("decision") not in ("effectObserved", "effectAbsent") or not isinstance(digest, str) or len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest):
            raise self._protocol("job resolution request has an invalid shape")
        receipt = self._json("POST", f"/v1/jobs/{urllib.parse.quote(job_id, safe='')}/resolution", input, options, expected_status=200)
        if set(receipt) != {"decision", "evidenceSha256", "jobId", "actor", "resolvedAt", "provenance"} or receipt.get("jobId") != job_id or receipt.get("decision") != input["decision"] or receipt.get("evidenceSha256") != digest or receipt.get("provenance") != "operatorAttested" or not isinstance(receipt.get("actor"), str) or not 0 < len(receipt["actor"]) <= 256:
            raise self._protocol("resolution receipt does not match its request")
        try:
            if str(uuid.UUID(receipt["actor"])) != receipt["actor"]: raise ValueError("invalid actor")
            resolved_at = datetime.fromisoformat(receipt["resolvedAt"].replace("Z", "+00:00"))
            if resolved_at.tzinfo is None: raise ValueError("missing timezone")
        except (ValueError, TypeError, KeyError, AttributeError):
            raise self._protocol("invalid resolution timestamp")
        return receipt

    def cancel_job(self, job_id: str, options: Optional[RequestOptions] = None) -> None:
        """``DELETE /v1/jobs/{jobId}`` -- cancel the authenticated principal's job."""
        self._empty("DELETE", f"/v1/jobs/{urllib.parse.quote(job_id)}", options)

    # ---- principals ------------------------------------------------------

    def issue_principal(
        self, input: Mapping[str, Any], options: Optional[RequestOptions] = None
    ) -> Dict[str, Any]:
        """``POST /v1/principals`` -- issue a scoped principal; requires authority:admin."""
        if not _is_principal(input):
            raise self._protocol("principal request has an invalid shape")
        request = dict(input)
        status, content_type, _headers, raw = self._request_raw("POST", "/v1/principals", request, options)
        payload = self._decode_json_or_none(raw, content_type)
        if not 200 <= status < 300:
            raise self._response_error(status, payload)
        # The body holds the issued bearer, so the error text is fixed.
        if (
            status != 201
            or not _is_principal(payload, "bearer")
            or not isinstance(payload["bearer"], str)
            or not payload["bearer"]
            or payload["principalId"] != request["principalId"]
        ):
            raise self._protocol("issued principal response has an unexpected shape", status)
        return payload

    def revoke_principal(self, principal_id: str, options: Optional[RequestOptions] = None) -> None:
        """``DELETE /v1/principals/{id}`` -- revoke a principal; requires authority:admin."""
        if not _is_uuid(principal_id):
            raise self._protocol("principal id must be a UUID")
        self._empty("DELETE", f"/v1/principals/{principal_id}", options)

    # ---- transport --------------------------------------------------------

    def _headers(self, options: Optional[RequestOptions], has_body: bool, deadline: Optional[str] = None) -> Dict[str, str]:
        correlation_id = (options.correlation_id if options else None) or _uuid4()
        headers = {
            "Authorization": f"Bearer {self._bearer_token}",
            "x-interface-version": INTERFACE_VERSION,
            "x-correlation-id": correlation_id,
            "x-deadline": deadline or _deadline_header(options, self._timeout_ms),
        }
        if options is not None and options.idempotency_key:
            headers["idempotency-key"] = options.idempotency_key
        if has_body:
            headers["content-type"] = "application/json"
        return headers

    def _request_raw(
        self,
        method: str,
        path: str,
        body: Optional[Mapping[str, Any]],
        options: Optional[RequestOptions],
        *,
        max_bytes: Optional[int] = None,
        deadline_budget: Optional[tuple[datetime, float]] = None,
    ) -> tuple:
        """Returns (status, content_type, headers, raw_bytes)."""
        url = f"{self._base_url}{path}"
        deadline, budget = deadline_budget or _effective_deadline(options, self._timeout_ms)
        headers = self._headers(options, body is not None, _format_deadline(deadline))
        if method == "GET" and path.partition("?")[0] == "/v1/runtime":
            headers["x-bobby-include-lost-sessions"] = "true"
        data = json.dumps(body).encode("utf-8") if body is not None else None
        request = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            try:
                response = self._opener.open(request, timeout=_remaining(budget))
            except urllib.error.HTTPError as error:
                response = error
            try:
                status = response.code
                response_headers = dict(response.headers.items()) if response.headers else {}
                maximum = max_bytes if status == 200 and max_bytes is not None else self._max_json_response_bytes
                raw = _read_response(response, budget, maximum)
            finally:
                response.close()
        except TimeoutError as error:
            raise RuntimeClientError("deadline", message="Request deadline exceeded") from error
        except urllib.error.URLError as error:
            if isinstance(error.reason, TimeoutError):
                raise RuntimeClientError("deadline", message="Request deadline exceeded") from error
            raise RuntimeClientError("transport", message=f"Runtime transport request failed: {error.reason}") from error
        except (ConnectionError, IncompleteRead) as error:
            raise RuntimeClientError("transport", message="Runtime transport connection failed") from error
        content_type = _content_type(response_headers)
        return status, content_type, response_headers, raw

    def _decode_json_or_none(self, raw: bytes, content_type: str) -> Any:
        if not _JSON_CONTENT_TYPE.match(content_type):
            return None
        try:
            return json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            return None

    def _request(
        self,
        method: str,
        path: str,
        body: Optional[Mapping[str, Any]],
        options: Optional[RequestOptions],
        *,
        deadline_budget: Optional[tuple[datetime, float]] = None,
    ) -> tuple:
        """Returns (status, parsed_json_payload)."""
        status, content_type, _headers, raw = self._request_raw(
            method, path, body, options, deadline_budget=deadline_budget
        )
        if not _JSON_CONTENT_TYPE.match(content_type):
            raise self._protocol("response content type must be application/json", status)
        try:
            payload = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            raise self._protocol("response body is not valid JSON", status) from error
        return status, payload

    def _json(
        self,
        method: str,
        path: str,
        body: Optional[Mapping[str, Any]],
        options: Optional[RequestOptions],
        *,
        expected_status: int,
    ) -> Any:
        status, payload = self._request(method, path, body, options)
        if status != expected_status:
            raise self._response_error(status, payload)
        return payload

    def _empty(self, method: str, path: str, options: Optional[RequestOptions]) -> None:
        status, content_type, _headers, raw = self._request_raw(method, path, None, options)
        if status == 204:
            return
        payload = self._decode_json_or_none(raw, content_type)
        raise self._response_error(status, payload)

    def _response_error(self, status: int, payload: Any) -> RuntimeClientError:
        if isinstance(payload, dict) and set(payload.keys()) == {"error"} and isinstance(
            payload["error"], dict
        ):
            return RuntimeClientError.from_interface_error(
                "http", status, payload["error"], self._bearer_token
            )
        return self._protocol("response has an unexpected status or shape", status)

    def _protocol(self, message: str, status: Optional[int] = None) -> RuntimeClientError:
        return RuntimeClientError("protocol", status=status, message=message)


def _command_outcome_http_status(outcome: Mapping[str, Any]) -> Optional[int]:
    """Mirrors client.ts's commandStatus(): CommandOutcome.status -> HTTP status."""
    status = outcome.get("status")
    if not isinstance(status, str):
        return None
    if status == "failed":
        error = outcome.get("error")
        if not isinstance(error, dict) or not isinstance(error.get("code"), str):
            return None
        return 422 if error["code"] == "invalidRequest" else 500
    return _COMMAND_STATUS_HTTP.get(status)
