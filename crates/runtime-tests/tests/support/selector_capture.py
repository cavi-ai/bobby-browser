"""Check the disposable Chromium capture from selector_capture.rs."""

import json
import os
import sys
from pathlib import Path
from subprocess import run

from corpus_split import layout
from mlx_finetune import MLXFineTuneConfig, build_training_metadata, prepare_training, read_scope
from site_shadow import score_indices, trained_layouts


def split(root, path, flag, value):
    run([sys.executable, "oos_split.py", "--input", path, flag, value, "--out-dir", root],
        check=True)


def check_pair(pair):
    assert len(pair) == 2
    assert {r["label_evidence"] for r in pair} == {"verifiedTarget", "confirmedAbsent"}
    target = next(r for r in pair if r["label_evidence"] == "verifiedTarget")
    assert target["target_index"] > 0, "fixture no longer challenges first-candidate selection"


def verify(root, profile, site, expected):
    source = root / "reviewed.jsonl"
    rows, digest = read_scope(source, profile, site)
    assert digest == expected
    cutoff = next(r["timestamp"] for r in rows if r["journey"] == "return")
    split(root, source, "--later-since", cutoff)
    split(root, root / "later_train.jsonl", "--holdout", "unseen")

    config = MLXFineTuneConfig(
        input_path=root / "oos_train.jsonl", schema="v1", profile_id=profile, site_id=site,
        batch_size=1, snapshot=Path(os.environ["BOBBY_SELECTOR_MODEL"]),
    )
    train, valid, manifest = prepare_training(config)
    check_pair(train)
    assert len(valid) == 1
    # Reconstruct the same split from the input file as shadow evaluation does.
    corpus, sha = read_scope(config.input_path, profile, site)
    known = trained_layouts(build_training_metadata(config, manifest), corpus, sha)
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
    print("eligible=8 targets=5 absent=3 train=2 validation=1 unseen=2 later=3")
    print("validation revisit:", result["metrics"]["correct"], "correct,",
          result["eligible_actions"], "eligible, fallbacks:", result["fallback_reasons"])


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("the selector fixture requires Python assertions")
    verify(Path(sys.argv[1]), *sys.argv[2:])
