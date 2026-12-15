"""Check the disposable Chromium capture from selector_capture.rs."""

import json
import os
import sys
from pathlib import Path
from subprocess import PIPE, run

from corpus_split import layout
from mlx_finetune import MLXFineTuneConfig, check_training_inputs, read_scope, site_datasets
from site_shadow import score_indices, trained_layouts


def split(root, path, flag, value):
    run([sys.executable, "oos_split.py", "--input", path, flag, value, "--out-dir", root],
        check=True)


def check_pair(pair):
    assert len(pair) == 2
    assert {r["label_evidence"] for r in pair} == {"verifiedTarget", "confirmedAbsent"}
    target = next(r for r in pair if r["label_evidence"] == "verifiedTarget")
    assert target["target_index"] > 0, "fixture no longer challenges first-candidate selection"


def check_preflight(config, sha):
    # Run the public command without site packages, even in an MLX environment.
    args = [
        "mlx_finetune.py", "--schema", "v1",
        "--profile-id", config.profile_id, "--site-id", config.site_id,
        "--snapshot", config.snapshot, "--input", config.input_path,
        "--output", config.output_dir, "--batch-size", "1",
    ]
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


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("the selector fixture requires Python assertions")
    verify(Path(sys.argv[1]), *sys.argv[2:])
