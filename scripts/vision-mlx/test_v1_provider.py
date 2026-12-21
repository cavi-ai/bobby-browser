import pathlib
import sys
import unittest


sys.path.insert(0, str(pathlib.Path(__file__).parent))

from providers.base import ProposeRequest, VisionContext, VisionContextCandidate
from providers.v1_provider import MlxV1Provider
from candidate_action_contract import ACTION_SPECS


def request(intent_kind: str) -> ProposeRequest:
    return ProposeRequest(
        purpose="select the field",
        intent_kind=intent_kind,
        stuck="targetMissing",
        screenshot_b64="",
        context=VisionContext(
            candidates=[
                VisionContextCandidate(role="textbox", name="Email"),
                VisionContextCandidate(role="button", name="Continue"),
            ]
        ),
    )


class MlxV1ProviderTests(unittest.TestCase):
    def test_follow_declines_explicit_conflicts_even_without_a_better_choice(self):
        provider = MlxV1Provider()
        for purpose, label in (
            ("Download the July report as CSV", "Preview July CSV report"),
            ("Download July CSV", "Download July PDF"),
            ("Download July CSV", "Download June CSV"),
            ("Disable email notifications", "Disable push notifications"),
            ("Enable SMS alerts", "Turn off text alerts"),
            ("Open order 4172", "View order #04172"),
            ("Open order 4172", "Open order 14172"),
            ("View ticket #AB-19", "Open ticket AB-91"),
            ("Please click issue #72", "Open issue#27"),
            ("Open order 4172", "Cancel order 4172"),
            ("Move check-in one day later", "Move check-in one week later"),
            ("Move check-in one day later", "Move check-out one day later"),
            ("Delay pickup by 3 hours", "Move pickup 3 hours earlier"),
            ("Keep changes without publishing", "Publish draft"),
            ("Save draft", "Discard changes"),
            ("Keep my changes without publishing", "Preview draft"),
            ("Save changes", "Preview changes"),
            ("Save a PDF copy of the receipt", "Preview receipt"),
            ("Remove the red pen from my cart", "Remove blue pen"),
            ("Take the 250 ml bottle out of my basket", "Remove bottle, 500 ml"),
            ("Delete the wool cap from my cart", "Save wool cap to favorites"),
            ("Remove the ring in size 6.5", "Remove ring size 6"),
            ("Remove the strap for the Trail camera", "Remove Trail camera"),
            ("Remove the Trail camera", "Remove strap for Trail camera"),
            ("Delete the stand for the Page X007 reader", "Remove Page X7 reader replacement stand"),
            ("Remove the two packs of pencils from my cart", "Remove one pack of pencils"),
            ("Remove the six-ounce jar from my cart", "Remove jar, 4 oz"),
            ("Remove the size eight narrow skates", "Remove skates size 8 wide"),
            ("Disable email notifications", "Edit email frequency"),
            ("Turn on push alerts", "Adjust push cadence"),
        ):
            with self.subTest(purpose=purpose, label=label):
                req = request("follow")
                req.purpose = purpose
                req.context = VisionContext(candidates=[VisionContextCandidate("button", label)])
                result = provider._response_for_index(req, 0)
                result.validate()
                self.assertEqual(result.confidence, 0)
                self.assertEqual(result.action["kind"], "clickCandidate")

    def test_follow_preserves_equivalent_and_unspecified_details(self):
        provider = MlxV1Provider()
        for purpose, label in (
            ("Open order 4172", "View order #4172"),
            ("Download CSV", "Download July CSV"),
            ("Download PDF or CSV", "Download CSV"),
            ("Download the preview", "Download preview"),
            ("Disable email notifications", "Turn off email alerts"),
            ("Turn on SMS alerts", "Enable text notifications"),
            ("Move check-in one day later", "Delay check-in by 24 hours"),
            ("Move delivery 2 weeks later", "Postpone delivery by 14 days"),
            ("Keep changes without publishing", "Save draft"),
            ("Save changes", "Preview and save changes"),
            ("Save draft preview", "Preview draft"),
            ("Save a PDF copy", "Preview and download PDF"),
            ("Remove the grey hat from my cart", "Remove gray hat"),
            ("Remove mint tea from cart", "Remove mint"),
            ("Remove the 1 kg bag from my cart", "Remove bag 1000 g"),
            ("Remove the 1.5 kg bag from my cart", "Remove bag 1.50kg"),
            ("Remove the size 4 to 6 shirt", "Remove shirt size 6"),
            ("Remove the replacement strap for the Trail camera", "Remove Trail camera spare strap"),
            ("Take the spare Trail camera strap out of my cart", "Remove strap for Trail camera"),
            ("Remove the case for a Page X7 or X8 reader", "Remove case for Page X8 reader"),
            ("Remove the stand for Page X-7 reader", "Remove Page X7 reader replacement stand"),
            ("Remove the two-pack of cables", "Remove one pack of cables"),
            ("Delete both packs of pencils from my cart", "Remove 2 packs of pencils"),
            ("Remove the four-ounce jar from my cart", "Remove jar, 4.0 oz"),
            ("Remove the 08 oz jar from my basket", "Remove jar, 8 oz"),
            ("Remove the 8 oz and 16 oz jars", "Remove 16 oz jar"),
            ("Remove the size eight skates", "Remove skates size 8 wide"),
            ("Remove red or blue pens from cart", "Remove blue pens"),
            ("Delete the red scarf from my cart", "Remove red and blue scarf"),
            ("Remove blue highlights", "Remove red highlights"),
            ("Turn on push alerts", "Edit frequency and enable push alerts"),
            ("Edit email frequency", "Change email frequency"),
            ("View disabled alerts", "Open disabled alerts"),
            ("View order history", "View order 241"),
            ("Open invoice 10 for order 15", "View invoice 10"),
            ("Select ticket 004 or ticket 005", "View ticket #005"),
            ("Open order 4172 or 4173", "View order 4173"),
            ("Open order 4173", "View order #4172 / #4173"),
        ):
            with self.subTest(purpose=purpose, label=label):
                req = request("follow")
                req.purpose = purpose
                req.context.candidates[1].name = label
                result = provider._response_for_index(req, 1)
                self.assertEqual(result.confidence, 0.95)
                self.assertEqual(result.action, {"kind": "clickCandidate", "index": 1})

    def test_item_substitution_requires_evidence_in_the_current_window(self):
        req = request("follow")
        req.purpose = "Remove the lemon cookies from my basket."
        provider = MlxV1Provider()
        for names, expected in (
            (["Remove lemon cookies", "Remove lemon bars"], [0.95, 0]),
            (["Remove lemon bars", "Remove oat cookies", "Remove lemon cake"], [0, 0.95, 0]),
            (["Remove lemon biscuits", "Remove lemon cake"], [0.95, 0.95]),
        ):
            req.context = VisionContext(candidates=[VisionContextCandidate("button", n) for n in names])
            self.assertEqual([provider._response_for_index(req, i).confidence for i in range(len(names))],
                             expected)

    def test_variant_checks_follow_meaning_across_word_order_and_missing_items(self):
        provider = MlxV1Provider()
        req = request("follow")
        for task, right, wrong in (
            ("Take out the matte oval oak tray.", "Remove oval matte oak tray",
             ["Remove round matte oak tray", "Remove oval glossy oak tray", "Remove oval matte maple tray"]),
            ("Drop the stool with a circular seat from my cart", "Remove round stool",
             ["Remove square stool", "Remove oval stool"]),
            ("Take the pack of six clips out of the basket", "Remove 6-pack of clips",
             ["Remove 8-pack of clips", "Remove 16-pack of clips"]),
            ("Take out the green cover that fits recorder model V700.", "Remove green cover for V700 recorder",
             ["Remove V700 recorder", "Remove green cover for V70 recorder", "Remove red cover for V700 recorder"]),
            ("Remove the recorder model V700 from my basket", "Remove V700 recorder",
             ["Remove cover for V700 recorder", "Remove V700 recorder case", "Remove V70 recorder"]),
        ):
            req.purpose = task
            for labels in (wrong, [right, *wrong], [*reversed(wrong), right]):
                req.context = VisionContext(candidates=[VisionContextCandidate("button", n) for n in labels])
                for index, name in enumerate(labels):
                    with self.subTest(task=task, label=name):
                        response = provider._response_for_index(req, index)
                        self.assertEqual(response.confidence, 0.95 if name == right else 0)

    def test_variant_checks_leave_ambiguous_or_incomparable_details_alone(self):
        provider = MlxV1Provider()
        for task, label in (
            ("Remove the walnut bench", "Remove wooden bench"),
            ("Remove the 3-pack of bowls", "Remove 3 packs of bowls"),
            ("Remove a pack of 12 oz cans", "Remove 6-pack of cans"),
            ("Take the pack of six pins out of my cart", "Remove one pack of pins"),
            ("Remove the circular tray", "Remove round tray"),
            ("Remove a round or oval tray", "Remove oval tray"),
            ("Remove the stool with a round seat and square frame", "Remove square stool"),
            ("Remove the white cover for a black phone", "Remove white phone cover"),
            ("Remove the white cover for the phone", "Remove cover for black phone"),
            ("Remove the 15 cm strap for the speaker", "Remove strap for the 20 cm speaker"),
            ("Take out the cover for model G004", "Remove cover for G004"),
            ("Drop the round vase into my cart", "Remove square vase"),
            ("Remove blue highlights", "Remove red highlights"),
        ):
            req = request("follow")
            req.purpose = task
            req.context.candidates[1].name = label
            with self.subTest(task=task, label=label):
                self.assertEqual(provider._response_for_index(req, 1).confidence, 0.95)

    def test_crossed_accessories_do_not_invent_a_match(self):
        provider = MlxV1Provider()
        req = request("follow")
        req.purpose = "Remove the replacement handle for the Coast pan."
        wrong = ["Remove handle for Coast pot", "Remove lid for Coast pan", "Remove Coast pan"]
        right = "Remove Coast pan replacement handle"
        for labels in (wrong, [right, *wrong], [*reversed(wrong), right]):
            req.context = VisionContext(candidates=[VisionContextCandidate("button", n) for n in labels])
            for index, name in enumerate(labels):
                response = provider._response_for_index(req, index)
                self.assertEqual(response.confidence, 0.95 if name == right else 0, name)
                if name == right:
                    self.assertEqual(response.action, {"kind": "clickCandidate", "index": index})

    def test_follow_checks_do_not_change_other_intents(self):
        for intent in ("locate", "fill", "extract", "submitAndVerify"):
            req = request(intent)
            req.purpose = "Download CSV"
            req.context.candidates[1].name = "Preview CSV"
            self.assertEqual(MlxV1Provider()._response_for_index(req, 1).confidence, 0.95)

    def test_exact_action_conflict_preserves_order_and_declines_the_other_action(self):
        sys.path.insert(0, str(pathlib.Path(__file__).parent / "training"))
        from mlx_finetune import build_v1_prompt
        provider = MlxV1Provider()
        req = request("follow")
        req.purpose = "save"
        for labels in (["Save as draft", "Save"], ["Save", "Save as draft"]):
            with self.subTest(labels=labels):
                controls = [dict(role="button", name=name) for name in labels]
                req.context = VisionContext.from_dict({"candidates": controls})
                prompt = provider._build_v1_prompt(req)
                self.assertEqual(prompt, build_v1_prompt(dict(purpose="save", contextCandidates=controls)))
                self.assertIn(f"0|button|{labels[0]}\n1|button|{labels[1]}", prompt)
                self.assertIn('exact name "Save"', prompt)
                correct = labels.index("Save")
                self.assertEqual(provider._response_for_index(req, correct).confidence, 0.95)
                declined = provider._response_for_index(req, 1 - correct)
                declined.validate()
                self.assertEqual(declined.confidence, 0.0)
                self.assertEqual(provider._response_for_index(req, -1).confidence, 0.0)

    def test_partial_task_or_duplicate_name_does_not_claim_a_unique_match(self):
        provider = MlxV1Provider()
        req = request("follow")
        req.purpose = "Save"
        for names in (["Save as draft", "Cancel"], ["Save", "Saved"], ["Save", "Save", "Save as draft"]):
            req.context = VisionContext(candidates=[VisionContextCandidate(role="button", name=n) for n in names])
            self.assertNotIn("Which index", provider._build_v1_prompt(req))

    def test_valid_index_maps_to_the_action_owned_by_the_intent(self):
        for spec in ACTION_SPECS:
            for intent_kind in spec["intents"]:
                with self.subTest(intent_kind=intent_kind):
                    response = MlxV1Provider()._response_for_index(request(intent_kind), 1)

                    self.assertEqual(response.confidence, 0.95)
                    self.assertEqual(response.action, {"kind": spec["kind"], "index": 1})
                    self.assertNotIn("text", response.action)
                    self.assertNotIn("value", response.action)

    def test_create_provider_serves_the_requested_text_model(self):
        from providers import create_provider

        self.assertEqual(create_provider("v1", "requested-model").model_name, "requested-model")

    def test_unknown_intent_kind_and_invalid_index_abstain(self):
        # The abstain shape keeps the intent's action kind: the proxy
        # validator rejects a clickCandidate on a fill/extract intent as
        # incompatible, which would turn a clean abstain into a 502.
        for intent_kind, generated, action_kind in (
            ("fill", "2", "typeIntoCandidate"),
            ("extract", "not-an-index", "extractFromCandidate"),
        ):
            with self.subTest(intent_kind=intent_kind, generated=generated):
                parsed = MlxV1Provider._parse_index(generated, 2)
                response = MlxV1Provider()._response_for_index(request(intent_kind), parsed)

                self.assertEqual(response.confidence, 0.0)
                self.assertEqual(response.action, {"kind": action_kind, "index": 0})

        response = MlxV1Provider()._response_for_index(request("unknown"), 1)
        self.assertEqual(response.confidence, 0.0)
        self.assertEqual(response.action, {"kind": "click", "x": 0.0, "y": 0.0})

    def test_eval_and_serving_agree_on_prompt_bytes_and_whole_answers(self):
        sys.path.insert(0, str(pathlib.Path(__file__).parent / "training"))
        from evaluate_adapter import build_prompt, parse_v1_response
        provider = MlxV1Provider()
        req = request("fill")
        req.context.url = "https://example.test/form?name=omitted"
        self.assertNotIn("example.test", provider._build_v1_prompt(req))
        row = {
            "purpose": req.purpose, "hint_role": "textbox",
            "contextCandidates": [{"role": c.role, "name": c.name} for c in req.context.candidates],
        }
        self.assertEqual(provider._build_v1_prompt(req).encode(), build_prompt(row, "v1").encode())
        for text, wanted in (("1", 1), (" 0 ", 0), ("-1", -1), ("1 because", None),
                             ("2", None), ("1.", None), ("<think></think>0", None), ("+1", None)):
            with self.subTest(text=text):
                self.assertEqual(parse_v1_response(text, 2), wanted)
                parsed = provider._parse_index(text, 2)
                self.assertEqual(parsed, wanted)
                response = provider._response_for_index(req, parsed)
                self.assertEqual(response.confidence > 0, wanted in (0, 1))

    def test_explicit_negative_index_abstains(self):
        parsed = MlxV1Provider._parse_index("-1", 2)
        response = MlxV1Provider()._response_for_index(request("fill"), parsed)

        self.assertEqual(parsed, -1)
        self.assertEqual(response.confidence, 0.0)
        self.assertEqual(response.action, {"kind": "typeIntoCandidate", "index": 0})
