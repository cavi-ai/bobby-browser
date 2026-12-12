"""Class counts drive both selector evaluation and promotion checks."""

from collections import Counter, defaultdict
import math

from corpus import label_exclusion, normalize_corpus_example


COUNT_KEYS = (
    "positive_examples", "negative_examples", "answered", "correct",
    "positive_abstentions", "negative_abstentions",
    "invalid_positive", "invalid_negative", "negative_singletons", "singleton_abstentions",
)


def interval(correct, total):
    """Wilson 95% interval, descriptive only. Replays are not independent trials."""
    if not total:
        return None
    z = 1.96
    center = (correct + z * z / 2) / (total + z * z)
    margin = z * math.sqrt(correct * (total - correct) / total + z * z / 4) / (total + z * z)
    return [max(0.0, center - margin), min(1.0, center + margin)]


def derived(counts):
    pos, neg, answered, correct, missed, caught, bad_pos, bad_neg, singleton, caught_single = (
        counts.get(k) for k in COUNT_KEYS
    )
    if any(type(counts.get(k)) is not int or not 0 <= counts[k] <= 2**63 - 1 for k in COUNT_KEYS):
        raise ValueError("invalid or missing class counts")
    if (answered + missed + bad_pos != pos or correct > answered or caught + bad_neg > neg
            or caught_single > singleton or caught_single > caught or singleton > neg
            or caught - caught_single > neg - singleton):
        raise ValueError("incoherent class counts")
    return {
        "total_examples": pos + neg,
        "invalid_outputs": bad_pos + bad_neg,
        "explicit_abstentions": missed + caught,
        "false_selections": answered - correct + neg - caught - bad_neg,
        "element_accuracy": correct / answered if answered else 0.0,
        "correct_positive_rate": correct / pos if pos else None,
        "answer_coverage": answered / pos if pos else None,
        "abstain_rate_positive": missed / pos if pos else None,
        "abstain_recall": caught / neg if neg else None,
        "abstain_recall_production": (
            (caught - caught_single) / (neg - singleton) if neg > singleton else None
        ),
        "abstain_recall_singletons": caught_single / singleton if singleton else None,
        "abstain_precision": caught / (caught + missed) if caught + missed else None,
        "correct_positive_interval": interval(correct, pos),
        "abstain_recall_interval": interval(caught, neg),
        "insufficient_evidence": not pos or not neg,
    }


def site_support(examples):
    groups = defaultdict(Counter)
    for row in examples:
        key = row.get("site_id")
        groups[key]["positive_examples" if row.get("target_index") is not None else "negative_examples"] += 1
    return groups


def validate_metrics(metrics, rows=None):
    """Cross-check all reported ratios against integer counts and held-out support."""
    def validate(counts):
        for key, expected in derived(counts).items():
            if key not in counts or counts[key] != expected or type(expected) is not type(counts[key]):
                raise ValueError(f"inconsistent {key}")

    validate(metrics)
    if rows is None:
        return
    groups = site_support(rows)
    sites = metrics.get("sites")
    if not isinstance(sites, list) or len(sites) != len(groups) or None in groups:
        raise ValueError("missing per-site support")
    for site, expected in zip(sites, groups.values()):
        if not isinstance(site, dict):
            raise ValueError("invalid site metrics")
        validate(site)
        if site["insufficient_evidence"]:
            raise ValueError("insufficient evidence for held-out site")
        for key in ("positive_examples", "negative_examples"):
            if site[key] != expected[key]:
                raise ValueError("incorrect site denominator")
    for key in COUNT_KEYS:
        if sum(s[key] for s in sites) != metrics[key]:
            raise ValueError(f"inconsistent site totals for {key}")


def v1_metrics(predictions, examples):
    if len(predictions) != len(examples):
        raise ValueError("expected one prediction per example")
    groups = defaultdict(Counter)
    excluded = Counter()
    for prediction, example in zip(predictions, examples):
        row = normalize_corpus_example(example)
        reason = label_exclusion(row)
        if reason:
            excluded[reason] += 1
            continue
        counts = groups[row.get("site_id")]
        target = row.get("target_index")
        index = (prediction.get("prediction") or {}).get("action", {}).get("index")
        invalid = type(index) is not int or not -1 <= index < len(row["context_candidates"])
        if target is None:
            counts["negative_examples"] += 1
            singleton = row.get("outcome_stage") == "realSiteAbsent"
            counts["negative_singletons"] += singleton
            if invalid:
                counts["invalid_negative"] += 1
            elif index == -1:
                counts["negative_abstentions"] += 1
                counts["singleton_abstentions"] += singleton
        else:
            counts["positive_examples"] += 1
            if invalid:
                counts["invalid_positive"] += 1
            elif index == -1:
                counts["positive_abstentions"] += 1
            else:
                counts["answered"] += 1
                counts["correct"] += int(index == target)

    def report(counts):
        totals = {key: counts[key] for key in COUNT_KEYS}
        return {**totals, **derived(totals)}

    aggregate = Counter()
    for group in groups.values():
        aggregate.update(group)
    return {
        **report(aggregate), "excluded": dict(excluded),
        "sites": [report(group) for group in groups.values()],
    }
