import json
import pathlib
import subprocess
import sys
import tempfile
import unittest


SCRIPT = pathlib.Path(__file__).with_name("oos_split.py")
sys.path.insert(0, str(SCRIPT.parent))

from corpus_split import grouped_split, inventory, split_manifest


def example(day, control):
    return {
        "journey": f"visit-{day}",
        "context_candidates": [{"role": "button", "name": control}],
        "context_url": f"http://127.0.0.1:{8000 + day}/",
        "image_b64": f"image-{day}",
        "target_index": 0,
        "purpose": "Select " + control,
        "intent_kind": "locate",
        "label_evidence": "verifiedTarget",
        "success": True,
        "privacy_version": 1,
        "profile_id": "profile",
        "site_id": "site",
        "run_id": f"run-{day}",
        "timestamp": f"2026-01-{day:02d}T00:00:00Z",
    }


class OutOfSampleSplitTests(unittest.TestCase):
    def test_reordered_controls_share_a_partition_but_keep_their_indices(self):
        first, second = example(1, "Next"), example(2, "Next")
        first["context_candidates"].append({"role": "link", "name": "Back"})
        second.update(target_index=1, context_candidates=[
            {"role": "link", "name": "  BACK "}, {"role": "button", "name": "Next"},
        ])
        for goal in ("unseen-layout", "validation"):
            with self.assertRaisesRegex(ValueError, "reordered"):
                split_manifest([first], [second], goal)
        later = split_manifest([first], [second], "later-visit")
        self.assertEqual(later["overlap"]["layouts"], 0)
        bridge = example(2, "Skip")
        rows = [first, second, bridge]
        with self.assertRaisesRegex(ValueError, "independent"):
            grouped_split(rows, 0.5, 42, "v1")
        extra = example(3, "Next")
        extra["context_candidates"] = [*first["context_candidates"], first["context_candidates"][1]]
        self.assertNotEqual(inventory(first), inventory(extra))
        train, valid, _ = grouped_split([*rows, extra], 0.5, 42, "v1")
        joined = next(side for side in (train, valid) if len(side) == 3)
        self.assertEqual([row["target_index"] for row in joined], [0, 1, 0])
        self.assertEqual([row["purpose"] for row in joined], ["Select Next", "Select Next", "Select Skip"])

    def test_disjoint_journeys_are_not_enough(self):
        first, later = example(1, "Next"), example(2, "Next")
        with self.assertRaisesRegex(ValueError, "shared layout"):
            split_manifest([first], [later], "unseen-layout")
        manifest = split_manifest([first], [later], "later-visit")
        self.assertEqual(manifest["overlap"], {"rows": 0, "runs": 0, "layouts": 1, "tasks": 1})
        with self.assertRaisesRegex(ValueError, "after"):
            split_manifest([later], [first], "later-visit")
        with self.assertRaisesRegex(ValueError, "profile"):
            split_manifest([first], [dict(later, profile_id="other")], "later-visit")

    def test_group_before_deduplication_keeps_run_bridges(self):
        rows = [example(1, "Next"), example(2, "Next"), example(2, "Save")]
        with self.assertRaisesRegex(ValueError, "independent"):
            grouped_split(rows, 0.9, 42, "v1")
        rows.append(example(3, "Choose"))
        train, valid, manifest = grouped_split(rows, 0.9, 42, "v1")
        self.assertEqual(len(train) + len(valid), 3)
        self.assertEqual(manifest["groups"], 2)
        self.assertFalse(any(manifest["overlap"].values()))
        self.assertEqual((train, valid, manifest), grouped_split(rows, 0.9, 42, "v1"))

    def test_write_private_unseen_and_later_manifests(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            corpus = root / "corpus.jsonl"
            rows = [example(1, "Search"), example(2, "Save")]
            rows[1]["contextCandidates"] = rows[1].pop("context_candidates")
            corpus.write_text("".join(json.dumps(row) + "\n" for row in rows))
            output = root / "nested" / "split"
            for prefix, args in [("oos", ["--holdout", "visit-2"]),
                                 ("later", ["--later-since", rows[1]["timestamp"]])]:
                run = subprocess.run(
                    [sys.executable, str(SCRIPT), "--input", str(corpus), *args, "--out-dir", str(output)],
                    capture_output=True, text=True,
                )
                self.assertEqual(run.returncode, 0, run.stderr)
                manifest = output / f"{prefix}_manifest.json"
                self.assertEqual(manifest.stat().st_mode & 0o777, 0o600)
                self.assertEqual(json.loads(manifest.read_text())["test"]["unique_controls"], 1)
                for name, row in zip(("train", "test"), rows):
                    actual = json.loads((output / f"{prefix}_{name}.jsonl").read_text())
                    self.assertEqual(actual["run_id"], row["run_id"])


if __name__ == "__main__":
    unittest.main()
