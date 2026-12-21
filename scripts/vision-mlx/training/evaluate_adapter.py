#!/usr/bin/env python3
"""
Evaluate a Bobby MLX LoRA adapter against ground-truth training data.

Generates predictions with a base MLX model plus optional adapter weights,
parses each output as Bobby's action JSON, and scores with the same
VisionEvaluator the Ollama path uses (action accuracy, coordinate MAE,
journey success rates, confidence calibration).

Usage:
    python evaluate_adapter.py \
        --model mlx-community/Qwen2.5-7B-Instruct-4bit \
        --adapter models/mlx-lora-bobby/adapters.safetensors \
        --input data/training_data.jsonl \
        --output models/mlx-lora-bobby/

    # Base-model baseline (no adapter):
    python evaluate_adapter.py --model mlx-community/Qwen2.5-7B-Instruct-4bit \
        --input data/training_data.jsonl
"""

import argparse
import json
import math
import sys
import time
from pathlib import Path

VISION_MLX_DIR = Path(__file__).resolve().parents[1]
if str(VISION_MLX_DIR) not in sys.path:
    sys.path.insert(0, str(VISION_MLX_DIR))

from candidate_action_contract import (
    CANDIDATE_ACTION_KINDS,
    LEGACY_ACTION_BY_CANDIDATE,
    SNAKE_CASE_CANDIDATE_KINDS,
)

import selector_contract
from selector_contract import parse_index as parse_v1_response
from selector_metrics import v1_metrics
from mlx_finetune import (
    build_completion,
    build_prompt,
    normalize_corpus_example,
    supervised_examples,
)

SUPPORTED_ACTION_KINDS = {
    "click",
    "typeText",
    "extractValue",
    *CANDIDATE_ACTION_KINDS,
}


def finite_number(value) -> bool:
    return (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and math.isfinite(value)
    )


def parse_prediction(text: str) -> dict | None:
    """Extract Bobby action JSON from generated text."""
    content = text.strip()
    if content.startswith("```json"):
        content = content[7:]
    if content.startswith("```"):
        content = content[3:]
    content = content.strip().rstrip("```").strip()

    start = content.find("{")
    end = content.rfind("}")
    if start == -1 or end == -1 or end <= start:
        return None
    try:
        parsed = json.loads(content[start : end + 1])
    except json.JSONDecodeError:
        return None
    if not isinstance(parsed, dict) or not isinstance(parsed.get("action"), dict):
        return None
    action = parsed["action"]
    if action.get("kind") not in SUPPORTED_ACTION_KINDS:
        return None
    if action.get("kind") == "click" and not (
        finite_number(action.get("x")) and finite_number(action.get("y"))
    ):
        return None
    if "confidence" in parsed and not finite_number(parsed["confidence"]):
        return None
    return parsed


def generate_predictions(model, tokenizer, examples: list, max_tokens: int, schema: str = "candidate") -> list:
    examples = supervised_examples(examples, schema)
    if schema != "v1":
        from mlx_lm.generate import generate

    predictions = []
    for i, example in enumerate(examples):
        start = time.time()
        prompt = build_prompt(example, schema)
        try:
            if schema == "v1":
                output = selector_contract.generate_index(model, tokenizer, prompt)
                n = len(example.get("context_candidates") or [])
                index = parse_v1_response(output, n)
                prediction = None if index is None else {"action": {"kind": "v1", "index": index}}
            else:
                text = tokenizer.apply_chat_template(
                    [{"role": "user", "content": prompt}], tokenize=False, add_generation_prompt=True,
                )
                output = generate(model, tokenizer, prompt=text, max_tokens=max_tokens, verbose=False)
                prediction = parse_prediction(output)
        except Exception as e:
            print(f"  Error on example {i}: {type(e).__name__}")
            prediction = None
        predictions.append({
            "example_idx": i,
            "journey": example.get("journey", ""),
            "step": example.get("step", ""),
            "success": example.get("success", False),
            "prediction": prediction,
            "target": build_completion(example, schema),
            "elapsed": time.time() - start,
        })
        if (i + 1) % 10 == 0:
            print(f"  Generated {i + 1}/{len(examples)}")
    return predictions


def target_bbox(example: dict) -> dict | None:
    example = normalize_corpus_example(example)
    idx = example.get("target_index")
    candidates = example.get("context_candidates") or []
    if idx is None or idx >= len(candidates):
        return None
    return candidates[idx].get("bbox")


def point_in_bbox(x: float, y: float, bbox: dict) -> bool:
    if not finite_number(x) or not finite_number(y):
        return False
    return bbox["x"] <= x <= bbox["x"] + bbox["w"] and bbox["y"] <= y <= bbox["y"] + bbox["h"]


def element_accuracy(predictions: list, examples: list) -> dict:
    """Score target selection, payload, and full-action correctness separately.

    candidate kinds (clickCandidate/typeIntoCandidate/extractFromCandidate):
        index == target_index
    coords click: predicted (x, y) inside the target candidate's bbox
    coords typeText: the sole textbox is implied; text is scored as payload
    coords extractValue: the returned value identifies the unique target and payload
    """
    examples = [normalize_corpus_example(example) for example in examples]
    scored = 0
    correct = 0
    content_scored = 0
    content_correct = 0
    fully_correct = 0
    for p, e in zip(predictions, examples):
        pred = p.get("prediction")
        if pred is None:
            continue
        action = pred.get("action", {})
        kind = action.get("kind")
        target = e.get("targetIndex", e.get("target_index"))
        target_action = e.get("modelResponse", e.get("model_response", {})).get("action", {})
        expected_kind = target_action.get("kind")
        canonicalize = lambda value: LEGACY_ACTION_BY_CANDIDATE.get(
            SNAKE_CASE_CANDIDATE_KINDS.get(value, value), value
        )
        canonical_kind = canonicalize(kind)
        expected_kind = canonicalize(expected_kind)

        if kind in (
            *CANDIDATE_ACTION_KINDS,
            *SNAKE_CASE_CANDIDATE_KINDS,
            "click",
            "typeText",
            "extractValue",
        ) and canonical_kind != expected_kind:
            scored += 1
            continue

        target_correct = False
        payload_required = False
        payload_correct = False
        if kind in CANDIDATE_ACTION_KINDS or kind in SNAKE_CASE_CANDIDATE_KINDS:
            if target is None:
                continue
            scored += 1
            target_correct = action.get("index") == target
        elif kind == "click":
            bbox = target_bbox(e)
            if bbox is None:
                continue
            scored += 1
            target_correct = point_in_bbox(action.get("x", -1), action.get("y", -1), bbox)
        elif kind == "typeText":
            scored += 1
            target_correct = True  # the generated purpose names the sole textbox
            payload_required = True
            payload_correct = action.get("text") == target_action.get("text")
        elif kind == "extractValue":
            scored += 1
            target_correct = action.get("value") == target_action.get("value")
            payload_required = True
            payload_correct = target_correct
        else:
            continue

        if target_correct:
            correct += 1
        if payload_required:
            content_scored += 1
            if payload_correct:
                content_correct += 1
        if target_correct and (not payload_required or payload_correct):
            fully_correct += 1

    return {
        "scored": scored,
        "correct": correct,
        "element_accuracy": correct / scored if scored else 0.0,
        "content_scored": content_scored,
        "content_correct": content_correct,
        "content_accuracy": content_correct / content_scored if content_scored else 0.0,
        "fully_correct": fully_correct,
        "fully_correct_accuracy": fully_correct / scored if scored else 0.0,
    }


def is_correct(pred: dict | None, e: dict) -> bool | None:
    """Per-item element correctness. None = unscored (unparsed or untargeted)."""
    if pred is None:
        return None
    action = pred.get("action", {})
    kind = action.get("kind")
    target = e.get("target_index")
    target_action = e.get("model_response", {}).get("action", {})

    if kind in CANDIDATE_ACTION_KINDS:
        if target is None:
            return None
        return action.get("index") == target
    if kind == "click":
        bbox = target_bbox(e)
        if bbox is None:
            return None
        return point_in_bbox(action.get("x", -1), action.get("y", -1), bbox)
    if kind == "typeText":
        return action.get("text") == target_action.get("text")
    if kind == "extractValue":
        return action.get("value") == target_action.get("value")
    return None


def calibration_metrics(predictions: list, examples: list) -> dict:
    """Confidence-vs-correctness analysis for the routing claim: does gating
    low-confidence predictions raise accuracy on the kept set?

    - ece: expected calibration error over 10 bins
    - selective: accuracy/coverage at each confidence threshold
    - separation: mean confidence of correct vs incorrect predictions
    """
    examples = [normalize_corpus_example(example) for example in examples]
    pairs = []
    for p, e in zip(predictions, examples):
        pred = p.get("prediction")
        correct = is_correct(pred, e)
        if correct is None:
            continue
        confidence = pred.get("confidence", 0.5)
        pairs.append((confidence, correct))

    if not pairs:
        return {"ece": 0.0, "selective": [], "separation": {}, "scored": 0}

    bins: list[list[tuple[float, bool]]] = [[] for _ in range(10)]
    for confidence, correct in pairs:
        bins[min(int(confidence * 10), 9)].append((confidence, correct))
    ece = 0.0
    for bucket in bins:
        if not bucket:
            continue
        acc = sum(1 for _, c in bucket if c) / len(bucket)
        conf = sum(c for c, _ in bucket) / len(bucket)
        ece += (len(bucket) / len(pairs)) * abs(acc - conf)

    selective = []
    for threshold in (0.5, 0.6, 0.7, 0.8, 0.85, 0.9, 0.95):
        kept = [(c, ok) for c, ok in pairs if c >= threshold]
        if kept:
            acc = sum(1 for _, ok in kept if ok) / len(kept)
            selective.append({
                "threshold": threshold,
                "coverage": len(kept) / len(pairs),
                "accuracy": acc,
            })

    correct_confs = [c for c, ok in pairs if ok]
    incorrect_confs = [c for c, ok in pairs if not ok]
    separation = {
        "correct_mean": sum(correct_confs) / len(correct_confs) if correct_confs else None,
        "incorrect_mean": sum(incorrect_confs) / len(incorrect_confs) if incorrect_confs else None,
        "incorrect_count": len(incorrect_confs),
    }

    return {"ece": ece, "selective": selective, "separation": separation, "scored": len(pairs)}


def main():
    parser = argparse.ArgumentParser(description="Evaluate Bobby MLX LoRA adapter")
    parser.add_argument("--model", required=True, help="Base MLX model (HF repo or local path)")
    parser.add_argument("--adapter", default=None, help="Adapter .safetensors (omit for base-model baseline)")
    parser.add_argument("--input", default="data/training_data.jsonl", help="Eval data JSONL")
    parser.add_argument("--output", default=None, help="Directory for predictions/results (default: alongside adapter or cwd)")
    parser.add_argument("--limit", type=int, default=None, help="Evaluate only the first N examples")
    parser.add_argument("--max-tokens", type=int, default=256, help="Max generation tokens")
    parser.add_argument("--lora-rank", type=int, default=16, help="LoRA rank used at training time")
    parser.add_argument("--lora-alpha", type=float, default=32.0, help="LoRA alpha used at training time")
    parser.add_argument("--num-layers", type=int, default=16, help="Trailing LoRA layers used at training time")
    parser.add_argument("--schema", choices=["coords", "candidate", "v1"], default="candidate", help="Output schema the model was trained with")
    args = parser.parse_args()

    from fine_tune_vision import FineTuneConfig, VisionEvaluator

    excluded = {}
    with open(args.input) as f:
        examples = supervised_examples((json.loads(line) for line in f if line.strip()), args.schema, excluded)
    print("Excluded diagnostics:", excluded)
    if not examples:
        raise SystemExit("no eligible evaluation examples")
    if args.limit:
        examples = examples[: args.limit]
    print(f"Evaluating {len(examples)} examples on {args.model}"
          + (f" + adapter {args.adapter}" if args.adapter else " (base, no adapter)"))

    if args.schema == "v1":
        model, tokenizer = selector_contract.load_model(args.model, args.adapter)
    else:
        from mlx_lm import load
        model, tokenizer = load(args.model)
        if args.adapter:
            from mlx_lm.tuner.utils import linear_to_lora_layers

            model.freeze()
            linear_to_lora_layers(
                model,
                args.num_layers,
                {"rank": args.lora_rank, "scale": args.lora_alpha, "dropout": 0.0},
            )
            model.load_weights(args.adapter, strict=False)

    predictions = generate_predictions(model, tokenizer, examples, args.max_tokens, args.schema)

    if args.schema == "v1":
        results = v1_metrics(predictions, examples)
        results["excluded"] = excluded
        print("\n=== V1 Evaluation ===")
        print(f"Examples: {results['total_examples']} "
              f"({results['positive_examples']} positive, {results['negative_examples']} negative)")
        print(f"Element accuracy (answered): {results['element_accuracy']:.2%} "
              f"on {results['answered']} answered")
        if results["positive_examples"]:
            print(f"Correct over all positives: {results['correct_positive_rate']:.2%}")
            print(f"Answer coverage: {results['answer_coverage']:.2%}")
            print(f"Abstain rate on positives: {results['abstain_rate_positive']:.2%}")
        print(f"Invalid outputs: {results['invalid_outputs']}")
        if results["abstain_recall"] is not None:
            print(f"Abstain recall (negatives caught): {results['abstain_recall']:.2%}")
        if results["abstain_precision"] is not None:
            print(f"Abstain precision: {results['abstain_precision']:.2%}")
    else:
        evaluator = VisionEvaluator(FineTuneConfig())
        results = evaluator.evaluate_predictions(predictions)
        results["element"] = element_accuracy(predictions, examples)
        results["calibration"] = calibration_metrics(predictions, examples)

    print("\n=== Evaluation Results ===")
    if args.schema == "v1":
        pass
    else:
        print(f"Total examples: {results['total_examples']}")
        print(f"Successful predictions: {results['successful_predictions']}")
        print(f"Action accuracy: {results['action_accuracy']:.2%}")
        print(f"Coordinate accuracy (within 10px): {results['coord_accuracy_10px']:.2%}")
        print(f"Coordinate accuracy (within 50px): {results['coord_accuracy_50px']:.2%}")
        print(f"Coordinate MAE: {results['coord_mae']:.2f}")
        print(f"Avg confidence: {results['avg_confidence']:.4f}")
        print(f"Element accuracy (correct target selected): "
              f"{results['element']['correct']}/{results['element']['scored']} "
              f"= {results['element']['element_accuracy']:.2%}")
        if results["element"]["content_scored"]:
            print(f"Content accuracy (text/value match): "
                  f"{results['element']['content_correct']}/{results['element']['content_scored']} "
                  f"= {results['element']['content_accuracy']:.2%}")
        print(f"Fully correct actions: "
              f"{results['element']['fully_correct']}/{results['element']['scored']} "
              f"= {results['element']['fully_correct_accuracy']:.2%}")
        cal = results["calibration"]
        if cal["scored"]:
            print(f"\nCalibration (ECE): {cal['ece']:.4f}")
            sep = cal["separation"]
            if sep.get("incorrect_count"):
                print(f"Confidence: correct mean {sep['correct_mean']:.3f} vs "
                      f"incorrect mean {sep['incorrect_mean']:.3f} "
                      f"({sep['incorrect_count']} errors)")
            print("Selective accuracy (confidence gate):")
            for row in cal["selective"]:
                print(f"  >= {row['threshold']:.2f}: {row['accuracy']:.2%} accurate "
                      f"on {row['coverage']:.0%} coverage")
        print("\nJourney success rates:")
        for journey, rate in results["journey_success_rates"].items():
            print(f"  {journey}: {rate:.2%}")

    out_dir = Path(args.output) if args.output else (
        Path(args.adapter).parent if args.adapter else Path(".")
    )
    out_dir.mkdir(parents=True, exist_ok=True)
    label = "adapter" if args.adapter else "base"

    pred_path = out_dir / f"{label}_predictions.jsonl"
    with open(pred_path, "w") as f:
        for p in predictions:
            f.write(json.dumps(p) + "\n")

    results_path = out_dir / f"{label}_evaluation.json"
    results_path.write_text(json.dumps(results, indent=2))
    print(f"\nPredictions: {pred_path}")
    print(f"Results: {results_path}")


if __name__ == "__main__":
    main()
