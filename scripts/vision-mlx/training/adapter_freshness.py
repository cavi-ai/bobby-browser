#!/usr/bin/env python3
"""Adapter freshness gate: is the canonical adapter still good?

Runs the trained adapter against the standing evaluation suites and
fails when any metric drops below its floor:

  corpus (in-sample)   element accuracy + abstain recall/precision
  paraphrase probe     unambiguous-task robustness (holds the accept band)
  contrastive probe    boundary abstention: ambiguous rows must abstain,
                       disambiguated rows must resolve
  heldout (--heldout)  journeys absent from the training corpus; required
                       for a promotion assessment

Floors default to the current best adapter's measured cells; tighten
them only with a measured improvement, never to make a run pass.

    python adapter_freshness.py \
        --adapter models/v6-crowding/mlx-lora-bobby-v1 \
        --corpus data/vision-corpus-v7.jsonl

Needs MLX + the base model (this is the local/nightly tier; the CI tier
is corpus_lint.py, which needs no model). The live production-chain
control (intent_vision_collection::v1_positive_control) is the third
tier and runs with Chrome + a running proxy.
"""

import argparse
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

from selector_metrics import validate_metrics
from model_promotion import PROMOTION_FLOORS, adapter_digest, build_assessment, sha256_file

HERE = Path(__file__).parent

SUITES = {
    "corpus": {},
    "paraphrase": {"input": "data/paraphrase-probe.jsonl"},
    "contrastive": {"input": "data/contrastive-probe.jsonl"},
    "heldout": {},
}

for _suite_name, _promotion_floors in PROMOTION_FLOORS.items():
    SUITES[_suite_name]["floors"] = _promotion_floors


def run_suite(model, adapter, input_path, workdir):
    with tempfile.TemporaryDirectory(prefix="freshness-") as out_dir:
        return _evaluate(model, adapter, input_path, workdir, out_dir)


def _evaluate(model, adapter, input_path, workdir, out_dir):
    cmd = [
        sys.executable,
        str(HERE / "evaluate_adapter.py"),
        "--schema",
        "v1",
        "--model",
        model,
        "--input",
        str(input_path),
        "--output",
        out_dir,
    ]
    if adapter:
        cmd += ["--adapter", str(adapter)]
    result = subprocess.run(cmd, cwd=workdir, capture_output=True, text=True)
    if result.returncode != 0:
        print(result.stdout[-2000:])
        print(result.stderr[-2000:], file=sys.stderr)
        raise SystemExit(f"evaluation failed for {input_path}")
    return json.loads((Path(out_dir) / "adapter_evaluation.json").read_text())


def check(suite, metrics, floors):
    failures = []
    try:
        validate_metrics(metrics)
    except ValueError as error:
        failures.append(str(error))
    for metric, floor in floors.items():
        if floor is None:
            continue
        value = metrics.get(metric)
        if type(value) not in (int, float) or not 0 <= value <= 1:
            failures.append(f"{metric}: missing (floor {floor})")
        elif value < floor:
            failures.append(f"{metric}: {value:.4f} below floor {floor}")
    return failures


def write_promotion_assessment(
    adapter_dir,
    corpus_path,
    base_model,
    schema,
    metrics_by_suite,
    output_path,
    heldout_path,
    evaluated_identity=None,
):
    suites = {
        name: {
            "metrics": metrics,
            "floors": SUITES[name]["floors"],
        }
        for name, metrics in metrics_by_suite.items()
    }
    assessment = build_assessment(
        adapter_dir,
        corpus_path,
        base_model,
        schema,
        suites,
        heldout_path,
    )
    if evaluated_identity is not None:
        adapter_sha, input_sha = evaluated_identity
        if (assessment["adapter"]["sha256"] != adapter_sha
                or assessment["heldout"]["sha256"] != input_sha["heldout"]
                or assessment["corpus"]["sha256"] != input_sha["corpus"]):
            raise ValueError("assessment inputs changed since evaluation")
    output_path = Path(output_path)
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.write_text(json.dumps(assessment, sort_keys=True, indent=2) + "\n")
    os.chmod(output_path, 0o600)
    return assessment


def main():
    parser = argparse.ArgumentParser(description="Adapter freshness gate")
    parser.add_argument("--adapter", required=True, help="adapter directory (with adapter_config.json)")
    parser.add_argument("--model", default="mlx-community/Qwen2.5-7B-Instruct-4bit")
    parser.add_argument("--corpus", default="data/vision-corpus-v7.jsonl")
    parser.add_argument(
        "--heldout",
        help="held-out journey JSONL; its journeys must be absent from the training corpus",
    )
    parser.add_argument(
        "--report",
        help="write a content-bound promotion assessment after all selected suites pass",
    )
    parser.add_argument(
        "--suites",
        nargs="*",
        choices=list(SUITES),
        help="subset of suites to run (default: all; heldout needs --heldout)",
    )
    args = parser.parse_args()
    if args.suites is None:
        args.suites = [name for name in SUITES if name != "heldout" or args.heldout]
    if "heldout" in args.suites and not args.heldout:
        parser.error("the heldout suite requires --heldout")
    if args.report and not args.heldout:
        parser.error("--report requires --heldout")

    workdir = Path.cwd()
    all_failures = {}
    metrics_by_suite = {}
    inputs = {
        name: {"corpus": args.corpus, "heldout": args.heldout}.get(name) or SUITES[name]["input"]
        for name in args.suites
    }

    def identity():
        return adapter_digest(args.adapter), {name: sha256_file(path) for name, path in inputs.items()}

    started = identity()
    for name, input_path in inputs.items():
        suite = SUITES[name]
        print(f"[{name}] evaluating {input_path} ...", flush=True)
        metrics = run_suite(args.model, args.adapter, input_path, workdir)
        metrics_by_suite[name] = metrics
        failures = check(name, metrics, suite["floors"])
        summary = ", ".join(
            f"{k}={v:.4f}" if isinstance(v, float) else f"{k}={v}"
            for k, v in metrics.items()
            if k in ("element_accuracy", "abstain_recall", "abstain_precision", "abstain_rate_positive")
        )
        print(f"[{name}] {summary}")
        if failures:
            all_failures[name] = failures

    if identity() != started:
        raise SystemExit("adapter or suite data changed during evaluation")
    if all_failures:
        print("\nFRESHNESS GATE FAILED:")
        for name, failures in all_failures.items():
            for failure in failures:
                print(f"  [{name}] {failure}")
        sys.exit(1)
    if args.report:
        write_promotion_assessment(
            args.adapter,
            args.corpus,
            args.model,
            "v1",
            metrics_by_suite,
            args.report,
            args.heldout,
            evaluated_identity=started,
        )
        print(f"promotion assessment: {args.report}")
    print("\nfreshness gate: all suites pass")


if __name__ == "__main__":
    main()
