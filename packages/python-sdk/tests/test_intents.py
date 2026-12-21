"""Intent envelope builders match the TypeScript wire shape."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from bobby_browser.intents import follow_runtime_command, locate_envelope  # noqa: E402


class IntentEnvelopeTests(unittest.TestCase):
    def test_follow_target_wait(self) -> None:
        wait = {"timeoutMs": 8000, "condition": {"kind": "networkQuiet", "idleMs": 200, "maxInFlight": 0}}
        self.assertNotIn("targetWaitMs", follow_runtime_command("Next", wait)["input"]["input"])
        for ms in (0, 5000):
            body = follow_runtime_command("Next", wait, target_wait_ms=ms)["input"]["input"]
            self.assertEqual(body["targetWaitMs"], ms)
            self.assertEqual(body["expectedDestination"], wait)
        for invalid in (-1, True, 0.5, 5001):
            with self.assertRaises(ValueError):
                follow_runtime_command("Next", wait, target_wait_ms=invalid)
        with self.assertRaises(ValueError):
            follow_runtime_command("Next", wait, boundary=True, target_wait_ms=0)

    def test_locate_envelope_uses_the_intent_command_shape(self) -> None:
        envelope = locate_envelope(
            {
                "commandId": "c",
                "workflowId": "w",
                "attemptId": "a",
                "sessionId": "s",
                "deadline": "2026-11-23T00:00:00Z",
            },
            "the submit button",
        )
        self.assertEqual(envelope["schemaVersion"], 2)
        self.assertEqual(envelope["command"]["kind"], "intent")
        self.assertEqual(envelope["command"]["input"]["kind"], "locate")
        self.assertEqual(envelope["command"]["input"]["input"]["purpose"], "the submit button")
        self.assertFalse(envelope["command"]["input"]["input"]["hints"]["allowBestMatch"])

    def test_locate_envelope_rejects_an_empty_purpose(self) -> None:
        with self.assertRaises(ValueError):
            locate_envelope(
                {"commandId": "c", "workflowId": "w", "attemptId": "a", "sessionId": "s", "deadline": "2026-11-23T00:00:00Z"},
                "",
            )


if __name__ == "__main__":
    unittest.main()
