"""Replay residual text decisions for one trusted profile and origin.

No network listener, browser access, action output or activation. The operator
pins the scope, adapter digest and local snapshot outside the recorded page.
"""

import argparse
import json
import math
from pathlib import Path
import re
from time import perf_counter

from corpus import supervised_examples
from corpus_split import layout, split_manifest
from mlx_finetune import load_snapshot, snapshot_digest
from model_promotion import adapter_digest, check_training, read_adapter_metadata
from selector_metrics import v1_metrics
import selector_contract


def read_scope(path, profile_id, site_id):
    rows, sha = load_snapshot(path)
    if not all(re.fullmatch(r"[0-9a-f]{64}", key) for key in (profile_id, site_id)):
        raise ValueError("expected trusted profile and origin digests")
    if not rows or len(supervised_examples(rows, "v1")) != len(rows):
        raise ValueError("expected independently labelled selector decisions")
    for row in rows:
        if (row.get("profile_id"), row.get("site_id")) != (profile_id, site_id):
            raise ValueError("record outside the authorized profile or origin")
        if row.get("corpus_schema") != "selector/1" or any(
            k in row for k in ("imageB64", "image_b64", "context_url", "context")
        ):
            raise ValueError("expected image-free selector/1 data")
        if row.get("stuck") not in ("targetMissing", "targetAmbiguous"):
            raise ValueError("only unresolved controls qualify")
    return rows, sha


def check_identity(metadata, model, snapshot_sha):
    if (metadata.get("schema") != "v1"
            or metadata.get("training_corpus", {}).get("prompt_version") != selector_contract.PROMPT_VERSION
            or metadata.get("base_model") != model
            or metadata.get("snapshot_sha256") != snapshot_sha):
        raise ValueError("selector schema, model or snapshot mismatch")


def prepare(args):
    train, sha = read_scope(args.corpus, args.profile_id, args.site_id)
    later, later_sha = read_scope(args.later, args.profile_id, args.site_id)
    unseen, unseen_sha = read_scope(args.unseen, args.profile_id, args.site_id)
    # Later may revisit a known layout. The unseen suite must be independent
    # of both training and the later-visit comparison.
    split_manifest(train, later, "later-visit")
    split_manifest(train + later, unseen, "unseen-layout")
    if 2 * (len(later) + len(unseen)) > args.max_calls:
        raise ValueError("evaluation exceeds the model call budget")
    if args.adapter.is_symlink() or adapter_digest(args.adapter) != args.adapter_sha256:
        raise ValueError("expected pinned adapter bytes")
    metadata = read_adapter_metadata(args.adapter)
    base_sha = snapshot_digest(args.snapshot)
    check_identity(metadata, args.model, base_sha)
    check_training(metadata, train, sha)
    return (
        {"later": later, "unseen": unseen},
        {layout(row) for row in train},
        {"snapshot": base_sha, "adapter": args.adapter_sha256, "training": sha,
         "later": later_sha, "unseen": unseen_sha},
    )


def evaluate(model, tokenizer, cases, layouts):
    observations = []
    times = []
    eligible = fallbacks = 0
    for row in cases:
        candidates = row["context_candidates"]
        prompt = selector_contract.build_prompt(row["purpose"], candidates)
        start = perf_counter()
        text = selector_contract.generate_index(model, tokenizer, prompt)
        times.append((perf_counter() - start) * 1000)
        index = selector_contract.parse_index(text, len(candidates))
        # Measure generalization offline, including unseen layouts. Never
        # count a drifted layout or ambiguous control as a routable decision.
        current = layout(row)
        if current in layouts and len(set(current)) == len(current):
            eligible += 1
            if index is None or index < 0:
                fallbacks += 1
        observations.append({"prediction": {"action": {"index": index}}})
    times.sort()
    return {
        "metrics": v1_metrics(observations, cases),
        "model_calls": len(cases),
        "eligible_actions": eligible,
        "fallbacks": len(cases) - eligible + fallbacks,
        "p50_ms": times[math.ceil(.50 * len(times)) - 1],
        "p95_ms": times[math.ceil(.95 * len(times)) - 1],
    }


def run(args):
    suites, layouts, hashes = prepare(args)
    report = {"mode": "offline", "sha256": hashes}
    for name, adapter in (("base", None), ("adapted", args.adapter)):
        start = perf_counter()
        model, tokenizer = selector_contract.load_model(str(args.snapshot), adapter)
        elapsed = perf_counter() - start
        if (snapshot_digest(args.snapshot) != hashes["snapshot"]
                or (adapter and adapter_digest(adapter) != hashes["adapter"])):
            raise ValueError("model files changed during load")
        report[name] = {"load_seconds": elapsed}
        for suite, cases in suites.items():
            report[name][suite] = evaluate(model, tokenizer, cases, layouts)
        del model, tokenizer
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("snapshot", "adapter", "corpus", "later", "unseen"):
        parser.add_argument("--" + name, type=Path, required=True)
    for name in ("profile-id", "site-id", "model", "adapter-sha256"):
        parser.add_argument("--" + name, required=True)
    parser.add_argument("--max-calls", type=int, required=True)
    print(json.dumps(run(parser.parse_args()), indent=2))


if __name__ == "__main__":
    main()
