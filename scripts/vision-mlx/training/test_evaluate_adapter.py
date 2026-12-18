import json
import pathlib
import sys
import tempfile
import types
from unittest.mock import patch
import unittest


sys.path.insert(0, str(pathlib.Path(__file__).parent))

from evaluate_adapter import (
    calibration_metrics,
    element_accuracy,
    generate_predictions,
    parse_prediction,
    parse_v1_response,
    v1_metrics,
)
from mlx_finetune import build_completion, build_prompt, load_examples, supervised_examples


class MixedActionEvaluationTests(unittest.TestCase):
    def test_generate_predictions_skips_diagnostics_before_prompt_and_completion(self):
        diagnostic = {"success": False, "targetIndex": 1, "modelResponse": {"action": {"kind": "typeIntoCandidate", "index": 1}}}
        successful = {
            "success": True, "privacyVersion": 1, "labelEvidence": "verifiedTarget",
            "purpose": "Choose B",
            "intentKind": "locate",
            "stuck": "targetAmbiguous",
            "targetIndex": 1,
            "contextCandidates": [
                {"role": "button", "name": "A"},
                {"role": "button", "name": "B"},
            ],
            "modelResponse": {"confidence": 0.9, "action": {"kind": "clickCandidate", "index": 1}},
        }
        fake_generate_module = types.ModuleType("mlx_lm.generate")
        fake_generate_module.generate = lambda *args, **kwargs: '{"confidence":0.9,"action":{"kind":"clickCandidate","index":1}}'
        fake_package = types.ModuleType("mlx_lm")
        tokenizer = types.SimpleNamespace(apply_chat_template=lambda *args, **kwargs: "prompt")
        with patch.dict(sys.modules, {"mlx_lm": fake_package, "mlx_lm.generate": fake_generate_module}):
            predictions = generate_predictions(object(), tokenizer, [diagnostic, successful], 8, "candidate")
        self.assertEqual(len(predictions), 1)
        self.assertEqual(predictions[0]["example_idx"], 0)
        self.assertIn("clickCandidate", predictions[0]["target"])

    def test_failed_candidate_records_are_not_supervised(self):
        for stage in ("visionRejectionFloor", "visionActFailed"):
            record = {"privacyVersion": 1, "success": False, "outcomeStage": stage, "targetIndex": 1, "modelResponse": {"confidence": 0.1, "action": {"kind": "typeIntoCandidate", "index": 1}}}
            with self.assertRaisesRegex(ValueError, "not supervised"):
                build_completion(record, schema="candidate")
            with tempfile.NamedTemporaryFile("w+", suffix=".jsonl") as corpus:
                corpus.write(json.dumps(record) + "\n")
                corpus.flush()
                self.assertEqual(load_examples(corpus.name), [])

    def test_only_independent_labels_produce_v1_completions(self):
        row = {
            "privacyVersion": 1, "purpose": "Select Save", "intentKind": "locate",
            "contextCandidates": [{"role": "button", "name": "Save"}],
        }
        verified = dict(row, labelEvidence="verifiedTarget", success=True, targetIndex=0)
        absent = dict(row, labelEvidence="confirmedAbsent", success=False, purpose="Select Cancel")
        excluded = [
            dict(row, success=False, outcomeStage="visionActFailed"),
            dict(row, success=None),
            dict(row, success=True),
            dict(row, success=True, targetIndex=0),
            dict(row, success=False, outcomeStage="visionRejectionFloor"),
            dict(verified, targetIndex=True),
            dict(verified, targetIndex=1),
            dict(verified, contextCandidates=row["contextCandidates"] * 2),
            dict(verified, intentKind="extract"),
            dict(verified, contextCandidates=row["contextCandidates"] * 6),
            dict(absent, targetIndex=0),
            dict(absent, outcomeStage="scriptedAmbiguous"),
        ]
        for example in excluded:
            with self.subTest(example=example), self.assertRaises(ValueError):
                build_completion(example, "v1")
        reasons = {}
        rows = supervised_examples([*excluded, verified, absent], "v1", reasons)
        self.assertEqual([build_completion(e, "v1") for e in rows], ["0", "-1"])
        self.assertEqual(sum(reasons.values()), len(excluded))
        self.assertEqual(reasons["ambiguous"], 2)

    def test_structural_labels_require_visible_controls_purpose_and_independent_evidence(self):
        row = {
            "corpusSchema": "selector/1", "privacyVersion": 1,
            "purpose": "Click Continue", "intentKind": "locate", "success": True, "targetIndex": 0,
            "contextCandidates": [{"role": "button", "name": "Continue"}],
        }
        good = dict(row, labelEvidence="verifiedTarget")
        excluded = [
            row, dict(row, labelEvidence="unknown"),
            dict(good, purpose="Click [redacted]"),
            dict(good, contextCandidates=[{"role": "button", "name": "[redacted]"}]),
        ]
        self.assertEqual(supervised_examples(excluded, "v1"), [])
        self.assertEqual(build_completion(good, "v1"), "0")
        for example in excluded:
            with self.assertRaises(ValueError):
                build_completion(example, "v1")

    def test_v1_keeps_confirmed_negatives_as_supervised(self):
        negative = {
            "privacyVersion": 1,
            "success": False,
            "labelEvidence": "confirmedAbsent",
            "purpose": "the button that moves forward",
            "intentKind": "locate",
            "contextCandidates": [{"role": "button", "name": "Cancel"}],
            "targetIndex": None,
            "modelResponse": {"confidence": 0.5, "action": {"kind": "click"}},
        }
        self.assertEqual(build_completion(negative, schema="v1"), "-1")
        with tempfile.NamedTemporaryFile("w+", suffix=".jsonl") as corpus:
            corpus.write(json.dumps(negative) + "\n")
            corpus.flush()
            self.assertEqual(len(load_examples(corpus.name, "v1")), 1)
            # Other schemas have no abstain target: still excluded.
            self.assertEqual(load_examples(corpus.name), [])
            self.assertEqual(load_examples(corpus.name, "candidate"), [])

    def test_v1_failed_record_with_a_target_stays_a_diagnostic(self):
        record = {"privacyVersion": 1, "success": False, "targetIndex": 1, "modelResponse": {"action": {"kind": "clickCandidate", "index": 1}}}
        with self.assertRaisesRegex(ValueError, "not supervised"):
            build_completion(record, schema="v1")
        with tempfile.NamedTemporaryFile("w+", suffix=".jsonl") as corpus:
            corpus.write(json.dumps(record) + "\n")
            corpus.flush()
            self.assertEqual(load_examples(corpus.name, "v1"), [])

    def test_unlabeled_proxy_capture_is_not_supervised(self):
        record = {
            "privacyVersion": 1,
            "purpose": "Select Save",
            "intentKind": "locate",
            "stuck": "targetMissing",
            "context": {
                "url": "https://example.com/settings",
                "candidates": [{"role": "button", "name": "Save"}],
            },
            "modelResponse": {
                "confidence": 0.9,
                "action": {"kind": "clickCandidate", "index": 0},
            },
            "success": None,
        }
        with tempfile.NamedTemporaryFile("w+", suffix=".jsonl") as corpus:
            corpus.write(json.dumps(record) + "\n")
            corpus.flush()
            self.assertEqual(load_examples(corpus.name), [])

    def test_training_rejects_records_outside_the_privacy_boundary(self):
        record = {
            "purpose": "Enter maya@atlas.example in the email field",
            "privacyVersion": 1,
            "modelResponse": {"action": {"kind": "typeIntoCandidate", "index": 0}},
        }
        with tempfile.NamedTemporaryFile("w+", suffix=".jsonl") as corpus:
            corpus.write(json.dumps(record) + "\n")
            corpus.flush()
            with self.assertRaisesRegex(ValueError, "sensitive value"):
                load_examples(corpus.name, "candidate")


    def test_candidate_typing_scores_the_selected_target_without_content(self):
        predictions = [
            {"prediction": {"action": {"kind": "typeIntoCandidate", "index": 1}}}
        ]
        examples = [
            {
                "target_index": 1,
                "context_candidates": [{}, {}],
                "model_response": {
                    "action": {"kind": "typeText", "text": "runtime secret"}
                },
            }
        ]

        result = element_accuracy(predictions, examples)

        self.assertEqual(result["correct"], 1)
        self.assertEqual(result["content_scored"], 0)
        self.assertEqual(result["content_correct"], 0)

    def test_candidate_completion_omits_runtime_owned_text(self):
        completion = json.loads(
            build_completion(
                {
                    "target_index": 1,
                    "model_response": {
                        "confidence": 0.9,
                        "action": {"kind": "typeText", "text": "runtime secret"},
                    },
                },
                schema="candidate",
            )
        )

        self.assertEqual(
            completion["action"], {"kind": "typeIntoCandidate", "index": 1}
        )
        self.assertNotIn("runtime secret", json.dumps(completion))

    def test_candidate_schema_is_default_for_private_corpus(self):
        record = {
            "privacyVersion": 1,
            "targetIndex": 1,
            "modelResponse": {
                "confidence": 0.9,
                "action": {"kind": "typeIntoCandidate", "index": 1},
            },
        }

        completion = json.loads(build_completion(record))

        self.assertEqual(
            completion["action"], {"kind": "typeIntoCandidate", "index": 1}
        )

    def test_coordinate_schema_rejects_candidate_only_corpus(self):
        record = {
            "privacyVersion": 1,
            "targetIndex": 0,
            "modelResponse": {
                "confidence": 0.9,
                "action": {"kind": "clickCandidate", "index": 0},
            },
        }

        with self.assertRaisesRegex(ValueError, "candidate-only corpus"):
            build_completion(record, schema="coords")

    def test_production_camel_case_record_flows_to_completion_and_evaluator(self):
        record = {
            "purpose": "Fill email",
            "intent_kind": "fill",
            "stuck": "targetAmbiguous",
            "targetIndex": 1,
            "contextCandidates": [
                {"role": "textbox", "name": "First"},
                {"role": "textbox", "name": "Email"},
            ],
            "modelResponse": {"confidence": 0.9, "action": {"kind": "typeIntoCandidate", "index": 1}},
        }
        completion = json.loads(build_completion(record, schema="candidate"))
        prompt = build_prompt(record, schema="candidate")
        result = element_accuracy([{"prediction": completion}], [record])
        self.assertIn("candidates", prompt)
        self.assertEqual(completion["action"], {"kind": "typeIntoCandidate", "index": 1})
        self.assertEqual(result["correct"], 1)

    def test_production_camel_case_record_scores_calibration_and_v1_positive(self):
        record = {
            "purpose": "Select B", "intentKind": "locate", "labelEvidence": "verifiedTarget",
            "success": True,
            "targetIndex": 1,
            "contextCandidates": [
                {"role": "button", "name": "A"},
                {"role": "button", "name": "B"},
            ],
            "modelResponse": {"confidence": 0.9, "action": {"kind": "clickCandidate", "index": 1}},
        }
        prediction = {"prediction": {"confidence": 0.9, "action": {"kind": "clickCandidate", "index": 1}}}
        self.assertEqual(calibration_metrics([prediction], [record])["scored"], 1)
        v1 = v1_metrics([{"prediction": {"action": {"kind": "v1", "index": 1}}}], [record])
        self.assertEqual(v1["positive_examples"], 1)
        self.assertEqual(v1["element_accuracy"], 1.0)

    def test_snake_case_candidate_kind_is_canonicalized_symmetrically(self):
        example = {"target_index": 0, "model_response": {"action": {"kind": "extract_from_candidate", "index": 0}}}
        completion = json.loads(build_completion(example, schema="candidate"))
        result = element_accuracy([{"prediction": completion}], [example])
        self.assertEqual(completion["action"], {"kind": "extractFromCandidate", "index": 0})
        self.assertEqual(result["correct"], 1)

    def test_wrong_action_kind_cannot_receive_element_credit(self):
        predictions = [{"prediction": {"action": {"kind": "typeText", "text": "Save"}}}]
        examples = [
            {
                "target_index": 0,
                "context_candidates": [
                    {"bbox": {"x": 10, "y": 20, "w": 100, "h": 40}}
                ],
                "model_response": {
                    "action": {"kind": "click", "x": 30.0, "y": 30.0}
                },
            }
        ]

        result = element_accuracy(predictions, examples)

        self.assertEqual(result["scored"], 1)
        self.assertEqual(result["correct"], 0)
        self.assertEqual(result["content_scored"], 0)

    def test_candidate_extraction_scores_target_but_not_unemitted_content(self):
        predictions = [
            {"prediction": {"action": {"kind": "extractFromCandidate", "index": 1}}}
        ]
        examples = [
            {
                "target_index": 1,
                "context_candidates": [{}, {}],
                "model_response": {
                    "action": {"kind": "extractValue", "value": "Paid Invoice"}
                },
            }
        ]

        result = element_accuracy(predictions, examples)

        self.assertEqual(result["correct"], 1)
        self.assertEqual(result["content_scored"], 0)
        self.assertEqual(result["content_correct"], 0)

    def test_non_numeric_click_coordinates_are_counted_incorrect_instead_of_crashing(self):
        predictions = [
            {"prediction": {"action": {"kind": "click", "x": "30", "y": None}}}
        ]
        examples = [
            {
                "target_index": 0,
                "context_candidates": [
                    {"bbox": {"x": 10, "y": 20, "w": 100, "h": 40}}
                ],
                "model_response": {
                    "action": {"kind": "click", "x": 30.0, "y": 30.0}
                },
            }
        ]

        result = element_accuracy(predictions, examples)

        self.assertEqual(result["scored"], 1)
        self.assertEqual(result["correct"], 0)

    def test_payload_error_does_not_erase_correct_target_but_fails_full_action(self):
        predictions = [
            {"prediction": {"action": {"kind": "typeText", "text": "wrong"}}}
        ]
        examples = [
            {
                "target_index": 0,
                "context_candidates": [{"role": "textbox"}],
                "model_response": {
                    "action": {"kind": "typeText", "text": "alice@example.com"}
                },
            }
        ]

        result = element_accuracy(predictions, examples)

        self.assertEqual(result["correct"], 1)
        self.assertEqual(result["content_correct"], 0)
        self.assertEqual(result["fully_correct"], 0)
        self.assertEqual(result["fully_correct_accuracy"], 0)

    def test_parser_rejects_non_numeric_click_coordinates(self):
        prediction = parse_prediction(
            '{"confidence":0.5,"action":{"kind":"click","x":"30","y":null}}'
        )

        self.assertIsNone(prediction)

    def test_parser_rejects_unknown_action_kind(self):
        prediction = parse_prediction(
            '{"confidence":0.5,"action":{"kind":"hover","index":0}}'
        )

        self.assertIsNone(prediction)

    def test_v1_parser_rejects_explanatory_text(self):
        self.assertIsNone(parse_v1_response("I choose 2 because it is the button", 3))

    def test_v1_parser_rejects_out_of_range_indexes(self):
        self.assertIsNone(parse_v1_response("9", 3))

    def test_v1_parser_accepts_explicit_abstention(self):
        self.assertEqual(parse_v1_response("-1", 3), -1)

    def test_v1_parse_failure_and_ambiguous_diagnostics_get_no_credit(self):
        absent = {
            "purpose": "Select B", "intentKind": "locate", "success": False,
            "labelEvidence": "confirmedAbsent", "contextCandidates": [{"role": "button", "name": "A"}],
        }
        result = v1_metrics(
            [{"prediction": None}, {"prediction": {"action": {"index": -1}}},
             {"prediction": {"action": {"index": 0}}}],
            [absent, dict(absent, outcomeStage="scriptedAmbiguous"), dict(absent, outcomeStage="realSiteAbsent")],
        )
        self.assertEqual(result["abstain_recall"], 0.0)
        self.assertEqual(result["invalid_outputs"], 1)
        self.assertEqual(result["false_selections"], 1)
        self.assertEqual(result["excluded"], {"ambiguous": 1})
        self.assertEqual(result["negative_examples"], 2)
        self.assertTrue(result["insufficient_evidence"])


if __name__ == "__main__":
    unittest.main()
