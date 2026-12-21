#!/usr/bin/env python3
"""Out-of-sample corpus split for generalization checks.

In-sample adapter metrics are memorization; the honest number is a
journey the model never saw in training. This splits the merged corpus
by journey into train/test files for exactly that:

    python oos_split.py --input data/vision-corpus-all.jsonl \
        --holdout documents --out-dir data/

    python mlx_finetune.py --schema v1 --input data/oos_train.jsonl ...
    python evaluate_adapter.py --schema v1 --input data/oos_test.jsonl \
        --adapter models/.../adapters.safetensors ...
"""

import argparse
import json
import os
from corpus import supervised_examples
from corpus_split import split_manifest, timestamp
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description="Split corpus by held-out journey")
    parser.add_argument("--input", default="data/vision-corpus-all.jsonl")
    holdout = parser.add_mutually_exclusive_group(required=True)
    holdout.add_argument("--holdout", help="unseen-layout suite by journey")
    holdout.add_argument("--later-since", help="later visits starting at this UTC timestamp")
    parser.add_argument("--out-dir", default="data")
    args = parser.parse_args()

    excluded = {}
    with open(args.input) as f:
        rows = supervised_examples((json.loads(line) for line in f if line.strip()), "v1", excluded)
    if args.later_since:
        cutoff = timestamp({"timestamp": args.later_since})
        goal = "later-visit"
        train = [r for r in rows if timestamp(r) < cutoff]
        test = [r for r in rows if timestamp(r) >= cutoff]
    else:
        goal = "unseen-layout"
        train = [r for r in rows if r.get("journey") != args.holdout]
        test = [r for r in rows if r.get("journey") == args.holdout]
    manifest = split_manifest(train, test, goal)
    manifest["excluded"] = excluded
    prefix = "later" if args.later_since else "oos"
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
    for name, part in (("train", train), ("test", test), ("manifest", [manifest])):
        path = out_dir / f"{prefix}_{name}.{'json' if name == 'manifest' else 'jsonl'}"
        with path.open("x") as f:
            os.fchmod(f.fileno(), 0o600)
            for row in part:
                f.write(json.dumps(row) + "\n")
    print(f"{goal}: {len(train)} train / {len(test)} test, exclusions: {excluded}")


if __name__ == "__main__":
    main()
