"""Exercise review through the normal split and site training entry points."""

import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from mlx_finetune import MLXFineTuneConfig, build_v1_completion, prepare_training

PROFILE, SITE = "a" * 64, "b" * 64


def sha(data):
    return hashlib.sha256(data).hexdigest()


def write(path, rows):
    path.write_bytes(b"".join(json.dumps(row).encode() + b"\n" for row in rows))


def decision(day, names, selected=True):
    row = dict(
        corpusSchema="selector/1", privacyVersion=1, profileId=PROFILE, siteId=SITE,
        runId=sha(str(day).encode()), timestamp=f"2026-01-{day:02}T12:00:00.000Z",
        journey="production", step="follow", intentKind="follow", stuck="targetMissing",
        purpose="Continue", contextCandidates=[dict(role="button", name=n) for n in names],
        success=selected, outcomeStage="visionFallback" if selected else "visionRejectionFloor",
        modelResponse=dict(confidence=0.95, action={"kind": "abstain"}),
    )
    if selected:
        row["targetIndex"] = 1
        row["modelResponse"]["action"] = dict(kind="clickCandidate", index=1)
    return row


class ReviewTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.capture = self.root / "capture.jsonl"
        self.receipts = self.root / "receipts.jsonl"
        self.output = self.root / "reviewed.jsonl"
        self.args = ["--input", self.capture, "--profile-id", PROFILE, "--site-id", SITE]
        self.join = [*self.args, "--receipts", self.receipts, "--output", self.output]
        self.rows = [
            decision(1, ["Cancel", "Continue"]), decision(2, ["Back", "Save"], False),
            decision(3, ["Help", "Continue"]), decision(4, ["Cancel", "Continue"]),
            decision(5, ["Next", "Save"], False),
        ]

    def command(self, *args, script="review_corpus.py", fails=False):
        result = subprocess.run([sys.executable, HERE / script, *args], text=True,
                                capture_output=True)
        self.assertEqual(result.returncode, 2 if fails else 0, result.stderr)
        for private in ("Traceback", "Continue", "private-value", PROFILE, SITE):
            self.assertNotIn(private, result.stderr + result.stdout)
        if not fails and script == "review_corpus.py":
            return json.loads(result.stdout)

    def outcomes(self):
        write(self.capture, self.rows)
        raw = self.capture.read_bytes()
        evidence = []
        for i, record in enumerate(raw.splitlines(keepends=True)[:4]):
            outcome = dict(
                captureSha256=sha(raw), line=i + 1, runId=self.rows[i]["runId"],
                recordSha256=sha(record), evidenceSha256=sha(f"arrival-{i}".encode()),
                journey="unseen" if i == 2 else "primary",
            )
            if i == 1:
                outcome.update(labelEvidence="confirmedAbsent", windowInspected=True, matchingControls=0)
            else:
                outcome.update(labelEvidence="verifiedTarget", targetIndex=1, role="button",
                               name="Continue", destinationCount=1)
            evidence.append(outcome)
        return evidence

    def test_frozen_capture_to_site_partitions(self):
        outcomes = self.outcomes()
        raw = self.capture.read_bytes()
        index = self.command(*self.args)
        self.assertEqual(index["captureSha256"], sha(raw))
        self.assertEqual(index["decisions"], [
            dict(line=i+1, recordSha256=sha(line), runId=self.rows[i]["runId"])
            for i, line in enumerate(raw.splitlines(keepends=True))
        ])
        write(self.receipts, reversed(outcomes))
        report = self.command(*self.join)
        self.assertEqual(report, dict(captureSha256=sha(raw), records=5,
            receiptsSha256=sha(self.receipts.read_bytes()), reviewedSha256=sha(self.output.read_bytes()),
            verifiedTarget=3, confirmedAbsent=1, unresolved=1, tasks=3, runs=4))
        self.assertEqual(self.output.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.capture.read_bytes(), raw)
        self.assertNotIn(b"evidenceSha256", self.output.read_bytes())
        self.command("--input", self.output, "--later-since", "2026-01-04T00:00:00Z",
                     "--out-dir", self.root, script="oos_split.py")
        self.command("--input", self.root / "later_train.jsonl", "--holdout", "unseen",
                     "--out-dir", self.root, script="oos_split.py")
        for suite, i in (("later", 3), ("oos", 2)):
            held = json.loads((self.root / f"{suite}_test.jsonl").read_text())
            self.assertEqual(held["run_id"], self.rows[i]["runId"])
        train, valid, _ = prepare_training(MLXFineTuneConfig(
            schema="v1", profile_id=PROFILE, site_id=SITE, snapshot=self.root,
            input_path=self.root / "oos_train.jsonl"))
        self.assertCountEqual([build_v1_completion(r) for r in train + valid], ["1", "-1"])
        reviewed = self.output.read_bytes()
        self.command(*self.join, fails=True)
        self.assertEqual(self.output.read_bytes(), reviewed)

    def test_receipts_cannot_guess_a_target_or_reuse_an_outcome(self):
        outcomes = self.outcomes()
        for i, changes in [
            (3, dict(captureSha256="0"*64)), (0, dict(recordSha256="1"*64)),
            (2, dict(runId=self.rows[0]["runId"])), (3, dict(line=1)), (3, dict(line=7)),
            (0, dict(evidenceSha256=outcomes[1]["evidenceSha256"])), (0, dict(line=True)),
            (0, dict(name="Cancel")), (0, dict(targetIndex=True)), (0, dict(destinationCount=2)),
            (0, dict(destinationCount=True)), (0, dict(note="private-value")),
            (1, dict(windowInspected=False)), (1, dict(matchingControls=False)),
            (1, dict(targetIndex=None)), (1, dict(labelEvidence="unknown")),
        ]:
            with self.subTest(i=i, fields=list(changes)):
                changed = outcomes.copy()
                changed[i] = dict(changed[i], **changes)
                write(self.receipts, changed)
                self.command(*self.join, fails=True)
                self.assertFalse(self.output.exists())

    def test_even_fresh_digests_cannot_authorize_bad_capture(self):
        for i, change in [
            (4, dict(siteId="0"*64)), (3, dict(profileId="1"*64)), (0, dict(success=1)),
            (0, dict(targetIndex=True)), (0, dict(privacyVersion=True)),
            (0, dict(purpose="private-value")), (0, dict(labelEvidence="verifiedTarget")),
            (0, dict(outcomeStage="visionVerifyFailed")),
            (1, dict(outcomeStage="visionVerifyFailed")),
            (1, dict(outcomeStage="visionPointAmbiguous")), (1, dict(targetIndex=None)),
            (1, dict(contextCandidates=self.rows[0]["contextCandidates"])),
            (2, dict(contextCandidates=[dict(role="button", name="Continue")]*2)),
            (2, dict(modelResponse=dict(confidence=0.9, action=dict(kind="clickCandidate", index=0)))),
            (3, dict(contextCandidates=[dict(role="button", name="[redacted]"),
                                       dict(role="button", name="Continue")])),
        ]:
            with self.subTest(i=i, fields=list(change)):
                original = self.rows[i]
                self.rows[i] = dict(original, **change)
                write(self.receipts, self.outcomes())
                self.command(*self.join, fails=True)
                self.assertFalse(self.output.exists())
                self.rows[i] = original

    def test_mutated_or_incomplete_source_cannot_publish(self):
        write(self.receipts, self.outcomes())
        raw = self.capture.read_bytes()
        for suffix in (raw.splitlines(keepends=True)[-1], b"{", b" " * 65536 + b"\n"):
            self.capture.write_bytes(raw + suffix)
            self.command(*self.join, fails=True)
            self.assertFalse(self.output.exists())
        self.capture.write_bytes(raw)
        self.receipts.write_bytes(b'{"line":1,' + self.receipts.read_bytes()[1:])
        self.command(*self.join, fails=True)
        self.assertFalse(self.output.exists())


if __name__ == "__main__":
    unittest.main()
