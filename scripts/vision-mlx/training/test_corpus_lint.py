import json
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).parent))

from corpus_lint import lint, summarize


def record(**overrides):
    base = {
        "purpose": "Run the customer search",
        "intent_kind": "locate",
        "stuck": "targetMissing",
        "context_url": "http://127.0.0.1/",
        "context_candidates": [
            {"role": "button", "name": "Search"},
            {"role": "link", "name": "Cancel"},
        ],
        "target_index": 0,
        "model_response": {"confidence": 1.0, "action": {"kind": "click"}},
        "success": True,
        "label_evidence": "verifiedTarget",
        "journey": "unit",
        "step": "s",
        "privacy_version": 1,
    }
    base.update(overrides)
    return base


def negative(purpose, **overrides):
    base = {
        "purpose": purpose,
        "target_index": None,
        "success": False,
        "label_evidence": "confirmedAbsent",
    }
    base.update(overrides)
    return record(**base)


class CorpusLintTests(unittest.TestCase):
    def test_reordered_controls_alone_cannot_establish_diversity(self):
        scope = dict(site_id="site", profile_id="profile", timestamp="2026-01-01T00:00:00Z")
        first = record(run_id="first", **scope)
        second = negative("Other action", run_id="second",
                          context_candidates=first["context_candidates"][::-1], **scope)
        lines = [json.dumps(row).encode() for row in (first, second)]
        report = summarize(lines, lines[1:])
        self.assertEqual(report["eligible"]["layouts"], 2)
        self.assertEqual(report["eligible"]["inventories"], 1)
        self.assertTrue(report["insufficient_evidence"])
        overlap = summarize(lines[:1], lines[1:])["eligible_overlap"]
        self.assertEqual((overlap["layouts"], overlap["inventories"]), (0, 1))

    def test_aggregate_summary_deduplicates_aliases_without_exposing_source_fields(self):
        row = record(site_id="secret-site", run_id="run", profile_id="test", timestamp="2026-01-01T00:00:00Z")
        replay = row.copy()
        replay["contextCandidates"] = replay.pop("context_candidates")
        replay["targetIndex"] = replay.pop("target_index")
        replay["labelEvidence"] = replay.pop("label_evidence")
        unsafe = dict(row)
        del unsafe["privacy_version"]
        lines = [json.dumps(r).encode() for r in (row, replay, unsafe)]
        result = summarize(lines, lines[:1])
        self.assertEqual(result["records"], 3)
        self.assertEqual(result["usable_examples"], 1)
        self.assertEqual(result["excluded_records"], 1)
        self.assertEqual(result["eligible_overlap"]["tasks"], 1)
        self.assertEqual(result["flags"]["missing_privacy_version"], 1)
        self.assertTrue(result["insufficient_evidence"])
        for value in ("Search", "customer", "127.0.0.1", "secret-site", "Cancel"):
            self.assertNotIn(value, json.dumps(result))

    def test_clean_corpus_passes(self):
        rows = [record(step=f"s{i}") for i in range(4)] + [negative("the widget in the corner")]
        errors, _ = lint(rows)
        self.assertEqual(errors, [])

    def test_landmark_role_in_window_is_an_error(self):
        rows = [
            record(
                context_candidates=[
                    {"role": "main", "name": "Name Continue Resume"},
                    {"role": "button", "name": "Continue"},
                ],
                target_index=1,
            ),
            negative("vague"),
        ]
        errors, _ = lint(rows)
        self.assertTrue(any("non-actionable role 'main'" in e for e in errors))

    def test_empty_window_is_an_error(self):
        rows = [record(context_candidates=[], target_index=None, success=False)]
        errors, _ = lint(rows)
        self.assertTrue(any("empty candidate window" in e for e in errors))

    def test_out_of_range_target_is_an_error(self):
        rows = [record(target_index=5), negative("vague")]
        errors, _ = lint(rows)
        self.assertTrue(any("out of range" in e for e in errors))

    def test_negative_without_success_false_is_an_error(self):
        rows = [record(), negative("vague", success=True)]
        errors, _ = lint(rows)
        self.assertTrue(any("success is not False" in e for e in errors))

    def test_starved_negative_class_is_an_error(self):
        rows = [record(step=f"s{i}") for i in range(45)] + [negative("vague")]
        errors, _ = lint(rows)
        self.assertTrue(any("outside the healthy band" in e for e in errors))

    def test_smoke_corpus_can_skip_the_balance_band_explicitly(self):
        rows = [record(step=f"s{i}") for i in range(12)] + [negative("vague")]
        errors, _ = lint(rows, check_balance=False)
        self.assertEqual(errors, [])

    def test_no_negatives_is_an_error(self):
        rows = [record(step=f"s{i}") for i in range(10)]
        errors, _ = lint(rows)
        self.assertTrue(any("no abstain-labeled negatives" in e for e in errors))

    def test_repeated_negative_same_window_warns_not_errors(self):
        rows = [record(step=f"s{i}") for i in range(8)] + [
            negative("the widget in the corner"),
            negative("the widget in the corner"),
        ]
        errors, warnings = lint(rows)
        self.assertEqual(errors, [])
        self.assertTrue(any("identical window" in w for w in warnings))

    def test_unknown_intent_kind_is_an_error(self):
        errors, _ = lint([record(intent_kind="hover"), negative("vague")])
        self.assertTrue(any("unknown intent_kind" in e for e in errors))

    def test_missing_required_field_is_an_error(self):
        row = record()
        del row["model_response"]
        errors, _ = lint([row, negative("vague")])
        self.assertTrue(any("missing required field" in e for e in errors))

    def test_absent_target_index_reads_as_abstain_not_missing(self):
        # The engine omits target_index entirely on abstentions
        # (skip_serializing_if Option::is_none); absence must not lint as a
        # missing required field.
        row = negative("the widget in the corner")
        del row["target_index"]
        errors, _ = lint([record(), row])
        self.assertFalse(any("missing required field" in e for e in errors))

    def test_out_of_band_ratio_with_healthy_negative_mass_warns_not_errors(self):
        # 800 positives to 60 negatives is 13.3:1 — past the 8:1 band, but the
        # abstain class is not starved at that absolute mass, so the breach
        # relaxes to a warning.
        rows = [record(step=f"s{i}") for i in range(800)] + [
            negative(f"vague {i}") for i in range(60)
        ]
        errors, warnings = lint(rows)
        self.assertEqual(errors, [])
        self.assertTrue(any("abstain region may thin" in w for w in warnings))

    def test_out_of_band_ratio_below_negative_mass_is_still_an_error(self):
        rows = [record(step=f"s{i}") for i in range(45)] + [negative("vague")]
        errors, _ = lint(rows)
        self.assertTrue(any("outside the healthy band" in e for e in errors))

    def test_rejects_records_without_privacy_boundary(self):
        unsafe = record()
        del unsafe["privacy_version"]
        errors, _ = lint([unsafe, negative("vague")], check_balance=False)
        self.assertTrue(any("privacy_version" in e for e in errors))

    def test_rejects_payload_bearing_actions_and_unsafe_urls(self):
        unsafe = record(
            context_url="https://user:pass@example.com/form?token=secret#value",
            model_response={
                "confidence": 1.0,
                "action": {"kind": "typeText", "text": "secret"},
            },
        )
        errors, _ = lint([unsafe, negative("vague")], check_balance=False)
        self.assertTrue(any("unsafe context_url" in e for e in errors))
        self.assertTrue(any("payload-bearing action" in e for e in errors))

        path_secret = record(context_url="https://example.com/reset/abc123")
        errors, _ = lint([path_secret, negative("vague")], check_balance=False)
        self.assertTrue(any("unsafe context_url path segment" in e for e in errors))


if __name__ == "__main__":
    unittest.main()
