import copy
import json
import pathlib
import sys
import tempfile
import unittest


sys.path.insert(0, str(pathlib.Path(__file__).parent))

from adapter_artifacts import stage_selector_adapter
from model_promotion import (
    PromotionError, PROMOTION_FLOORS,
    activate_release,
    adapter_digest,
    build_assessment,
    promote_adapter,
    sha256_file,
)
from selector_metrics import v1_metrics
from adapter_freshness import write_promotion_assessment
from mlx_finetune import (
    MLXFineTuneConfig,
    build_training_metadata,
    deduplicate_examples, load_snapshot, prepare_training, read_scope, run_mlx_finetune, training_manifest,
)


def record(index=0, *, success=True, purpose="Choose Search", step="step", journey="authenticated"):
    row = {
        "purpose": purpose,
        "intent_kind": "locate",
        "stuck": "targetMissing",
        "context_url": "https://example.com/search",
        "context_candidates": [
            {"role": "button", "name": "Search"},
            {"role": "link", "name": "Cancel " + step},
        ],
        "model_response": {
            "confidence": 1.0,
            "action": {"kind": "clickCandidate", "index": index},
        },
        "success": success,
        "label_evidence": "verifiedTarget" if success else "confirmedAbsent",
        "journey": journey,
        "profile_id": "one",
        "run_id": step,
        "site_id": "fixture",
        "timestamp": "2026-01-01T00:00:00Z",
        "step": step,
        "privacy_version": 1,
    }
    if index is not None:
        row["target_index"] = index
    return row


class ModelPromotionTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.temp.name)
        self.adapter = self.root / "adapter"
        self.adapter.mkdir()
        (self.adapter / "adapters.safetensors").write_bytes(b"adapter-v1")
        (self.adapter / "adapter_config.json").write_text(
            json.dumps({"fine_tune_type": "lora", "num_layers": 16})
        )

        self.corpus = self.root / "vision-corpus.jsonl"
        rows = [record(step=f"positive-{i}") for i in range(4)]
        rows.append(record(None, success=False, purpose="Unknown control", step="negative"))
        self.corpus.write_text("".join(json.dumps(row) + "\n" for row in rows))

        config = MLXFineTuneConfig(model_name="local/base", input_path=str(self.corpus), schema="v1")
        snapshot, sha = load_snapshot(self.corpus)
        _, _, manifest = training_manifest(snapshot, sha, "v1", config.train_ratio, config.seed)
        self.metadata = build_training_metadata(config, manifest)
        (self.adapter / "metadata.json").write_text(json.dumps(self.metadata))

        self.heldout = self.root / "heldout.jsonl"
        heldout = [record(step=f"heldout-{i}", journey="documents") for i in range(2)]
        heldout.append(record(None, success=False, purpose="Unknown", step="absent", journey="documents"))
        self.write_heldout(heldout)
        probe = heldout + [dict(heldout[-1], outcome_stage="realSiteAbsent")]
        self.suites = {}
        for name, floors in PROMOTION_FLOORS.items():
            cases = heldout if name == "heldout" else probe
            predictions = [{"prediction": {"action": {"index": r.get("target_index", -1)}}} for r in cases]
            self.suites[name] = {"metrics": v1_metrics(predictions, cases), "floors": dict(floors)}

    def test_selector_fit_discards_interrupted_checkpoints_and_incomplete_artifacts(self):
        target = self.root / "candidate"
        with self.assertRaises(InterruptedError):
            with stage_selector_adapter(target) as work:
                (work / "adapters.safetensors").write_bytes(b"checkpoint")
                self.assertFalse(target.exists())
                raise InterruptedError
        self.assertFalse(work.exists())
        self.assertFalse(target.exists())
        for invalid in ("empty", "nested", "symlink"):
            with self.subTest(invalid=invalid), self.assertRaises(PromotionError):
                with stage_selector_adapter(target) as work:
                    for path in self.adapter.iterdir():
                        (work / path.name).write_bytes(path.read_bytes())
                    weights = work / "adapters.safetensors"
                    if invalid == "empty":
                        weights.write_bytes(b"")
                    elif invalid == "nested":
                        (work / "old").mkdir()
                        weights.rename(work / "old" / weights.name)
                    else:
                        weights.unlink()
                        weights.symlink_to(self.adapter / weights.name)
            self.assertFalse(work.exists())
            self.assertFalse(target.exists())

    def test_selector_fit_preserves_the_first_complete_adapter(self):
        target = self.root / "candidate"
        with self.assertRaisesRegex(PromotionError, "already exists"):
            with stage_selector_adapter(target) as slower:
                with stage_selector_adapter(target) as first:
                    for path in self.adapter.iterdir():
                        (slower / path.name).write_bytes(b"other")
                        (first / path.name).write_bytes(path.read_bytes())
                    (first / "0000100_adapters.safetensors").write_bytes(b"checkpoint")
        self.assertFalse(first.exists() or slower.exists())
        self.assertEqual(adapter_digest(target), adapter_digest(self.adapter))
        self.assertEqual(target.stat().st_mode & 0o777, 0o700)
        for path in target.iterdir():
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        dangling = self.root / "dangling"
        dangling.symlink_to(self.root / "missing")
        for occupied in (target, dangling):
            with self.assertRaisesRegex(PromotionError, "already exists"):
                with stage_selector_adapter(occupied):
                    self.fail("training started at an occupied destination")
        self.assertTrue(dangling.is_symlink())
        self.assertEqual(adapter_digest(target), adapter_digest(self.adapter))

    def test_shadow_requires_pinned_model_bytes_and_selector_schema(self):
        from site_shadow import check_identity, snapshot_digest

        base = self.root / "model"
        base.mkdir()
        (base / "config.json").write_text("{}")
        weights = base / "model.safetensors"
        weights.write_bytes(b"base")
        sha = snapshot_digest(base)
        metadata = dict(self.metadata, snapshot_sha256=sha)
        check_identity(metadata, "local/base", sha)
        for change in ({"schema": "candidate"}, {"base_model": "other"},
                       {"training_corpus": {"prompt_version": "unknown"}}):
            with self.assertRaises(ValueError):
                check_identity({**metadata, **change}, "local/base", sha)
        weights.write_bytes(b"changed")
        with self.assertRaises(ValueError):
            check_identity(metadata, "local/base", snapshot_digest(base))

    def test_shadow_rejects_a_foreign_profile_origin_and_reused_run_before_loading(self):
        from corpus_split import layout
        from site_shadow import prepare, score_indices, snapshot_digest
        from types import SimpleNamespace

        def capture(step, visit=1, journey="primary"):
            row = record(step=step, journey=journey)
            row.pop("context_url")
            return dict(row, site_id="a"*64, profile_id="b"*64, corpus_schema="selector/1",
                        run_id=step + str(visit), timestamp=f"2026-01-0{visit}T00:00:00Z")

        def write(path, *rows):
            path.write_text("".join(json.dumps(row) + "\n" for row in rows))

        config = MLXFineTuneConfig(
            schema="v1", input_path=self.corpus, snapshot=self.root / "snapshot",
            profile_id="b"*64, site_id="a"*64, output_dir=self.root / "models",
        )
        for override, reason in [
            ({"site_id": "c"*64}, "profile or origin"),
            ({"profile_id": "c"*64}, "profile or origin"),
            ({"corpus_schema": "diagnostic"}, "image-free"),
            ({"stuck": "challengePresent"}, "unresolved"),
        ]:
            write(self.corpus, capture("a"), {**capture("b"), **override})
            with self.assertRaisesRegex(ValueError, reason):
                run_mlx_finetune(config)
            self.assertFalse(config.output_dir.exists())
        write(self.corpus, capture("a"), capture("b"))
        training, validation, _ = prepare_training(config)
        self.assertEqual((len(training), len(validation)), (1, 1))
        config.site_id = None
        with self.assertRaisesRegex(ValueError, "digests"):
            prepare_training(config)
        for profile, site in [("b"*64,"c"*64),("c"*64,"a"*64)]:
            with self.assertRaisesRegex(ValueError, "profile or origin"):
                read_scope(self.corpus, profile, site)
        snapshot = self.root / "snapshot"
        snapshot.mkdir()
        (snapshot / "config.json").write_text("{}")
        (snapshot / "model.safetensors").write_bytes(b"weights")
        rows, sha = load_snapshot(self.corpus)
        selected, reserved, manifest = training_manifest(rows, sha, "v1", .5, 42)
        config = MLXFineTuneConfig(model_name="local/base", schema="v1", batch_size=1)
        meta = dict(build_training_metadata(config, manifest), snapshot_sha256=snapshot_digest(snapshot))
        (self.adapter / "metadata.json").write_text(json.dumps(meta))
        args = SimpleNamespace(corpus=self.corpus, later=self.root / "later.jsonl",
            unseen=self.heldout, snapshot=snapshot, adapter=self.adapter, profile_id="b"*64,
            site_id="a"*64, model="local/base", adapter_sha256=adapter_digest(self.adapter), max_calls=4)
        validation_step = reserved[0]["step"]
        training_step = selected[0]["step"]
        write(args.later, capture(validation_step, 2))
        write(args.unseen, capture("c", 3, "unseen"))
        suites, known, hashes = prepare(args)
        self.assertEqual(known, {layout(row) for row in selected})
        self.assertNotIn(layout(reserved[0]), known)
        self.assertEqual(set(suites), {"later", "unseen"})
        self.assertEqual(hashes["adapter"], args.adapter_sha256)
        result = score_indices(suites["later"], [0], known)
        self.assertEqual(result["metrics"]["correct"], 1)
        self.assertEqual(result["eligible_actions"], 0)
        self.assertEqual(result["fallbacks"], 1)
        self.assertEqual(result["fallback_reasons"], {"untrained_layout": 1})
        with self.assertRaisesRegex(ValueError, "call budget"):
            prepare(SimpleNamespace(**{**vars(args), "max_calls": 3}))
        write(args.later, capture(validation_step, 1))
        with self.assertRaisesRegex(ValueError, "shared run"):
            prepare(args)
        write(args.later, capture(training_step, 2))
        write(args.unseen, capture(validation_step, 3, "unseen"))
        with self.assertRaisesRegex(ValueError, "shared layout"):
            prepare(args)
        write(args.unseen, capture("c", 3, "unseen"))
        suites, known, _ = prepare(args)
        result = score_indices(suites["later"], [0], known)
        self.assertEqual(result["eligible_actions"], 1)
        self.assertEqual(result["fallbacks"], 0)
        (self.adapter / "adapters.safetensors").write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "adapter bytes"):
            prepare(args)

    def test_shadow_rejects_claims_that_could_not_cover_the_training_rows(self):
        from site_shadow import trained_layouts

        rows, _ = load_snapshot(self.corpus)
        for row in rows:
            row["corpus_schema"] = "selector/1"
            del row["context_url"]
        self.corpus.write_text("".join(json.dumps(row) + "\n" for row in rows))
        rows, sha = load_snapshot(self.corpus)
        _, _, manifest = training_manifest(rows, sha, "v1", .6, 42)
        meta = build_training_metadata(MLXFineTuneConfig(schema="v1", batch_size=1), manifest)
        self.assertEqual(len(trained_layouts(meta, rows, sha)), 3)
        for change in ({"batch_size": 2}, {"iters": 2}, {"batch_size": True}, {"iters": None}):
            with self.assertRaises(PromotionError):
                trained_layouts({**meta, **change}, rows, sha)

    def test_shadow_fallback_reasons_preserve_raw_metrics(self):
        from corpus_split import layout
        from site_shadow import score_indices

        choice = record(purpose="Search")
        choice["context_candidates"][1]["name"] = "Search results"
        duplicate = copy.deepcopy(choice)
        duplicate["context_candidates"].append({"role": "link", "name": "Search results"})
        cases = [choice, choice, choice, duplicate, record(step="unseen")]
        result = score_indices(cases, [-1, None, 1, 0, 0], {layout(choice), layout(duplicate)})
        self.assertEqual(result["metrics"]["correct"], 2)
        self.assertEqual(result["metrics"]["false_selections"], 1)
        self.assertEqual(result["eligible_actions"], 3)
        self.assertEqual(result["fallbacks"], len(cases))
        self.assertEqual(result["fallback_reasons"], {
            "untrained_layout": 1, "ambiguous_layout": 1, "abstention": 1,
            "invalid_output": 1, "conflicting_choice": 1,
        })

    def test_shadow_blocks_a_follow_conflict_without_credit_for_abstaining(self):
        from corpus_split import layout
        from site_shadow import score_indices

        absent = record(None, success=False, purpose="Disable email alerts")
        absent["intent_kind"] = "follow"
        absent["context_candidates"][1]["name"] = "Turn off push alerts"
        cases = [absent, absent, {**absent, "intent_kind": "locate"}]
        result = score_indices(cases, [1, -1, 1], {layout(absent)})
        self.assertEqual(result["metrics"]["false_selections"], 2)
        self.assertEqual(result["metrics"]["negative_abstentions"], 1)
        self.assertEqual(result["fallback_reasons"], {"conflicting_choice": 1, "abstention": 1})

    def tearDown(self):
        self.temp.cleanup()

    def write_heldout(self, rows):
        self.heldout.write_text("".join(json.dumps(row) + "\n" for row in rows))

    def assessment(self, suites=None):
        return build_assessment(
            adapter_dir=self.adapter,
            corpus_path=self.corpus,
            base_model="local/base",
            schema="v1",
            suites=self.suites if suites is None else suites,
            heldout_path=self.heldout,
        )

    def test_assessment_requires_the_heldout_suite(self):
        without = {name: self.suites[name] for name in ("corpus", "paraphrase", "contrastive")}
        with self.assertRaisesRegex(PromotionError, "heldout"):
            self.assessment(without)

    def test_assessment_rejects_a_heldout_journey_seen_in_training(self):
        self.write_heldout([record(step="leak", journey="authenticated")])
        with self.assertRaisesRegex(PromotionError, "authenticated"):
            self.assessment()

    def test_assessment_rejects_a_heldout_row_without_a_journey(self):
        row = record(step="anonymous", journey="documents")
        del row["journey"]
        self.write_heldout([row])
        with self.assertRaisesRegex(PromotionError, "journey"):
            self.assessment()

    def test_assessment_binds_the_heldout_file(self):
        assessment = self.assessment()
        self.assertEqual(assessment["heldout"]["sha256"], sha256_file(self.heldout))
        self.assertEqual(assessment["heldout"]["records"], 3)
        self.assertEqual(assessment["heldout"]["journeys"], ["documents"])
        self.assertEqual(
            assessment["suites"]["heldout"]["floors"]["element_accuracy"], 0.98
        )

    def test_heldout_missing_nonfinite_and_inconsistent_metrics_block(self):
        for key, value in (("abstain_recall", 0.1), ("positive_examples", None),
                           ("correct", True), ("answer_coverage", float("nan")),
                           ("abstain_precision", float("inf")), ("sites", [])):
            suites = copy.deepcopy(self.suites)
            suites["heldout"]["metrics"][key] = value
            with self.subTest(key=key), self.assertRaises(PromotionError):
                self.assessment(suites)

    def test_heldout_one_answer_out_of_a_hundred_is_insufficient(self):
        cases = [record(step=f"case-{i}", journey="another") for i in range(100)]
        cases.extend(record(None, success=False, step=f"absent-{i}", journey="another") for i in range(25))
        self.write_heldout(cases)
        picks = [{"prediction": {"action": {"index": 0 if i == 0 else -1}}} for i in range(125)]
        metrics = v1_metrics(picks, cases)
        self.assertEqual(metrics["element_accuracy"], 1.0)
        self.assertEqual(metrics["correct_positive_rate"], 0.01)
        self.suites["heldout"]["metrics"] = metrics
        with self.assertRaisesRegex(PromotionError, "answer_coverage"):
            self.assessment()

    def test_heldout_element_accuracy_below_floor_fails(self):
        suites = copy.deepcopy(self.suites)
        suites["heldout"]["metrics"]["element_accuracy"] = 0.9
        with self.assertRaisesRegex(PromotionError, "heldout.element_accuracy"):
            self.assessment(suites)

    def test_promotion_rejects_a_changed_heldout_file(self):
        report = self.root / "assessment.json"
        report.write_text(json.dumps(self.assessment()))
        self.write_heldout(
            [record(step=f"heldout-{i}", journey="documents") for i in range(4)]
        )
        with self.assertRaisesRegex(PromotionError, "held-out digest"):
            promote_adapter(
                self.adapter,
                self.corpus,
                report,
                self.root / "promoted",
                "v1",
                heldout_path=self.heldout,
            )

    def test_promotion_rejects_an_assessment_without_the_heldout_block(self):
        stripped = self.assessment()
        del stripped["heldout"]
        report = self.root / "assessment.json"
        report.write_text(json.dumps(stripped))
        with self.assertRaisesRegex(PromotionError, "held-out"):
            promote_adapter(
                self.adapter,
                self.corpus,
                report,
                self.root / "promoted",
                "v1",
                heldout_path=self.heldout,
            )

    def test_promotes_verified_adapter_with_content_bound_manifest(self):
        assessment = self.assessment()
        report = self.root / "assessment.json"
        report.write_text(json.dumps(assessment))

        release = promote_adapter(
            adapter_dir=self.adapter,
            corpus_path=self.corpus,
            assessment_path=report,
            store_dir=self.root / "promoted",
            version="v1.0.0",
            heldout_path=self.heldout,
        )

        manifest = json.loads((release / "promotion.json").read_text())
        self.assertEqual(manifest["version"], "v1.0.0")
        self.assertEqual(manifest["adapter"]["sha256"], adapter_digest(self.adapter))
        self.assertEqual(manifest["corpus"]["sha256"], sha256_file(self.corpus))
        self.assertEqual(manifest["assessmentSha256"], sha256_file(report))
        self.assertFalse((self.root / "promoted" / "current").exists())
        self.assertFalse((self.root / "promoted" / "current.json").exists())
        self.assertEqual((release.stat().st_mode & 0o777), 0o700)
        self.assertEqual(((release / "adapters.safetensors").stat().st_mode & 0o777), 0o600)

    def test_rejects_report_when_corpus_or_adapter_changed(self):
        report = self.root / "assessment.json"
        report.write_text(json.dumps(self.assessment()))
        self.corpus.write_text(self.corpus.read_text() + json.dumps(record(step="later")) + "\n")

        with self.assertRaisesRegex(PromotionError, "corpus digest"):
            promote_adapter(
                self.adapter,
                self.corpus,
                report,
                self.root / "promoted",
                "v1",
                heldout_path=self.heldout,
            )

        self.corpus.write_text(self.corpus.read_text().rsplit("\n", 2)[0] + "\n")
        report.write_text(json.dumps(self.assessment()))
        (self.adapter / "adapters.safetensors").write_bytes(b"changed")
        with self.assertRaisesRegex(PromotionError, "adapter digest"):
            promote_adapter(
                self.adapter,
                self.corpus,
                report,
                self.root / "promoted",
                "v1",
                heldout_path=self.heldout,
            )

    def test_rejects_failed_floor_unsafe_corpus_and_version_collision(self):
        failed = copy.deepcopy(self.suites)
        failed["corpus"]["metrics"]["element_accuracy"] = 0.5
        with self.assertRaisesRegex(PromotionError, "element_accuracy"):
            build_assessment(
                self.adapter,
                self.corpus,
                "local/base",
                "v1",
                failed,
                self.heldout,
            )
        with self.assertRaisesRegex(PromotionError, "missing required suites"):
            build_assessment(
                self.adapter,
                self.corpus,
                "local/base",
                "v1",
                {"corpus": self.suites["corpus"]},
                self.heldout,
            )

        report = self.root / "assessment.json"
        report.write_text(json.dumps(self.assessment()))
        promote_adapter(
            self.adapter,
            self.corpus,
            report,
            self.root / "promoted",
            "v1",
            heldout_path=self.heldout,
        )
        (self.root / "promoted" / "releases" / "v2").mkdir()
        with self.assertRaisesRegex(PromotionError, "already exists"):
            promote_adapter(
                self.adapter,
                self.corpus,
                report,
                self.root / "promoted",
                "v2",
                heldout_path=self.heldout,
            )

        unsafe = json.loads(self.corpus.read_text().splitlines()[0])
        unsafe["context_url"] = "https://user:secret@example.com/?token=secret"
        self.corpus.write_text(json.dumps(unsafe) + "\n")
        with self.assertRaisesRegex(PromotionError, "unsafe corpus"):
            build_assessment(
                self.adapter,
                self.corpus,
                "local/base",
                "v1",
                self.suites,
                self.heldout,
            )

    def test_rejects_private_paths_and_invalid_versions(self):
        with self.assertRaisesRegex(PromotionError, "base model"):
            build_assessment(
                self.adapter,
                self.corpus,
                str(self.root / "private-model"),
                "v1",
                self.suites,
                self.heldout,
            )

        report = self.root / "assessment.json"
        report.write_text(json.dumps(self.assessment()))
        with self.assertRaisesRegex(PromotionError, "version"):
            promote_adapter(
                self.adapter,
                self.corpus,
                report,
                self.root / "promoted",
                "../escape",
                heldout_path=self.heldout,
            )

        forged = self.assessment()
        forged["suites"]["corpus"]["metrics"]["element_accuracy"] = 0.0
        forged["suites"]["corpus"]["floors"]["element_accuracy"] = 0.0
        report.write_text(json.dumps(forged))
        with self.assertRaisesRegex(PromotionError, "floor"):
            promote_adapter(
                self.adapter,
                self.corpus,
                report,
                self.root / "promoted",
                "v1",
                heldout_path=self.heldout,
            )

    def test_freshness_results_write_a_promotion_assessment(self):
        report = self.root / "assessment.json"
        metrics = {name: suite["metrics"] for name, suite in self.suites.items()}
        assessment = write_promotion_assessment(
            adapter_dir=self.adapter,
            corpus_path=self.corpus,
            heldout_path=self.heldout,
            base_model="local/base",
            schema="v1",
            metrics_by_suite=metrics,
            output_path=report,
        )

        self.assertEqual(json.loads(report.read_text()), assessment)
        self.assertEqual(assessment["verdict"], "passed")
        self.assertEqual(
            assessment["suites"]["contrastive"]["floors"]["abstain_recall"],
            0.66,
        )
        self.assertEqual(report.stat().st_mode & 0o777, 0o600)

    def test_training_deduplicates_replayed_records_without_merging_labels(self):
        first = record(step="same")
        first.update({"timestamp": "one", "run_id": "run-one"})
        replay = dict(first)
        replay.update({"timestamp": "two", "run_id": "run-two"})
        different_label = dict(replay)
        different_label["target_index"] = 1
        different_label["model_response"] = {
            "confidence": 1.0,
            "action": {"kind": "clickCandidate", "index": 1},
        }

        self.assertEqual(deduplicate_examples([first, replay]), [first])
        with self.assertRaisesRegex(ValueError, "conflicting labels"):
            deduplicate_examples([first, replay, different_label])

    def test_training_metadata_binds_corpus_without_recording_private_path(self):
        metadata = self.metadata
        split = metadata["training_corpus"]["split"]
        self.assertEqual(len(split["train"]["selected"]), 4)
        self.assertEqual(len(split["test"]["selected"]), 1)

        self.assertNotIn("training_data", metadata)
        self.assertNotIn(str(self.root), json.dumps(metadata))
        self.assertEqual(metadata["training_corpus"]["sha256"], sha256_file(self.corpus))
        self.assertEqual(metadata["training_corpus"]["records"], 5)
        self.assertEqual(metadata["training_corpus"]["supervised_examples"], 5)

    def test_reject_missing_or_false_training_identity_before_assessment_and_promotion(self):
        assessment = self.assessment()
        report = self.root / "assessment.json"
        other = self.corpus.read_text().replace("Choose Search", "Choose Lookup")
        self.corpus.write_text(other)
        with self.assertRaisesRegex(PromotionError, "training"):
            self.assessment()
        assessment["corpus"]["sha256"] = sha256_file(self.corpus)
        report.write_text(json.dumps(assessment))
        store = self.root / "promoted"
        with self.assertRaisesRegex(PromotionError, "training"):
            promote_adapter(self.adapter, self.corpus, report, store, "v1", self.heldout)
        self.assertFalse((store / "current").exists())
        self.assertFalse((store / "releases" / "v1").exists())
        self.corpus.write_text(other.replace("Choose Lookup", "Choose Search"))
        self.metadata["training_corpus"]["split"]["train"]["selected"].reverse()
        (self.adapter / "metadata.json").write_text(json.dumps(self.metadata))
        with self.assertRaisesRegex(PromotionError, "training"):
            self.assessment()
        del self.metadata["training_corpus"]
        (self.adapter / "metadata.json").write_text(json.dumps(self.metadata))
        with self.assertRaisesRegex(PromotionError, "training"):
            self.assessment()

    def test_activation_supports_verified_rollback_and_rejects_tampering(self):
        report = self.root / "assessment.json"
        report.write_text(json.dumps(self.assessment()))
        store = self.root / "promoted"
        first = promote_adapter(
            self.adapter, self.corpus, report, store, "v1", heldout_path=self.heldout
        )
        activate_release(store, "v1")

        (self.adapter / "adapters.safetensors").write_bytes(b"adapter-v2")
        report.write_text(json.dumps(self.assessment()))
        promote_adapter(
            self.adapter, self.corpus, report, store, "v2", heldout_path=self.heldout
        )
        activate_release(store, "v2")

        current = activate_release(store, "v1")
        self.assertEqual(current["version"], "v1")
        self.assertEqual((store / "current").resolve(), first.resolve())

        (first / "adapters.safetensors").write_bytes(b"tampered")
        with self.assertRaisesRegex(PromotionError, "adapter digest"):
            activate_release(store, "v1")


if __name__ == "__main__":
    unittest.main()
