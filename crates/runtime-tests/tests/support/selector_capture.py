"""Check the disposable Chromium capture from selector_capture.rs."""

import json
import os
import sys
import tempfile
from pathlib import Path
from statistics import median
from subprocess import PIPE, run
from time import perf_counter_ns

from adapter_artifacts import adapter_digest, sha256_file
from corpus_split import layout, task
from mlx_finetune import MLXFineTuneConfig, check_training_inputs, read_scope, site_datasets, snapshot_digest
from providers.base import ProposeRequest
from providers.v1_provider import MlxV1Provider
from selector_contract import SELECTION_POLICY_SCORE
from selector_metrics import validate_metrics
from site_shadow import score_indices, trained_layouts


def split(root, path, flag, value):
    run([sys.executable, "oos_split.py", "--input", path, flag, value, "--out-dir", root],
        check=True)


def check_pair(pair):
    assert len(pair) == 2
    assert {r["label_evidence"] for r in pair} == {"verifiedTarget", "confirmedAbsent"}
    target = next(r for r in pair if r["label_evidence"] == "verifiedTarget")
    assert target["target_index"] > 0, "fixture no longer challenges first-candidate selection"


def training_args(config, output):
    return [
        "mlx_finetune.py", "--schema", "v1",
        "--profile-id", config.profile_id, "--site-id", config.site_id,
        "--snapshot", config.snapshot, "--input", config.input_path,
        "--output", output, "--batch-size", str(config.batch_size),
    ]


def check_preflight(config, sha):
    # Run the public command without site packages, even in an MLX environment.
    args = training_args(config, config.output_dir)
    command = [sys.executable, "-S", *args]
    result = run([*command, "--preflight", "--iters", str(config.iters)],
                 check=True, stdout=PIPE, text=True)
    report = json.loads(result.stdout)
    assert report["corpus_sha256"] == sha
    assert len(bytes.fromhex(report["snapshot_sha256"])) == 32
    pin = report["preflight_sha256"]
    assert len(bytes.fromhex(pin)) == 32
    assert report["records"] == 3 and report["duplicates"] == 0
    assert report["train"] == {"targets": 1, "absent": 1}
    assert report["validation"] == {"targets": 1, "absent": 0}
    assert report["max_batch_size"] == 1
    assert report["min_iters"] == report["iters"] == 2
    short = run([*command, "--preflight", "--iters", "1"], capture_output=True, text=True)
    assert short.returncode == 2 and "at least 2 iterations" in short.stderr
    # Change only the compute budget. The training entry point must stop before MLX.
    stale = run([*command, "--preflight-sha256", pin, "--iters", str(report["iters"] + 1)],
                capture_output=True, text=True)
    assert stale.returncode == 2 and not stale.stdout
    assert stale.stderr.strip() == "site training inputs differ from preflight"
    clipped = run([sys.executable, *args, "--preflight-tokens", "--max-seq-length", "32"],
                  capture_output=True, text=True)
    assert clipped.returncode == 2 and not clipped.stdout
    assert "require --max-seq-length of at least" in clipped.stderr, clipped.stderr
    assert not config.output_dir.exists()
    print("preflight:", report["train"], "validation:", report["validation"])
    print("training rejected changed iteration count before loading MLX")
    return pin


def check_batches(config, inputs):
    from mlx_lm.tuner.trainer import iterate_batches
    from mlx_lm.utils import load_tokenizer

    train, valid, longest = site_datasets(config, inputs)
    tokenizer = load_tokenizer(config.snapshot)
    for dataset, rows in ((train, inputs.training), (valid, inputs.validation)):
        answers = []
        for batch, lengths in iterate_batches(dataset, config.batch_size, config.max_seq_length):
            for tokens, (start, end) in zip(batch.tolist(), lengths.tolist(), strict=True):
                answers.append(tokenizer.decode(tokens[start:end], skip_special_tokens=True).strip())
        expected = [str(row.get("target_index", -1)) for row in rows]
        assert sorted(answers) == sorted(expected)
    assert not config.output_dir.exists()
    print(f"MLX batches verified: {len(train)} training, {len(valid)} validation, longest={longest} tokens")


def read_challenges(root, reviewed, *, pairs=5):
    # Keep these independent answers outside the reviewed corpus and all splits.
    cases = json.loads((root / "challenges.json").read_text())
    assert len(cases) == 2 * pairs and len({row["id"] for row in cases}) == pairs
    layouts = {layout(row) for row in cases}
    assert len(layouts) == len(cases) and layouts.isdisjoint(layout(row) for row in reviewed)
    for present, absent in zip(cases[::2], cases[1::2], strict=True):
        assert present["id"] == absent["id"] and present["purpose"] == absent["purpose"]
        left, right = layout(present), layout(absent)
        assert len(left) == len(right) == len(set(left)) == len(set(right)) == 5
        index = present["expected"]
        assert type(index) is int and 0 < index < len(left) and absent["expected"] == -1
        assert set(left) - set(right) == {left[index]}
    return cases


def follow_request(row):
    return ProposeRequest.from_dict({
        "purpose": row["purpose"], "intentKind": "follow", "stuck": "targetMissing",
        "context": {"candidates": row["context_candidates"]},
    })


def blocked_indices(provider, row):
    request = follow_request(row)
    blocked = []
    for index in range(len(request.context.candidates)):
        response = provider._response_for_index(request, index)
        response.validate()
        if response.confidence == 0:
            blocked.append(index)
        else:
            assert response.confidence == SELECTION_POLICY_SCORE
            assert response.action == {"kind": "clickCandidate", "index": index}
    return blocked


def verify_policy(root):
    # Enumerate possible indices after independent browser verification. Neither
    # the model nor its previous answers decide which choices get inspected.
    cases = read_challenges(root, [], pairs=11)
    provider = MlxV1Provider()
    results = []
    for row in cases:
        expected = row["expected"]
        blocked = blocked_indices(provider, row)
        assert blocked == [i for i in range(len(row["context_candidates"])) if i != expected], row["id"]
        results.append({"id": row["id"], "expected": expected, "blocked": blocked})
    assert provider._model is None
    print("policy", json.dumps(results, separators=(",", ":")))


def read_holdout(path, digest):
    # Validate the entire paired design before spending any inference budget.
    assert sha256_file(path) == digest
    cases = json.loads(path.read_bytes())
    assert len(cases) == len({task(row) for row in cases}) == 32
    families = {row["id"] for row in cases}
    assert len(families) == 4
    for family in families:
        rows = [row for row in cases if row["id"] == family]
        assert len(rows) == 8
        assert len({row["purpose"] for row in rows}) == 2
        for wording in ("direct", "paraphrase"):
            assert len({r["purpose"] for r in rows if r["wording"] == wording}) == 1
        inventories = {}
        targets = set()
        for row in rows:
            index = row["expected"]
            assert type(index) is int and -1 <= index < 4
            controls = layout(row)
            names = {name for _, name in controls}
            assert len(controls) == len(names) == 4
            assert sum(role == "link" for role, _ in controls) == (2 if row["refreshed"] else 0)
            key = row["wording"], row["refreshed"], index >= 0
            assert key not in inventories
            inventories[key] = names
            if index >= 0:
                targets.add(controls[index][1])
        assert len(targets) == 1
        for present in (True, False):
            reference = inventories["direct", False, present]
            assert all(inventories[w, r, present] == reference
                       for w in ("direct", "paraphrase") for r in (True, False))
        assert inventories["direct", False, True] - inventories["direct", False, False] == targets
    return cases


def verify_holdout(path, digest, *, suite):
    cases = read_holdout(path, digest)
    provider = MlxV1Provider()
    checks = [blocked_indices(provider, row) for row in cases]
    assert provider._model is None
    report = {"windows_sha256": digest, "model_calls": 0, "groups": {}}
    predictions = None
    if suite == "holdout" and os.environ.get("BOBBY_SELECTOR_HOLDOUT") == "base":
        snapshot = Path(os.environ["BOBBY_SELECTOR_MODEL"])
        report["snapshot_sha256"] = snapshot_digest(snapshot)
        base = challenge_results(cases, snapshot, report["snapshot_sha256"])
        predictions = base.pop("decisions")
        assert base["model_calls"] == len(predictions) == 32
        report.update(base)

    decisions = []
    by_wording = {}
    for i, (row, blocked) in enumerate(zip(cases, checks, strict=True)):
        result = {k: row[k] for k in ("id", "wording", "refreshed", "expected")}
        result["blocked"] = blocked
        # Rewording can change the ranked indices. Compare the actual controls
        # still available for the same page, including its absent version.
        key = row["id"], row["refreshed"], row["expected"] >= 0
        by_wording.setdefault(key, {})[row["wording"]] = {
            control for slot, control in enumerate(layout(row)) if slot not in blocked
        }
        if predictions is not None:
            prediction = predictions[i]
            assert (prediction["id"], prediction["expected"]) == (row["id"], row["expected"])
            raw = prediction["raw"]
            assert prediction["policy_abstained"] == (raw in (None, -1) or raw in blocked)
            result.update(prediction)
        decisions.append(result)

    report["wording_agreement"] = sum(
        pair["direct"] == pair["paraphrase"] for pair in by_wording.values()
    )
    for refreshed in (False, True):
        for wording in ("direct", "paraphrase"):
            group = [d for d in decisions if d["refreshed"] == refreshed and d["wording"] == wording]
            lost = sum(d["expected"] in d["blocked"] for d in group)
            counts = {
                "targets_retained": 4 - lost,
                "distractors_blocked": sum(len(d["blocked"]) for d in group) - lost,
                "targets_isolated": sum(
                    d["expected"] >= 0 and d["expected"] not in d["blocked"] and len(d["blocked"]) == 3
                    for d in group
                ),
                "absences_fully_blocked": sum(d["expected"] == -1 and len(d["blocked"]) == 4 for d in group),
            }
            if predictions is not None:
                counts.update(challenge_counts(group))
            name = "refreshed" if refreshed else "static"
            report["groups"][f"{name}_{wording}"] = counts
    report["decisions"] = decisions
    print(suite, json.dumps(report, separators=(",", ":")))


def challenge_results(cases, snapshot, snapshot_sha, adapter=None, digest=None):
    provider = MlxV1Provider(str(snapshot), adapter_path=str(adapter) if adapter else None)
    provider._ensure_loaded()
    assert snapshot_digest(snapshot) == snapshot_sha
    if adapter:
        assert adapter_digest(adapter) == digest
    decisions = []
    for row in cases:
        request = follow_request(row)
        start = perf_counter_ns()
        result, index = provider.propose_with_index(request)
        elapsed = (perf_counter_ns() - start) // 1000
        result.validate()
        decisions.append({
            "id": row["id"], "expected": row["expected"], "raw": index,
            "policy_abstained": result.confidence == 0, "us": elapsed,
        })
    return summarize_challenges(decisions)


def challenge_counts(decisions):
    return {
        "model_calls": len(decisions),
        "correct_targets": sum(d["expected"] >= 0 and d["raw"] == d["expected"] for d in decisions),
        "correct_absences": sum(d["expected"] == d["raw"] == -1 for d in decisions),
        "missed_targets": sum(d["expected"] >= 0 and d["raw"] == -1 for d in decisions),
        "invalid": sum(d["raw"] is None for d in decisions),
        "false_selections": sum(d["raw"] not in (None, -1, d["expected"]) for d in decisions),
        "blocked_false_selections": sum(
            d["policy_abstained"] and d["raw"] not in (None, -1, d["expected"]) for d in decisions
        ),
        "blocked_correct_targets": sum(
            d["policy_abstained"] and d["raw"] == d["expected"] >= 0 for d in decisions
        ),
    }


def summarize_challenges(decisions):
    return {
        **challenge_counts(decisions),
        "first_us": decisions[0]["us"],
        "warm_median_us": median(d["us"] for d in decisions[1:]),
        "decisions": decisions,
    }


def compare_challenges(cases, config, inputs, adapter, digest):
    args = cases, config.snapshot, inputs.snapshot_sha256
    base = challenge_results(*args)
    adapted = challenge_results(*args, adapter, digest)
    fixed, regressed = [], []
    for before, after in zip(base["decisions"], adapted["decisions"], strict=True):
        expected = before["expected"]
        if (before["raw"] == expected) != (after["raw"] == expected):
            changes = fixed if after["raw"] == expected else regressed
            changes.append([before["id"], expected])
    print("challenge", json.dumps({
        "base": base, "adapted": adapted, "fixed": fixed, "regressed": regressed,
    }, separators=(",", ":")))


def fit_and_compare(root, config, inputs, later, unseen, challenges):
    import mlx.core as mx

    assert config.iters == 2 and config.batch_size == 1
    suites = {"later": (root / "later_test.jsonl", later), "unseen": (root / "oos_test.jsonl", unseen)}
    assert len(later) + len(unseen) == 5
    with tempfile.TemporaryDirectory(dir=root) as output:
        command = [*training_args(config, output), "--iters", "2",
                   "--preflight-sha256", inputs.preflight_sha256]
        fit = run([sys.executable, *command], stdout=PIPE, text=True)
        print(fit.stdout, end="", flush=True)
        fit.check_returncode()
        adapter = Path(output) / "mlx-lora-bobby-v1"
        assert set(p.name for p in adapter.iterdir()) == {
            "metadata.json", "adapters.safetensors", "adapter_config.json",
        }
        digest = adapter_digest(adapter)
        assert f"Adapter SHA-256: {digest}" in fit.stdout
        metadata = json.loads((adapter / "metadata.json").read_text())
        assert metadata["iters"] == 2 and metadata["preflight_sha256"] == inputs.preflight_sha256
        # MLX initializes LoRA B matrices to zero. Verify a real update.
        weights = mx.load(str(adapter / "adapters.safetensors"))
        assert all(mx.all(mx.isfinite(w)).item() for w in weights.values())
        assert any(mx.any(w != 0).item() for key, w in weights.items() if key.endswith(".lora_b"))
        del weights

        replay = run([
            sys.executable, "site_shadow.py", "--model", config.model_name,
            "--snapshot", config.snapshot, "--adapter", adapter, "--adapter-sha256", digest,
            "--profile-id", config.profile_id, "--site-id", config.site_id,
            "--corpus", config.input_path, "--later", suites["later"][0],
            "--unseen", suites["unseen"][0], "--max-calls", "10",
        ], stdout=PIPE, text=True)
        print(replay.stdout, file=sys.stderr, end="")
        replay.check_returncode()
        report = json.loads(replay.stdout)
        assert report["mode"] == "offline"
        assert report["sha256"] == {
            "adapter": digest, "snapshot": inputs.snapshot_sha256,
            "training": inputs.manifest["sha256"],
            **{k: sha256_file(path) for k, (path, _) in suites.items()},
        }
        for name in ("base", "adapted"):
            for suite, (_, rows) in suites.items():
                result = report[name][suite]
                assert result["model_calls"] == len(rows)
                assert result["eligible_actions"] == (2 if suite == "later" else 0)
                metrics = result["metrics"]
                validate_metrics(metrics, rows)
                print(name, suite, "correct targets", metrics["correct"], "correct abstentions",
                      metrics["negative_abstentions"], "false selections", metrics["false_selections"])
        if challenges:
            compare_challenges(challenges, config, inputs, adapter, digest)
        assert adapter_digest(adapter) == digest
    assert not Path(output).exists()
    calls = "30" if challenges else "ten"
    print(f"two-step adapter verified, {calls} offline calls, weights discarded")


def verify(root, profile, site, expected):
    source = root / "reviewed.jsonl"
    rows, digest = read_scope(source, profile, site)
    assert digest == expected
    cutoff = next(r["timestamp"] for r in rows if r["journey"] == "return")
    split(root, source, "--later-since", cutoff)
    split(root, root / "later_train.jsonl", "--holdout", "unseen")

    config = MLXFineTuneConfig(
        input_path=root / "oos_train.jsonl", schema="v1", profile_id=profile, site_id=site,
        batch_size=1, iters=2, snapshot=Path(os.environ["BOBBY_SELECTOR_MODEL"]), output_dir=root / "models",
    )
    corpus, sha = read_scope(config.input_path, profile, site)
    pin = check_preflight(config, sha)
    inputs = check_training_inputs(config, preflight_sha256=pin)
    check_batches(config, inputs)
    train, valid = inputs.training, inputs.validation
    check_pair(train)
    assert len(valid) == 1
    # Reconstruct the same split from the input file as shadow evaluation does.
    known = trained_layouts(inputs.metadata(config), corpus, sha)
    assert known == {layout(row) for row in train}
    assert layout(valid[0]) not in known

    answers = json.loads((root / "answers.json").read_text())
    assert answers.keys() == {row["run_id"] for row in rows}

    def score(cases):
        indices = [answers[row["run_id"]] for row in cases]
        return score_indices(cases, indices, known)

    unseen, _ = read_scope(root / "oos_test.jsonl", profile, site)
    check_pair(unseen)
    assert score(unseen)["fallback_reasons"] == {"untrained_layout": 2}

    later, _ = read_scope(root / "later_test.jsonl", profile, site)
    assert len(later) == 3
    check_pair([row for row in later if layout(row) in known])
    revisit = [row for row in later if layout(row) == layout(valid[0])]
    assert len(revisit) == 1
    result = score(revisit)
    assert result["metrics"]["correct"] == 1
    assert result["eligible_actions"] == 0
    assert result["fallback_reasons"] == {"untrained_layout": 1}
    returning = score(later)
    assert returning["eligible_actions"] == 2
    assert returning["fallback_reasons"] == {"abstention": 1, "untrained_layout": 1}
    assert returning["metrics"]["correct"] == 2
    assert returning["metrics"]["negative_abstentions"] == 1
    print("reviewed=8 targets=5 absent=3 train=2 validation=1 unseen=2 later=3")
    print("validation revisit:", result["metrics"]["correct"], "correct,",
          result["eligible_actions"], "eligible, fallbacks:", result["fallback_reasons"])
    mode = os.environ.get("BOBBY_SELECTOR_FIT")
    if mode in ("1", "challenge"):
        challenges = read_challenges(root, rows) if mode == "challenge" else []
        fit_and_compare(root, config, inputs, later, unseen, challenges)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("the selector fixture requires Python assertions")
    if sys.argv[1] == "--policy":
        verify_policy(Path(sys.argv[2]))
    elif sys.argv[1] in ("--holdout", "--cart-holdout", "--variant-holdout"):
        verify_holdout(Path(sys.argv[2]), sys.argv[3], suite=sys.argv[1][2:])
    else:
        verify(Path(sys.argv[1]), *sys.argv[2:])
