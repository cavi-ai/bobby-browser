"""Unit tests for bobby_browser.client against a local fake HTTP server.

No real bobby-browser runtime involved -- see test_live_runtime.py for the
one test that starts the real thing. These cover: the auth header contract,
idempotency-key passthrough, the 429 retryAfterMs surface, the 409
needsReconciliation surface on submit_command, and that the CommandOutcome
status discriminator survives the round trip unmodified.
"""

from __future__ import annotations

import hashlib
import json
import sys
import threading
import time
import unittest
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from types import MappingProxyType
from typing import Callable
from urllib.error import URLError

# `python3 -m unittest discover -s packages/python-sdk/tests` (the CI /
# check-version-agreement.py-adjacent gate) runs straight from a checkout
# with no `pip install` step first. `packages/python-sdk` (this file's
# grandparent) is the source package root; put it on sys.path so
# `bobby_browser` resolves to the checkout's own source.
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from bobby_browser import BrowserRuntimeClient, RequestOptions, RuntimeClientError  # noqa: E402


class _Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):  # noqa: A002 - stdlib signature
        pass  # keep test output quiet

    def _dispatch(self) -> None:
        self.server.route_handler(self)  # type: ignore[attr-defined]

    def do_GET(self) -> None:  # noqa: N802 - stdlib naming
        self._dispatch()

    def do_POST(self) -> None:  # noqa: N802
        self._dispatch()

    def do_DELETE(self) -> None:  # noqa: N802
        self._dispatch()

    def read_body(self) -> bytes:
        length = int(self.headers.get("Content-Length", "0") or "0")
        return self.rfile.read(length) if length else b""

    def reply_json(self, status: int, payload) -> None:
        body = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class _FakeServer:
    def __init__(self, handler: Callable[[_Handler], None]) -> None:
        self.httpd = HTTPServer(("127.0.0.1", 0), _Handler)
        self.httpd.route_handler = handler  # type: ignore[attr-defined]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.httpd.server_port}"

    def close(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)


class ClientUnitTests(unittest.TestCase):
    def _serve(self, handler: Callable[[_Handler], None]) -> _FakeServer:
        server = _FakeServer(handler)
        self.addCleanup(server.close)
        return server

    def test_resolution_validates_evidence_and_binds_receipts(self) -> None:
        job_id = "job_00000000-0000-4000-8000-000000000001"
        input = {"decision": "effectAbsent", "evidenceSha256": "a" * 64}
        calls = []
        def handler(req: _Handler) -> None:
            calls.append(req.path)
            self.assertEqual(json.loads(req.read_body()), input)
            req.reply_json(200, {**input, "jobId": job_id, "actor": "00000000-0000-4000-8000-000000000002", "resolvedAt": "2026-10-05T00:00:00Z", "provenance": "operatorAttested" if len(calls) == 1 else "runtimeVerified"})
        server = self._serve(handler)
        client = BrowserRuntimeClient(base_url=server.base_url, bearer_token="test-token")
        with self.assertRaises(RuntimeClientError): client.resolve_job(job_id, {**input, "evidenceSha256": "bad"})
        self.assertEqual(calls, [])
        self.assertEqual(client.resolve_job(job_id, input)["provenance"], "operatorAttested")
        with self.assertRaises(RuntimeClientError): client.resolve_job(job_id, input)
        self.assertEqual(calls, [f"/v1/jobs/{job_id}/resolution"] * 2)

    def test_context_site_encodes_site_key_as_one_segment(self) -> None:
        def handler(req: _Handler) -> None:
            self.assertEqual(req.path, "/v1/context/site/https%3A%2F%2Fexample.com%2Faccount")
            req.reply_json(200, {"siteKey": "https://example.com/account", "pages": {}})
        server = self._serve(handler)
        client = BrowserRuntimeClient(base_url=server.base_url, bearer_token="test-token")
        self.assertEqual(client.context_site("https://example.com/account")["siteKey"], "https://example.com/account")

    def test_runtime_info_for_engine_sends_the_engine_query(self) -> None:
        def handler(req: _Handler) -> None:
            self.assertEqual(req.path, "/v1/runtime?engine=firefox")
            req.reply_json(200, {"engineScope": "firefox", "version": "test", "capabilities": []})
        server = self._serve(handler)
        client = BrowserRuntimeClient(base_url=server.base_url, bearer_token="test-token")
        self.assertEqual(client.runtime_info_for_engine("firefox")["engineScope"], "firefox")
        with self.assertRaises(RuntimeClientError):
            client.runtime_info_for_engine("webkit")

    def test_runtime_info_requests_lost_sessions_on_both_scopes(self) -> None:
        lost_sessions = [{
            "sessionId": "00000000-0000-4000-8000-000000000005",
            "pageIds": ["00000000-0000-4000-8000-000000000009"],
        }]

        def handler(req: _Handler) -> None:
            payload = {"version": "test", "capabilities": []}
            if req.headers.get("x-bobby-include-lost-sessions") == "true":
                payload["lostSessions"] = lost_sessions
            req.reply_json(200, payload)

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "test-token")
        self.assertEqual(client.runtime_info().get("lostSessions"), lost_sessions)
        self.assertEqual(client.runtime_info_for_engine("firefox").get("lostSessions"), lost_sessions)

    def test_context_neighbors_encodes_the_same_query_as_ask(self) -> None:
        def handler(req: _Handler) -> None:
            self.assertEqual(
                req.path,
                "/v1/context/neighbors?sessionId=sess&pageId=page&description=Continue",
            )
            req.reply_json(200, {"hit": False, "neighbors": None, "pageDerived": True})
        server = self._serve(handler)
        client = BrowserRuntimeClient(base_url=server.base_url, bearer_token="test-token")
        with self.assertRaises(RuntimeClientError):
            client.context_neighbors("sess", "page", "")
        self.assertFalse(client.context_neighbors("sess", "page", "Continue")["hit"])

    def test_events_yields_a_batch_and_raises_on_a_cursor_gap(self) -> None:
        calls = {"n": 0}

        def handler(req: _Handler) -> None:
            calls["n"] += 1
            if calls["n"] == 1:
                self.assertEqual(req.path, "/v1/events?after=0&limit=100")
                req.reply_json(200, {"events": [{"cursor": 1, "kind": "command", "payload": {}}], "latestAvailable": 1})
                return
            req.reply_json(
                409,
                {
                    "error": {"code": "invalidRequest"},
                    "gap": {"reason": "historyLost", "earliestAvailable": 1},
                },
            )

        server = self._serve(handler)
        client = BrowserRuntimeClient(base_url=server.base_url, bearer_token="test-token")
        iterator = client.events(0)
        self.assertEqual(next(iterator)["cursor"], 1)
        with self.assertRaises(RuntimeClientError) as raised:
            next(iterator)
        self.assertEqual(raised.exception.status, 409)
        self.assertEqual(raised.exception.event_gap["reason"], "historyLost")
        with self.assertRaises(RuntimeClientError):
            list(client.events(-1))

    def test_events_retry_when_the_peer_disconnects_before_headers(self) -> None:
        requests = []
        event = {"cursor": 4, "kind": "command", "payload": {}}

        def handler(req: _Handler) -> None:
            requests.append((req.path, req.headers["x-deadline"]))
            if len(requests) == 1:
                req.close_connection = True
                return
            req.reply_json(200, {"events": [event], "latestAvailable": 4})

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "test-token")
        iterator = client.events(3, max_transport_retries=1, retry_delay_ms=20)
        self.assertEqual(next(iterator), event)
        self.assertEqual([path for path, _ in requests], ["/v1/events?after=3&limit=100"] * 2)
        self.assertEqual(requests[0][1], requests[1][1])

    def test_events_retry_when_the_peer_disconnects_mid_body(self) -> None:
        for chunked in (False, True):
            with self.subTest(chunked=chunked):
                requests = []
                first = {"cursor": 4, "kind": "command", "payload": {}}
                second = {"cursor": 5, "kind": "command", "payload": {}}

                def handler(req: _Handler) -> None:
                    requests.append((req.path, req.headers["x-deadline"]))
                    if len(requests) == 1:
                        req.reply_json(200, {"events": [first], "latestAvailable": 4})
                    elif len(requests) == 2:
                        req.send_response(200)
                        req.send_header("Content-Type", "application/json")
                        if chunked:
                            req.send_header("Transfer-Encoding", "chunked")
                        else:
                            req.send_header("Content-Length", "128")
                        req.end_headers()
                        req.wfile.write(b"10\r\n" if chunked else b"")
                        req.wfile.write(b'{"events":')
                        req.close_connection = True
                    else:
                        req.reply_json(200, {"events": [second], "latestAvailable": 5})

                server = self._serve(handler)
                client = BrowserRuntimeClient(server.base_url, "test-token")
                iterator = client.events(3, max_transport_retries=1, retry_delay_ms=0)
                self.assertEqual(next(iterator), first)
                self.assertEqual(next(iterator), second)
                self.assertEqual(
                    [path for path, _ in requests],
                    ["/v1/events?after=3&limit=100"] + ["/v1/events?after=4&limit=100"] * 2,
                )
                self.assertEqual(len({deadline for _, deadline in requests}), 1)

    def test_events_stop_retrying_when_the_deadline_expires_during_backoff(self) -> None:
        class FailingOpener:
            attempts = 0

            def open(self, request, timeout):
                self.attempts += 1
                raise URLError(ConnectionRefusedError("connection refused"))

        for absolute in (False, True):
            with self.subTest(absolute=absolute):
                opener = FailingOpener()
                client = BrowserRuntimeClient("http://127.0.0.1", "test-token", opener=opener)
                options = RequestOptions(
                    deadline=(datetime.now(timezone.utc) + timedelta(milliseconds=150)).isoformat()
                ) if absolute else RequestOptions(timeout_ms=150)

                started = time.monotonic()
                with self.assertRaises(RuntimeClientError) as raised:
                    next(client.events(0, options, max_transport_retries=1, retry_delay_ms=1000))
                self.assertEqual(raised.exception.kind, "deadline")
                self.assertEqual(opener.attempts, 1)
                self.assertLess(time.monotonic() - started, 0.8)

    def test_events_preserve_structured_broker_errors(self) -> None:
        def handler(req: _Handler) -> None:
            req.reply_json(403, {"error": {
                "code": "missingCapability",
                "layer": "interface",
                "message": "Missing capability session:read",
                "correlationId": req.headers["x-correlation-id"],
                "commandId": None,
                "retryable": False,
                "retryAfterMs": None,
                "reconciliationRequired": False,
                "requiredCapability": "session:read",
            }})

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "test-token")
        with self.assertRaises(RuntimeClientError) as raised:
            next(client.events(0, RequestOptions(correlation_id="events-test")))
        error = raised.exception
        self.assertEqual(error.kind, "http")
        self.assertEqual(error.status, 403)
        self.assertEqual(error.code, "missingCapability")
        self.assertEqual(error.required_capability, "session:read")
        self.assertEqual(error.correlation_id, "events-test")

    def test_shared_reconciliation_fixtures(self) -> None:
        fixture_path = Path(__file__).resolve().parents[3] / "crates/bobby-browser-client/tests/fixtures/sdk-responses.json"
        fixtures = json.loads(fixture_path.read_text())
        def handler(req: _Handler) -> None:
            req.read_body()
            req.reply_json(409, fixtures["command"] if req.path == "/v1/commands" else fixtures["recovery"])
        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "token")
        self.assertEqual(client.submit_command({"schemaVersion": 1, "commandId": fixtures["command"]["commandId"]}), fixtures["command"])
        self.assertEqual(client.recover_workflow("00000000-0000-4000-8000-000000000002"), fixtures["recovery"])

    # ---- auth header contract ------------------------------------------

    def test_every_request_carries_the_documented_headers(self) -> None:
        seen = {}

        def handler(req: _Handler) -> None:
            req.read_body()
            seen["authorization"] = req.headers.get("Authorization")
            seen["interface_version"] = req.headers.get("x-interface-version")
            seen["correlation_id"] = req.headers.get("x-correlation-id")
            seen["deadline"] = req.headers.get("x-deadline")
            req.reply_json(200, {"version": "1.2.3", "capabilities": [], "active_sessions": 0, "queued_jobs": 0, "uptime_ms": 1})

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "top-secret-bearer")
        info = client.runtime_info()

        self.assertEqual(info["version"], "1.2.3")
        self.assertEqual(seen["authorization"], "Bearer top-secret-bearer")
        self.assertEqual(seen["interface_version"], "2026-08-19")
        self.assertTrue(seen["correlation_id"])
        self.assertTrue(seen["deadline"] and seen["deadline"].endswith("Z"))
        # Never a credential in the URL.
        self.assertNotIn("top-secret-bearer", server.base_url)

    def test_bearer_token_never_appears_in_repr(self) -> None:
        client = BrowserRuntimeClient("http://127.0.0.1:1", "super-secret")
        self.assertNotIn("super-secret", repr(client))

    # ---- idempotency-key passthrough -------------------------------------

    def test_workflow_run_posts_resume_fields(self) -> None:
        seen = {}

        def handler(req: _Handler) -> None:
            seen["path"] = req.path
            seen["body"] = json.loads(req.read_body() or b"{}")
            req.reply_json(200, {"status": "completed", "runId": "run-1"})

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "token")
        client.workflow_run(
            "00000000-0000-4000-8000-000000000001",
            "00000000-0000-4000-8000-000000000002",
            "contact",
            {"send": True},
            workflow_id="00000000-0000-4000-8000-000000000003",
            run_id="run-1",
            from_step="send",
        )

        self.assertEqual(seen["path"], "/v1/workflows/run")
        self.assertEqual(
            seen["body"],
            {
                "sessionId": "00000000-0000-4000-8000-000000000001",
                "pageId": "00000000-0000-4000-8000-000000000002",
                "workflow": "contact",
                "inputs": {"send": True},
                "workflowId": "00000000-0000-4000-8000-000000000003",
                "runId": "run-1",
                "from": "send",
            },
        )

    def test_idempotency_key_passthrough_on_mutating_post(self) -> None:
        seen = {}

        def handler(req: _Handler) -> None:
            body = json.loads(req.read_body() or b"{}")
            seen["idempotency_key"] = req.headers.get("idempotency-key")
            seen["profile"] = body.get("profile")
            req.reply_json(
                200,
                {
                    "id": "session-1",
                    "profile": body.get("profile"),
                    "proxy": None,
                    "page_ids": [],
                    "created_at": "2026-09-23T00:00:00.000Z",
                    "last_used_at": "2026-09-23T00:00:00.000Z",
                    "execution_policy": {
                        "javascriptEvaluation": False,
                        "visionAssist": False,
                        "fingerprint": False,
                        "humanize": False,
                    },
                },
            )

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "token")
        session = client.create_session(
            {"profile": "default", "proxy": None},
            RequestOptions(idempotency_key="create-session-1"),
        )

        self.assertEqual(session["id"], "session-1")
        self.assertEqual(seen["idempotency_key"], "create-session-1")
        self.assertEqual(seen["profile"], "default")

    def test_idempotency_key_absent_when_not_supplied(self) -> None:
        seen = {}

        def handler(req: _Handler) -> None:
            req.read_body()
            seen["idempotency_key"] = req.headers.get("idempotency-key")
            req.send_response(204)
            req.end_headers()

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "token")
        client.delete_session("11111111-1111-4111-8111-111111111111")

        self.assertIsNone(seen["idempotency_key"])

    # ---- principals ------------------------------------------------------

    def test_issue_principal_posts_the_request_and_revoke_deletes_it(self) -> None:
        principal_id = "00000000-0000-4000-8000-000000000011"
        request = {
            "principalId": principal_id,
            "capabilities": ["session:read", "page:read"],
            "expiresAt": "2030-01-01T00:00:00.000Z",
        }
        answer = {"bearer": "issued-secret-bearer-0123456789", **request}
        seen = []

        def handler(req: _Handler) -> None:
            body = req.read_body()
            seen.append(
                (req.command, req.path, req.headers.get("idempotency-key"), json.loads(body) if body else None)
            )
            if req.command == "POST":
                req.reply_json(201, answer)
                return
            req.send_response(204)
            req.end_headers()

        client = BrowserRuntimeClient(self._serve(handler).base_url, "token")
        issued = client.issue_principal(MappingProxyType(request), RequestOptions(idempotency_key="issue-1"))
        self.assertEqual(issued, answer)
        client.revoke_principal(principal_id)
        self.assertEqual(
            seen,
            [
                ("POST", "/v1/principals", "issue-1", request),
                ("DELETE", f"/v1/principals/{principal_id}", None, None),
            ],
        )

    def test_principal_calls_reject_invalid_input_before_dispatch(self) -> None:
        request = {
            "principalId": "00000000-0000-4000-8000-000000000011",
            "capabilities": ["session:read"],
            "expiresAt": "2030-01-01T00:00:00Z",
        }
        seen = []

        def handler(req: _Handler) -> None:
            req.read_body()
            seen.append(req.path)
            req.reply_json(201, {"bearer": "issued-secret-bearer-0123456789", **request})

        client = BrowserRuntimeClient(self._serve(handler).base_url, "token")
        for change in (
            {"principalId": "not-a-uuid"},
            {"capabilities": []},
            {"capabilities": [""]},
            {"capabilities": "session:read"},
            {"expiresAt": "tomorrow"},
        ):
            with self.subTest(change=change), self.assertRaises(RuntimeClientError) as caught:
                client.issue_principal({**request, **change})
            self.assertEqual(caught.exception.kind, "protocol")
        with self.assertRaises(RuntimeClientError) as caught:
            client.revoke_principal("not-a-uuid")
        self.assertEqual(caught.exception.kind, "protocol")
        self.assertEqual(seen, [])

    def test_malformed_issue_response_never_exposes_the_returned_bearer(self) -> None:
        bearer = "issued-secret-bearer-0123456789"
        request = {
            "principalId": "00000000-0000-4000-8000-000000000011",
            "capabilities": ["session:read"],
            "expiresAt": "2030-01-01T00:00:00Z",
        }
        answer = {"bearer": bearer, **request}
        for status, body in (
            (200, answer),
            (201, {**answer, "principalId": "00000000-0000-4000-8000-000000000005"}),
            (201, {**answer, "extra": True}),
        ):
            with self.subTest(status=status, body=body):
                def handler(req: _Handler, status=status, body=body) -> None:
                    req.read_body()
                    req.reply_json(status, body)

                client = BrowserRuntimeClient(self._serve(handler).base_url, "token")
                with self.assertRaises(RuntimeClientError) as caught:
                    client.issue_principal(request)
                self.assertEqual(caught.exception.kind, "protocol")
                self.assertNotIn(bearer, str(caught.exception))
                self.assertNotIn(bearer, repr(caught.exception))

    # ---- interface error reasons ------------------------------------------

    def test_interface_errors_carry_the_runtime_reason_without_the_bearer(self) -> None:
        def handler(req: _Handler) -> None:
            req.read_body()
            req.reply_json(
                422,
                {
                    "error": {
                        "code": "invalidRequest",
                        "layer": "interface",
                        "message": "command deadline must be live and no later than the request deadline (top-secret-bearer)",
                        "correlationId": "corr-1",
                        "commandId": None,
                        "retryable": False,
                        "retryAfterMs": None,
                        "reconciliationRequired": False,
                        "requiredCapability": None,
                    }
                },
            )

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "top-secret-bearer")
        with self.assertRaises(RuntimeClientError) as caught:
            client.create_session({"profile": "default", "proxy": None})
        text = str(caught.exception)
        self.assertIn("422 invalidRequest: command deadline must be live", text)
        self.assertNotIn("top-secret-bearer", text)
        self.assertNotIn("top-secret-bearer", repr(caught.exception))

    # ---- 429 retryAfterMs ------------------------------------------------

    def test_429_surfaces_retry_after_ms_from_interface_error(self) -> None:
        def handler(req: _Handler) -> None:
            req.read_body()
            req.reply_json(
                429,
                {
                    "error": {
                        "code": "resourceExhausted",
                        "layer": "interface",
                        "message": "too many requests",
                        "correlationId": "corr-1",
                        "commandId": None,
                        "retryable": True,
                        "retryAfterMs": 1500,
                        "reconciliationRequired": False,
                        "requiredCapability": None,
                    }
                },
            )

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "token")

        with self.assertRaises(RuntimeClientError) as caught:
            client.runtime_info()

        error = caught.exception
        self.assertEqual(error.kind, "http")
        self.assertEqual(error.status, 429)
        self.assertEqual(error.code, "resourceExhausted")
        self.assertEqual(error.retry_after_ms, 1500)
        self.assertTrue(error.retryable)

    # ---- 409 needsReconciliation on submit_command ------------------------

    def test_submit_command_409_needs_reconciliation_is_returned_not_raised(self) -> None:
        def handler(req: _Handler) -> None:
            req.read_body()
            req.reply_json(
                409,
                {
                    "status": "needsReconciliation",
                    "commandId": "cmd-1",
                    "error": {
                        "code": "verificationFailed",
                        "message": "page state diverged",
                        "layer": "page",
                        "retryable": False,
                    },
                    "evidence": [],
                },
            )

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "token")
        outcome = client.submit_command({"schemaVersion": 1, "commandId": "cmd-1"})

        self.assertEqual(outcome["status"], "needsReconciliation")
        self.assertEqual(outcome["commandId"], "cmd-1")

    def test_submit_command_mismatched_http_mapping_raises_protocol_error(self) -> None:
        def handler(req: _Handler) -> None:
            req.read_body()
            # needsReconciliation must map to 409; sending 200 is a protocol violation.
            req.reply_json(200, {"status": "needsReconciliation", "commandId": "cmd-2", "error": {}, "evidence": []})

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "token")

        with self.assertRaises(RuntimeClientError) as caught:
            client.submit_command({"schemaVersion": 1, "commandId": "cmd-2"})

        self.assertEqual(caught.exception.kind, "protocol")

    def test_submit_command_rejects_invalid_status_and_failed_error(self) -> None:
        responses = (
            (200, {"status": ["completed"]}),
            (500, {"status": "failed", "error": ["unexpected"]}),
            (500, {"status": "failed", "error": {"code": 1}}),
            (500, {"status": "failed"}),
        )
        pending = iter(responses)

        def handler(req: _Handler) -> None:
            req.read_body()
            req.reply_json(*next(pending))

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "token")
        for http_status, payload in responses:
            with self.subTest(payload=payload):
                with self.assertRaises(RuntimeClientError) as caught:
                    client.submit_command({"schemaVersion": 1, "commandId": "cmd-x"})
                self.assertEqual(caught.exception.kind, "protocol")
                self.assertEqual(caught.exception.status, http_status)

    def test_recover_workflow_rejects_unknown_status(self) -> None:
        decisions = ("unrecognized", ["resumed"])
        pending = iter(decisions)

        def handler(req: _Handler) -> None:
            req.reply_json(200, {"status": next(pending)})

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "token")
        for status in decisions:
            with self.subTest(status=status):
                with self.assertRaises(RuntimeClientError) as caught:
                    client.recover_workflow("00000000-0000-4000-8000-000000000002")
                self.assertEqual(caught.exception.kind, "protocol")
                self.assertEqual(caught.exception.status, 200)

    # ---- status discriminator preserved -----------------------------------

    def test_submit_command_status_discriminator_preserved(self) -> None:
        for status, http_status, extra in (
            ("completed", 200, {"evidence": []}),
            ("failed", 422, {"error": {"code": "invalidRequest", "message": "x", "layer": "interface", "retryable": False}}),
            ("failed", 500, {"error": {"code": "verificationFailed", "message": "x", "layer": "page", "retryable": False}}),
            ("policyDenied", 403, {"error": {"code": "policyDenied", "message": "x", "layer": "interface", "retryable": False}}),
            (
                "resourceExhausted",
                429,
                {
                    "error": {"code": "resourceExhausted", "message": "x", "layer": "interface", "retryable": True},
                    "retryAfterMs": 250,
                },
            ),
        ):
            with self.subTest(status=status):
                payload = {"status": status, "commandId": "cmd-x", **extra}

                def handler(req: _Handler, payload=payload, http_status=http_status) -> None:
                    req.read_body()
                    req.reply_json(http_status, payload)

                server = self._serve(handler)
                client = BrowserRuntimeClient(server.base_url, "token")
                outcome = client.submit_command({"schemaVersion": 1, "commandId": "cmd-x"})
                self.assertEqual(outcome["status"], status)

    # ---- read_session (no single-id GET on the wire) -----------------------

    def test_read_session_filters_the_list_endpoint_client_side(self) -> None:
        def handler(req: _Handler) -> None:
            req.read_body()
            req.reply_json(
                200,
                [
                    {"id": "s1", "profile": "default"},
                    {"id": "s2", "profile": "default"},
                ],
            )

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "token")

        self.assertEqual(client.read_session("s2")["id"], "s2")
        self.assertEqual(len(client.read_session()), 2)
        with self.assertRaises(RuntimeClientError):
            client.read_session("does-not-exist")

    # ---- artifact verification ---------------------------------------------

    def test_read_artifact_verifies_sha256_before_returning_bytes(self) -> None:
        data = b"artifact-bytes-for-testing"
        digest = hashlib.sha256(data).hexdigest()

        def handler(req: _Handler) -> None:
            req.read_body()
            req.send_response(200)
            req.send_header("Content-Type", "application/octet-stream")
            req.send_header("Content-Length", str(len(data)))
            req.end_headers()
            req.wfile.write(data)

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "token")
        reference = {
            "referenceId": "ref-1",
            "artifactId": "artifact-1",
            "sha256": digest,
            "bytes": len(data),
            "mediaType": "application/octet-stream",
        }

        self.assertEqual(client.read_artifact(reference), data)

    def test_read_artifact_rejects_a_digest_mismatch(self) -> None:
        data = b"tampered-or-wrong-bytes"

        def handler(req: _Handler) -> None:
            req.read_body()
            req.send_response(200)
            req.send_header("Content-Type", "application/octet-stream")
            req.send_header("Content-Length", str(len(data)))
            req.end_headers()
            req.wfile.write(data)

        server = self._serve(handler)
        client = BrowserRuntimeClient(server.base_url, "token")
        reference = {
            "referenceId": "ref-2",
            "artifactId": "artifact-2",
            "sha256": "0" * 64,
            "bytes": len(data),
            "mediaType": "application/octet-stream",
        }

        with self.assertRaises(RuntimeClientError) as caught:
            client.read_artifact(reference)
        self.assertEqual(caught.exception.kind, "protocol")


if __name__ == "__main__":
    unittest.main()

class DeadlineTests(unittest.TestCase):
    def test_relative_timeout_wins_over_later_absolute_deadline(self):
        from datetime import datetime, timedelta, timezone
        from bobby_browser.client import _deadline_header
        now = datetime.now(timezone.utc)
        header = _deadline_header(RequestOptions(timeout_ms=50, deadline=(now + timedelta(hours=1)).isoformat()), 30000)
        effective = datetime.fromisoformat(header.replace("Z", "+00:00"))
        self.assertLess((effective - now).total_seconds(), 0.1)

    def test_expired_deadline_never_dispatches(self):
        class Opener:
            def open(self, *args, **kwargs):
                raise AssertionError("expired request was dispatched")
        client = BrowserRuntimeClient("http://localhost", "token", opener=Opener())
        with self.assertRaises(RuntimeClientError) as result:
            client._request_raw("GET", "/v1/info", None, RequestOptions(deadline="2000-01-01T00:00:00Z"))
        self.assertEqual(result.exception.kind, "deadline")

    def test_trickling_success_and_error_bodies_share_one_deadline(self):
        import time
        for status in (200, 503):
            with self.subTest(status=status):
                def handler(req):
                    req.send_response(status)
                    req.send_header("Content-Type", "application/json")
                    req.send_header("Content-Length", "100")
                    req.end_headers()
                    try:
                        for _ in range(100):
                            req.wfile.write(b" ")
                            req.wfile.flush()
                            time.sleep(0.02)
                    except (BrokenPipeError, ConnectionResetError):
                        pass
                server = _FakeServer(handler)
                try:
                    client = BrowserRuntimeClient(server.base_url, "token")
                    started = time.monotonic()
                    with self.assertRaises(RuntimeClientError) as result:
                        client._request_raw("GET", "/v1/runtime", None, RequestOptions(timeout_ms=100))
                    self.assertEqual(result.exception.kind, "deadline")
                    self.assertLess(time.monotonic() - started, 0.6)
                finally:
                    server.close()

    def test_invalid_deadlines_and_timeouts_never_dispatch(self):
        class Opener:
            def open(self, *args, **kwargs):
                raise AssertionError("invalid request was dispatched")
        client = BrowserRuntimeClient("http://localhost", "token", opener=Opener())
        for options in (RequestOptions(timeout_ms=0), RequestOptions(timeout_ms=-1), RequestOptions(timeout_ms=True), RequestOptions(deadline="not-a-date"), RequestOptions(deadline="2030-01-01T00:00:00")):
            with self.subTest(options=options), self.assertRaises(RuntimeClientError):
                client._request_raw("GET", "/v1/runtime", None, options)

    def test_oversized_declared_json_is_rejected_before_decoding(self):
        def handler(req):
            req.send_response(200)
            req.send_header("Content-Type", "application/json")
            req.send_header("Content-Length", str(64 * 1024 * 1024 + 1))
            req.end_headers()
            # A lying peer must not evade the declared-size check by closing.
            req.wfile.write(b"[]")
        server = _FakeServer(handler)
        try:
            client = BrowserRuntimeClient(server.base_url, "token")
            with self.assertRaises(RuntimeClientError) as result:
                client.runtime_info()
            self.assertEqual(result.exception.kind, "protocol")
            self.assertEqual(result.exception.status, 200)
        finally:
            server.close()

    def test_artifact_size_outside_allocation_cap_never_dispatches(self):
        requests = []
        def handler(req):
            requests.append(req.path)
            req.send_response(200)
            req.send_header("Content-Type", "application/octet-stream")
            req.send_header("Content-Length", "0")
            req.end_headers()
        server = _FakeServer(handler)
        try:
            client = BrowserRuntimeClient(server.base_url, "token")
            reference = {"artifactId": "artifact-1", "bytes": 256 * 1024 * 1024 + 1,
                         "sha256": hashlib.sha256(b"").hexdigest(), "mediaType": "application/octet-stream"}
            with self.assertRaises(RuntimeClientError):
                client.read_artifact(reference)
            self.assertEqual(requests, [])
        finally:
            server.close()

    def test_configured_limit_counts_streamed_success_and_error_bytes(self):
        for status in (200, 503):
            with self.subTest(status=status):
                def handler(req):
                    req.send_response(status)
                    req.send_header("Content-Type", "application/json")
                    req.end_headers()
                    req.wfile.write(b"[] ")
                server = _FakeServer(handler)
                try:
                    client = BrowserRuntimeClient(server.base_url, "token", max_json_response_bytes=2)
                    with self.assertRaises(RuntimeClientError) as result:
                        client._request_raw("GET", "/v1/sessions", None, None)
                    self.assertEqual(result.exception.kind, "protocol")
                    self.assertEqual(result.exception.status, status)
                finally:
                    server.close()

    def test_exact_json_limit_allows_the_complete_body(self):
        def handler(req):
            req.send_response(200)
            req.send_header("Content-Type", "application/json")
            req.end_headers()
            req.wfile.write(b"[]")
        server = _FakeServer(handler)
        try:
            client = BrowserRuntimeClient(server.base_url, "token", max_json_response_bytes=2)
            self.assertEqual(client.read_session(), [])
        finally:
            server.close()

    def test_invalid_response_budgets_are_rejected(self):
        for maximum in (0, -1, True, 1.5, 256 * 1024 * 1024 + 1):
            with self.subTest(maximum=maximum), self.assertRaises(ValueError):
                BrowserRuntimeClient("http://localhost", "token", max_json_response_bytes=maximum)

    def test_json_budget_does_not_truncate_a_valid_artifact(self):
        data = b"artifact larger than the two-byte JSON quota"
        def handler(req):
            req.send_response(200)
            req.send_header("Content-Type", "application/octet-stream")
            req.send_header("Content-Length", str(len(data)))
            req.end_headers()
            req.wfile.write(data)
        server = _FakeServer(handler)
        try:
            client = BrowserRuntimeClient(server.base_url, "token", max_json_response_bytes=2)
            reference = {"artifactId": "artifact-1", "bytes": len(data),
                         "sha256": hashlib.sha256(data).hexdigest(), "mediaType": "application/octet-stream"}
            self.assertEqual(client.read_artifact(reference), data)
        finally:
            server.close()
