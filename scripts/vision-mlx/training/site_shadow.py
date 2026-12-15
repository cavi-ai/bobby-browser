"""Replay residual text decisions for one trusted profile and origin.

No network listener, browser access, action output or activation. The operator
pins the scope, adapter digest and local snapshot outside the recorded page.
"""

import argparse
from collections import Counter
import json
import math
from pathlib import Path
from time import perf_counter

from corpus_split import layout, split_manifest
from mlx_finetune import read_scope, snapshot_digest
from model_promotion import adapter_digest, check_training, read_adapter_metadata
from selector_metrics import v1_metrics
import selector_contract


def check_identity(metadata, model, snapshot_sha):
    if (metadata.get("schema") != "v1"
            or metadata.get("training_corpus", {}).get("prompt_version") != selector_contract.PROMPT_VERSION
            or metadata.get("base_model") != model
            or metadata.get("snapshot_sha256") != snapshot_sha):
        raise ValueError("selector schema, model or snapshot mismatch")


def trained_layouts(metadata, corpus, digest):
    return {layout(row) for row in check_training(metadata, corpus, digest)}


def prepare(args):
    corpus, sha = read_scope(args.corpus, args.profile_id, args.site_id)
    later, later_sha = read_scope(args.later, args.profile_id, args.site_id)
    unseen, unseen_sha = read_scope(args.unseen, args.profile_id, args.site_id)
    # Keep validation in the overlap checks even though it cannot qualify a
    # layout for routing. Only a later visit may repeat an earlier layout.
    split_manifest(corpus, later, "later-visit")
    split_manifest(corpus + later, unseen, "unseen-layout")
    if 2 * (len(later) + len(unseen)) > args.max_calls:
        raise ValueError("evaluation exceeds the model call budget")
    if args.adapter.is_symlink() or adapter_digest(args.adapter) != args.adapter_sha256:
        raise ValueError("expected pinned adapter bytes")
    metadata = read_adapter_metadata(args.adapter)
    base_sha = snapshot_digest(args.snapshot)
    check_identity(metadata, args.model, base_sha)
    return (
        {"later": later, "unseen": unseen},
        trained_layouts(metadata, corpus, sha),
        {"snapshot": base_sha, "adapter": args.adapter_sha256, "training": sha,
         "later": later_sha, "unseen": unseen_sha},
    )


def score_indices(cases, indices, layouts):
    """Score raw predictions separately from the first reason to decline each action."""
    observations = []
    reasons = Counter()
    eligible = 0
    for row, index in zip(cases, indices, strict=True):
        observations.append({"prediction": {"action": {"index": index}}})
        current = layout(row)
        if current not in layouts:
            reasons["untrained_layout"] += 1
            continue
        if len(set(current)) != len(current):
            reasons["ambiguous_layout"] += 1
            continue
        eligible += 1
        if type(index) is not int or not -1 <= index < len(current):
            reasons["invalid_output"] += 1
        elif index == -1:
            reasons["abstention"] += 1
        elif selector_contract.should_abstain(
            index, row["purpose"], [c["name"] for c in row["context_candidates"]],
            intent_kind=row["intent_kind"],
        ):
            reasons["conflicting_choice"] += 1
    return {
        "metrics": v1_metrics(observations, cases),
        "eligible_actions": eligible,
        "fallbacks": sum(reasons.values()),
        "fallback_reasons": dict(reasons),
    }


def evaluate(model, tokenizer, cases, layouts):
    indices = []
    times = []
    for row in cases:
        candidates = row["context_candidates"]
        prompt = selector_contract.build_prompt(row["purpose"], candidates)
        start = perf_counter()
        text = selector_contract.generate_index(model, tokenizer, prompt)
        times.append((perf_counter() - start) * 1000)
        indices.append(selector_contract.parse_index(text, len(candidates)))
    times.sort()
    return {
        **score_indices(cases, indices, layouts),
        "model_calls": len(cases),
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
