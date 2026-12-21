#!/usr/bin/env python3
"""Train a text selector from verified, independently split decisions.

See TRAINING_RECIPE.md for the capture and evaluation commands.
"""

import argparse
import hashlib
import json
import math
import re
import tempfile
import time
from dataclasses import dataclass, fields
from pathlib import Path

from adapter_artifacts import PromotionError, adapter_digest, stage_selector_adapter
from corpus import (
    corpus_privacy_errors, label_exclusion, model_response, normalize_corpus_example,
    selected_index, supervised_examples,
)
from corpus_split import deduplicate_examples, digest, grouped_split
import selector_contract


@dataclass
class MLXFineTuneConfig:
    model_name: str = "mlx-community/Qwen2.5-7B-Instruct-4bit"
    input_path: str = "data/oos_train.jsonl"
    output_dir: str = "models"
    iters: int = 300
    batch_size: int = 4
    learning_rate: float = 1e-5
    lora_rank: int = 16
    lora_alpha: float = 32.0
    lora_dropout: float = 0.05
    num_layers: int = 16
    max_seq_length: int = 1024
    steps_per_report: int = 10
    steps_per_eval: int = 100
    save_every: int = 100
    val_batches: int = 25
    seed: int = 42
    mask_prompt: bool = True
    train_ratio: float = 0.9
    schema: str = "candidate"
    snapshot: Path | None = None
    profile_id: str | None = None
    site_id: str | None = None


SYSTEM_PROMPT = (
    "You are a vision assistant for a browser automation agent called Bobby. "
    "Analyze the screenshot and return ONLY valid JSON matching this schema: "
    '{"confidence": 0.0..1.0, "action": {"kind": "click" | "typeText" | "extractValue", ...}}. '
    "Click coordinates are CSS pixels relative to the screenshot image."
)


CANDIDATE_SYSTEM_PROMPT = (
    "You are a vision assistant for a browser automation agent called Bobby. "
    "Analyze the screenshot and return ONLY valid JSON matching this schema: "
    '{"confidence": 0.0..1.0, "action": {"kind": "clickCandidate", "index": N} | '
    '{"kind": "typeIntoCandidate", "index": N} | '
    '{"kind": "extractFromCandidate", "index": N}}. '
    "The index refers to the numbered candidate list in the prompt."
)


def build_prompt(example: dict, schema: str = "candidate") -> str:
    example = normalize_corpus_example(example)
    if schema == "v1":
        return build_v1_prompt(example)
    user_text = f"purpose: {example['purpose']}\nintentKind: {example['intent_kind']}\nstuck: {example['stuck']}"
    if example.get("context_url"):
        user_text += f"\nurl: {example['context_url']}"
    candidates = example.get("context_candidates")
    if candidates:
        if schema == "candidate":
            user_text += "\ncandidates:"
            for i, c in enumerate(candidates):
                user_text += f"\n{i}: {c['role']} \"{c['name']}\""
        else:
            user_text += "\ncandidates:"
            for c in candidates:
                user_text += f"\n- {c['role']} \"{c['name']}\""
    system = CANDIDATE_SYSTEM_PROMPT if schema == "candidate" else SYSTEM_PROMPT
    return f"{system}\n\n{user_text}"


def build_v1_prompt(example: dict) -> str:
    row = normalize_corpus_example(example)
    return selector_contract.build_prompt(
        row["purpose"], row.get("context_candidates") or [],
    )


def build_v1_completion(example: dict) -> str:
    row = normalize_corpus_example(example)
    reason = label_exclusion(row)
    if reason or corpus_privacy_errors(row):
        raise ValueError(f"not supervised: {reason or 'privacy'}")
    return "-1" if row["label_evidence"] == "confirmedAbsent" else str(row["target_index"])


def build_completion(example: dict, schema: str = "candidate") -> str:
    example = normalize_corpus_example(example)
    if (
        example.get("success") is False
        and not (schema == "v1" and selected_index(example) is None)
    ):
        raise ValueError("unsuccessful corpus records are diagnostics, not supervised examples")
    if schema == "v1":
        return build_v1_completion(example)
    if schema == "candidate":
        response = model_response(example)
        confidence = response.get("confidence", 0.5)
        index = selected_index(example)
        if index is None:
            raise ValueError("candidate corpus record requires target_index")
        action = response.get("action", {})
        kind = action.get("kind", "click")
        if kind in ("typeText", "type_into_candidate", "typeIntoCandidate"):
            out_action = {"kind": "typeIntoCandidate", "index": index}
        elif kind in ("extractValue", "extract_from_candidate", "extractFromCandidate"):
            out_action = {"kind": "extractFromCandidate", "index": index}
        else:
            out_action = {"kind": "clickCandidate", "index": index}
        return json.dumps({"confidence": confidence, "action": out_action})

    response = model_response(example)
    action = response.get("action", {})
    if example.get("privacy_version") == 1 or action.get("kind") in (
        "clickCandidate",
        "typeIntoCandidate",
        "extractFromCandidate",
        "click_candidate",
        "type_into_candidate",
        "extract_from_candidate",
    ):
        raise ValueError("candidate-only corpus requires the candidate or v1 schema")
    confidence = response.get("confidence", 0.5)
    kind = action.get("kind")

    if kind == "click":
        out = {"confidence": confidence, "action": {"kind": "click", "x": action.get("x", 0.0), "y": action.get("y", 0.0)}}
    elif kind == "typeText":
        out = {"confidence": confidence, "action": {"kind": "typeText", "text": action.get("text", "")}}
    elif kind == "extractValue":
        out = {"confidence": confidence, "action": {"kind": "extractValue", "value": action.get("value", "")}}
    else:
        out = {"confidence": 0.5, "action": {"kind": "click", "x": 0.0, "y": 0.0}}
    return json.dumps(out)


def load_snapshot(path):
    """Hash the bytes once and parse only the private copy, even if the source changes."""
    digest = hashlib.sha256()
    with tempfile.TemporaryFile() as snapshot:
        with open(path, "rb") as source:
            for chunk in iter(lambda: source.read(1024 * 1024), b""):
                digest.update(chunk)
                snapshot.write(chunk)
        snapshot.seek(0)
        rows = [normalize_corpus_example(json.loads(line)) for line in snapshot if line.strip()]
    return rows, digest.hexdigest()


def load_examples(path: str, schema: str = "candidate", excluded=None) -> list:
    rows, _ = load_snapshot(path)
    for row in rows:
        errors = corpus_privacy_errors(row)
        if errors:
            raise ValueError("unsafe corpus record: " + "; ".join(errors))
    return supervised_examples(rows, schema, excluded)


def training_manifest(rows, sha256, schema, ratio, seed):
    excluded = {}
    examples = supervised_examples(rows, schema, excluded)
    if excluded.get("privacy"):
        raise ValueError("unsafe corpus record in training snapshot")
    train, valid, split = grouped_split(examples, ratio, seed, schema)
    manifest = {
        "sha256": sha256,
        "records": len(rows),
        "supervised_examples": len(train) + len(valid),
        "excluded": excluded,
        "schema": schema,
        "prompt_version": selector_contract.PROMPT_VERSION if schema == "v1" else schema + "/1",
        "split": split,
    }
    return train, valid, manifest


def build_training_metadata(config: MLXFineTuneConfig, manifest: dict) -> dict:
    return {
        "base_model": config.model_name,
        "schema": config.schema,
        "adapter_file": "adapters.safetensors",
        "training_corpus": manifest,
        "iters": config.iters,
        "batch_size": config.batch_size,
        "learning_rate": config.learning_rate,
        "lora_rank": config.lora_rank,
        "lora_alpha": config.lora_alpha,
        "lora_dropout": config.lora_dropout,
        "num_layers": config.num_layers,
        "train_examples": len(manifest["split"]["train"]["selected"]),
        "valid_examples": len(manifest["split"]["test"]["selected"]),
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "mode": "text-only LoRA (prompt carries page context; images stay on the Ollama path)",
    }


def snapshot_digest(root: Path) -> str:
    """Bind local MLX weights, config, tokenizer and chat template by content."""
    if not (root / "config.json").is_file() or not any(
        p.is_file() and p.stat().st_size for p in root.glob("*.safetensors")
    ):
        raise ValueError("expected a local MLX model snapshot")
    digest = hashlib.sha256()
    for path in sorted(p for p in root.rglob("*") if p.is_file()):
        name = path.relative_to(root).as_posix().encode()
        digest.update(len(name).to_bytes(4, "big"))
        digest.update(name)
        with path.open("rb") as file:
            digest.update(hashlib.file_digest(file, "sha256").digest())
    return digest.hexdigest()


def read_scope(path, profile_id, site_id):
    if not all(isinstance(key, str) and re.fullmatch(r"[0-9a-f]{64}", key) for key in (profile_id, site_id)):
        raise ValueError("expected trusted profile and origin digests")
    rows, sha = load_snapshot(path)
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


def prepare_training(config: MLXFineTuneConfig):
    # Validate the exact snapshot used for both partitions before importing
    # MLX or touching the output directory. General corpora remain supported.
    if config.profile_id is None and config.site_id is None:
        rows, sha256 = load_snapshot(config.input_path)
        if any(row.get("corpus_schema") == "selector/1" for row in rows):
            raise ValueError("selector/1 requires --profile-id and --site-id")
    else:
        if config.schema != "v1" or config.snapshot is None:
            raise ValueError("site training requires v1 and a pinned snapshot")
        rows, sha256 = read_scope(config.input_path, config.profile_id, config.site_id)
    return training_manifest(rows, sha256, config.schema, config.train_ratio, config.seed)


def label_counts(rows):
    # The split manifest also counts repeated visits. Only selected rows reach MLX.
    targets = sum(row["label_evidence"] == "verifiedTarget" for row in rows)
    return {"targets": targets, "absent": len(rows) - targets}


def check_site_batches(train_count, valid_count, batch_size, iters):
    # MLX shuffles full batches, leaving a partial tail out of every epoch.
    if type(batch_size) is not int or batch_size < 1 or train_count % batch_size or valid_count % batch_size:
        raise ValueError(
            f"batch size must divide both partitions ({train_count} train, {valid_count} validation, "
            f"largest common batch {math.gcd(train_count, valid_count)})"
        )
    minimum = train_count // batch_size
    if type(iters) is not int or iters < minimum:
        raise ValueError(f"need at least {minimum} iterations to cover all selected training rows")


def preflight_digest(config: MLXFineTuneConfig, manifest: dict, snapshot_sha256: str) -> str:
    # Include new training settings by default. File locations may change while
    # the reviewed bytes stay the same. Never emit the underlying scope or rows.
    settings = {
        field.name: getattr(config, field.name) for field in fields(config)
        if field.name not in {"input_path", "output_dir", "snapshot"}
    }
    return digest({
        "version": "selector-preflight/1",
        "settings": settings,
        "training_corpus": manifest,
        "snapshot_sha256": snapshot_sha256,
    })


@dataclass(frozen=True)
class TrainingInputs:
    training: list
    validation: list
    manifest: dict
    snapshot_sha256: str | None
    preflight_sha256: str | None

    def metadata(self, config: MLXFineTuneConfig) -> dict:
        metadata = build_training_metadata(config, self.manifest)
        if self.snapshot_sha256 is not None:
            metadata["snapshot_sha256"] = self.snapshot_sha256
        if self.preflight_sha256 is not None:
            metadata["preflight_sha256"] = self.preflight_sha256
        return metadata


def check_training_inputs(config: MLXFineTuneConfig, *, preflight_sha256=None) -> TrainingInputs:
    if preflight_sha256 is not None:
        if config.profile_id is None or config.site_id is None:
            raise ValueError("--preflight-sha256 requires --profile-id and --site-id")
        if not isinstance(preflight_sha256, str) or not re.fullmatch(r"[0-9a-f]{64}", preflight_sha256):
            raise ValueError("expected a lowercase SHA-256 digest for --preflight-sha256")
    training, validation, manifest = prepare_training(config)
    maximum = min(len(training), len(validation))
    if config.iters < 1:
        raise ValueError("training iterations must be positive")
    if config.site_id is not None:
        counts = label_counts(training)
        if not all(counts.values()):
            raise ValueError(
                "site training needs both verified targets and confirmed absences after splitting "
                f"(targets={counts['targets']}, absent={counts['absent']})"
            )
    if not 1 <= config.batch_size <= maximum:
        raise ValueError(f"batch size must fit both partitions after deduplication (1 to {maximum})")
    if config.site_id is not None:
        check_site_batches(len(training), len(validation), config.batch_size, config.iters)
        if config.max_seq_length < 1:
            raise ValueError("max sequence length must be positive")
    pinned = snapshot_digest(config.snapshot) if config.snapshot else None
    identity = preflight_digest(config, manifest, pinned) if config.site_id is not None else None
    if preflight_sha256 is not None and identity != preflight_sha256:
        raise ValueError("site training inputs differ from preflight")
    return TrainingInputs(training, validation, manifest, pinned, identity)


def site_preflight(config: MLXFineTuneConfig, *, preflight_sha256=None, check_tokens=False) -> dict:
    if config.profile_id is None or config.site_id is None:
        raise ValueError("site preflight requires --profile-id and --site-id")
    inputs = check_training_inputs(config, preflight_sha256=preflight_sha256)
    manifest = inputs.manifest
    report = {
        "preflight_sha256": inputs.preflight_sha256,
        "corpus_sha256": manifest["sha256"],
        "snapshot_sha256": inputs.snapshot_sha256,
        "prompt_version": manifest["prompt_version"],
        "seed": config.seed,
        "iters": config.iters,
        "batch_size": config.batch_size,
        "records": manifest["records"],
        "duplicates": manifest["records"] - manifest["supervised_examples"],
        "train": label_counts(inputs.training),
        "validation": label_counts(inputs.validation),
        "max_batch_size": math.gcd(len(inputs.training), len(inputs.validation)),
        "min_iters": len(inputs.training) // config.batch_size,
    }
    if check_tokens:
        _, _, longest = site_datasets(config, inputs)
        report["max_seq_length"] = config.max_seq_length
        report["longest_sequence"] = longest
    return report


def mlx_dataset(rows, config, tokenizer):
    from mlx_lm.tuner.datasets import CacheDataset, create_dataset

    # Use the same completion processor as the MLX JSONL loader, in memory.
    records = [
        {"prompt": build_prompt(row, config.schema), "completion": build_completion(row, config.schema)}
        for row in rows
    ]
    return CacheDataset(create_dataset(records, tokenizer, config))


class SelectorTokenError(ValueError):
    pass


def site_datasets(config: MLXFineTuneConfig, inputs: TrainingInputs):
    """Tokenize once, before loading weights. Fit uses the checked cache."""
    from mlx_lm.utils import load_config, load_tokenizer

    eos = load_config(config.snapshot).get("eos_token_id")
    tokenizer = load_tokenizer(config.snapshot, eos_token_ids=eos)
    train = mlx_dataset(inputs.training, config, tokenizer)
    valid = mlx_dataset(inputs.validation, config, tokenizer)
    longest = 0
    for dataset, rows in ((train, inputs.training), (valid, inputs.validation)):
        for i, row in enumerate(rows):
            tokens, offset = dataset[i]
            longest = max(longest, len(tokens))
            if not 0 <= offset < len(tokens):
                raise SelectorTokenError("selector example has no supervised tokens")
            if config.mask_prompt:
                answer = tokenizer.decode(tokens[offset:], skip_special_tokens=True).strip()
                if answer != build_v1_completion(row):
                    raise SelectorTokenError("tokenized selector answer differs from the reviewed label")
    if longest > config.max_seq_length:
        raise SelectorTokenError(f"selector examples require --max-seq-length of at least {longest}")
    return train, valid, longest


def run_mlx_finetune(config: MLXFineTuneConfig, *, preflight_sha256=None) -> dict:
    return _fit(config, check_training_inputs(config, preflight_sha256=preflight_sha256))


def _fit(config: MLXFineTuneConfig, inputs: TrainingInputs):
    output = Path(config.output_dir) / f"mlx-lora-bobby-{config.schema}"
    if config.schema == "v1":
        if config.snapshot and output.resolve().is_relative_to(config.snapshot.resolve()):
            raise PromotionError("choose an --output directory outside the model snapshot")
        with stage_selector_adapter(output) as work:
            metadata = _train(config, inputs, work)
        print(f"Adapter SHA-256: {adapter_digest(output)}")
    else:
        metadata = _train(config, inputs, output)
    print(f"Adapter saved: {output / 'adapters.safetensors'}")
    print(f"Metadata saved: {output / 'metadata.json'}")
    return metadata


def _train(config: MLXFineTuneConfig, inputs: TrainingInputs, output_path: Path):
    import mlx.optimizers as optim
    from mlx_lm.tuner import TrainingArgs, train
    from mlx_lm.tuner.utils import linear_to_lora_layers

    print("Excluded diagnostics:", inputs.manifest["excluded"])
    print(f"Dataset: {len(inputs.training)} train, {len(inputs.validation)} valid")
    if config.site_id is not None:
        from mlx_lm.utils import load_model

        train_ds, valid_ds, _ = site_datasets(config, inputs)
        model, _ = load_model(config.snapshot)
    else:
        from mlx_lm import load

        model, tokenizer = load(str(config.snapshot or config.model_name))
        train_ds = mlx_dataset(inputs.training, config, tokenizer)
        valid_ds = mlx_dataset(inputs.validation, config, tokenizer)

    model.freeze()
    lora_config = {
        "rank": config.lora_rank,
        "scale": config.lora_alpha,
        "dropout": config.lora_dropout,
    }
    linear_to_lora_layers(model, config.num_layers, lora_config)

    output_path.mkdir(parents=True, exist_ok=True)
    adapter_file = str(output_path / "adapters.safetensors")
    args = TrainingArgs(
        batch_size=config.batch_size,
        iters=config.iters,
        val_batches=config.val_batches,
        steps_per_report=config.steps_per_report,
        steps_per_eval=config.steps_per_eval,
        steps_per_save=config.save_every,
        max_seq_length=config.max_seq_length,
        adapter_file=adapter_file,
    )

    optimizer = optim.Adam(learning_rate=config.learning_rate)

    print(f"Training: {config.iters} iters, LoRA rank {config.lora_rank}, "
          f"{config.num_layers} layers, lr {config.learning_rate}")
    train(
        model=model,
        optimizer=optimizer,
        train_dataset=train_ds,
        val_dataset=valid_ds,
        args=args,
    )

    if inputs.snapshot_sha256 and snapshot_digest(config.snapshot) != inputs.snapshot_sha256:
        raise ValueError("base snapshot changed during training")
    metadata = inputs.metadata(config)
    (output_path / "metadata.json").write_text(json.dumps(metadata, indent=2))

    # mlx_lm.load(adapter_path=...) requires adapter_config.json beside
    # the weights; without it the serving path (v1_provider) cannot load
    # the adapter at all. Write it at training time, not by hand later.
    adapter_config = {
        "fine_tune_type": "lora",
        "num_layers": config.num_layers,
        "lora_parameters": {
            "rank": config.lora_rank,
            "scale": config.lora_alpha,
            "dropout": config.lora_dropout,
        },
    }
    (output_path / "adapter_config.json").write_text(json.dumps(adapter_config, indent=2))
    return metadata


def main():
    parser = argparse.ArgumentParser(description="Bobby MLX LoRA fine-tuning")
    parser.add_argument("--preflight", action="store_true",
                        help="Check scoped v1 inputs and print JSON without loading MLX or training")
    parser.add_argument("--preflight-tokens", action="store_true",
                        help="Also verify MLX token lengths and labels without loading model weights or training")
    parser.add_argument("--preflight-sha256",
                        help="Require the exact reviewed site inputs and settings before training")
    parser.add_argument("--snapshot", type=Path, help="Pinned local MLX snapshot for offline shadow evaluation")
    parser.add_argument("--profile-id", help="Trusted profile digest for a site selector, paired with --site-id")
    parser.add_argument("--site-id", help="Trusted origin digest for a site selector, paired with --profile-id")
    parser.add_argument("--model", default="mlx-community/Qwen2.5-7B-Instruct-4bit", help="MLX model (HF repo or local path)")
    parser.add_argument("--input", required=True, help="Reviewed training partition JSONL")
    parser.add_argument("--output", default="models", help="Output directory")
    parser.add_argument("--iters", type=int, default=300, help="Training iterations")
    parser.add_argument("--batch-size", type=int, default=4, help="Batch size")
    parser.add_argument("--lr", type=float, default=1e-5, help="Learning rate")
    parser.add_argument("--lora-rank", type=int, default=16, help="LoRA rank")
    parser.add_argument("--lora-alpha", type=float, default=32.0, help="LoRA alpha (scale)")
    parser.add_argument("--lora-dropout", type=float, default=0.05, help="LoRA dropout")
    parser.add_argument("--num-layers", type=int, default=16, help="Number of trailing layers to convert to LoRA")
    parser.add_argument("--max-seq-length", type=int, default=1024, help="Max sequence length")
    parser.add_argument("--seed", type=int, default=42, help="Shuffle seed")
    parser.add_argument("--schema", choices=["coords", "candidate", "v1"], default="candidate", help="Output schema: candidate-index classification, x,y regression, or v1 index")
    args = parser.parse_args()

    config = MLXFineTuneConfig(
        model_name=args.model,
        snapshot=args.snapshot,
        profile_id=args.profile_id,
        site_id=args.site_id,
        input_path=args.input,
        output_dir=args.output,
        iters=args.iters,
        batch_size=args.batch_size,
        learning_rate=args.lr,
        lora_rank=args.lora_rank,
        lora_alpha=args.lora_alpha,
        lora_dropout=args.lora_dropout,
        num_layers=args.num_layers,
        max_seq_length=args.max_seq_length,
        seed=args.seed,
        schema=args.schema,
    )
    try:
        if args.preflight or args.preflight_tokens:
            print(json.dumps(site_preflight(config, preflight_sha256=args.preflight_sha256,
                                            check_tokens=args.preflight_tokens)))
            return
        inputs = check_training_inputs(config, preflight_sha256=args.preflight_sha256)
    except ImportError:
        parser.exit(2, "Token preflight requires the MLX training environment\n")
    except OSError:
        parser.exit(2, "Unable to read the training corpus or local snapshot\n")
    except (UnicodeError, json.JSONDecodeError, RecursionError, OverflowError):
        parser.exit(2, "Invalid training record\n")
    except ValueError as error:
        parser.exit(2, f"{error}\n")
    try:
        _fit(config, inputs)
    except (SelectorTokenError, PromotionError) as error:
        parser.exit(2, f"{error}\n")


if __name__ == "__main__":
    main()
