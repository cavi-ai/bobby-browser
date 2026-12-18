"""Freeze independent groups before writing MLX or out-of-sample partitions."""

from collections import defaultdict
from datetime import datetime, timezone
import hashlib
import json
import random

from corpus import normalize_corpus_example


def digest(value) -> str:
    return hashlib.sha256(json.dumps(value, separators=(",", ":"), sort_keys=True).encode()).hexdigest()


def layout(row):
    return tuple(
        (c["role"], " ".join(c["name"].casefold().split()))
        for c in row["context_candidates"]
    )


def inventory(row):
    """Order-independent split key. Repeated controls still count separately."""
    return tuple(sorted(layout(row)))


def task(row):
    # Port, screenshot, journey name and recording time do not change the decision.
    return " ".join(row["purpose"].casefold().split()), layout(row)


def deduplicate_examples(examples, schema="v1"):
    unique = {}
    for example in examples:
        row = normalize_corpus_example(example)
        key = task(row)
        if schema != "v1":
            key = (key, row["intent_kind"], row.get("stuck"))
        if key in unique:
            if unique[key].get("target_index") != row.get("target_index"):
                raise ValueError("conflicting labels for the same task and controls")
        else:
            unique[key] = row
    return list(unique.values())


def timestamp(row):
    value = row.get("timestamp")
    if not isinstance(value, str):
        raise ValueError("missing timestamp")
    try:
        stamp = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        raise ValueError("invalid timestamp") from None
    if stamp.tzinfo is None:
        raise ValueError("timestamp requires timezone")
    return stamp.astimezone(timezone.utc)


def validate_scope(rows):
    for row in rows:
        for name in ("run_id", "profile_id", "site_id"):
            if not isinstance(row.get(name), str) or not row[name].strip():
                raise ValueError(f"missing {name}")
        timestamp(row)
    if len({r["profile_id"] for r in rows}) != 1:
        raise ValueError("expected one profile per corpus")


def support(rows):
    dates = [timestamp(r) for r in rows]
    return {
        "rows": len(rows),
        "selected": [digest(r) for r in rows],
        "positives": sum(r.get("target_index") is not None for r in rows),
        "runs": len({r["run_id"] for r in rows}),
        "tasks": len({task(r) for r in rows}),
        "layouts": len({layout(r) for r in rows}),
        "unique_controls": len({c for r in rows for c in layout(r)}),
        "earliest": min(dates).isoformat(),
        "latest": max(dates).isoformat(),
    }


def split_manifest(train, test, goal, schema="v1"):
    if not train or not test:
        raise ValueError("need nonempty train and validation partitions")
    rows = train + test
    validate_scope(rows)
    deduplicate_examples(rows, schema)
    overlap = {
        name: len(set(map(key, train)) & set(map(key, test)))
        for name, key in (
            ("rows", digest), ("runs", lambda r: r["run_id"]),
            ("tasks", task), ("layouts", layout),
        )
    }
    if overlap["runs"]:
        raise ValueError("shared run across partitions")
    if goal == "later-visit":
        if max(map(timestamp, train)) >= min(map(timestamp, test)):
            raise ValueError("later visits must start after the training visits")
    elif goal in ("unseen-layout", "validation"):
        # Preserve ordered layout counts and manifest digests for existing
        # independent splits. A different ranking is not independent evidence.
        if overlap["layouts"] or not set(map(inventory, train)).isdisjoint(map(inventory, test)):
            raise ValueError("shared layout across partitions, including reordered controls")
        if goal == "unseen-layout":
            if any(not r.get("journey") for r in rows):
                raise ValueError("unnamed journey")
            if {r["journey"] for r in train} & {r["journey"] for r in test}:
                raise ValueError("shared journey across partitions")
    else:
        raise ValueError("unknown split goal")
    return {"goal": goal, "train": support(train), "test": support(test), "overlap": overlap}


def grouped_split(rows, ratio, seed, schema):
    """Connected components prevent leaks through a run that spans several layouts."""
    if not rows or not 0 < ratio < 1:
        raise ValueError("need nonempty train and validation partitions")
    validate_scope(rows)
    parents = {}

    def root(key):
        while key != parents.setdefault(key, key):
            parents[key] = parents[parents[key]]
            key = parents[key]
        return key

    for row in rows:
        parents[root(row["run_id"])] = root(inventory(row))
    components = defaultdict(list)
    for row in rows:
        components[root(row["run_id"])].append(row)
    groups = list(components.values())
    if len(groups) < 2:
        raise ValueError("need at least two independent run/layout groups")
    random.Random(seed).shuffle(groups)
    cut = max(1, min(len(groups) - 1, int(len(groups) * ratio)))
    train, valid = ([r for group in side for r in group] for side in (groups[:cut], groups[cut:]))
    # Check overlap before removing any records that bridge run groups.
    manifest = split_manifest(train, valid, "validation", schema)
    train = deduplicate_examples(train, schema)
    valid = deduplicate_examples(valid, schema)
    for name, selected in (("train", train), ("test", valid)):
        manifest[name]["selected"] = [digest(r) for r in selected]
    manifest.update({"seed": seed, "train_ratio": ratio, "groups": len(groups)})
    return train, valid, manifest
