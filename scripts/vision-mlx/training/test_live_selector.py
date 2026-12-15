"""Read-only checks for destination-verified public navigation. No corpus writer."""

from collections import Counter
import json
from pathlib import Path
import sys

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from corpus import corpus_privacy_errors, label_exclusion, supervised_examples
from corpus_summary import classify
from mlx_finetune import build_v1_completion
from review_corpus import LABELS


def check_visit(visit):
    """Separate text identity, privacy projection and training eligibility."""
    controls = visit["candidates"]
    target = visit["index"]
    identity = visit["identity"]
    # Mirror the structural writer's whole-phrase ASCII comparison.
    vocabulary = {label.lower() for label in LABELS}
    phrases = [visit["purpose"], *(c["name"] for c in controls)]
    recognized = [s.strip().isascii() and s.strip().lower() in vocabulary for s in phrases]
    counts = Counter(
        visits=1, controls=len(controls), recognized_controls=sum(recognized[1:]),
        recognized_purposes=int(recognized[0]), vocabulary_ready=int(all(recognized)),
    )
    if target is None:
        assert identity == "outside"
        counts["outside"] += 1
        return counts

    # The browser verified the link independently. This row tests only the
    # label gates, and has no model response, training scope or receipt.
    row = dict(
        privacy_version=1, purpose=visit["purpose"], intent_kind="follow",
        context_candidates=controls, target_index=target, success=True,
        label_evidence="verifiedTarget",
    )
    assert identity in ("ambiguous", "unique")
    if identity == "ambiguous":
        assert visit["exclusion"] == "visionTargetAmbiguous"
        # A legacy export may have only the browser ordinal, including zero.
        if controls[target].get("ordinal") is not None:
            assert label_exclusion(row) == "ambiguous"
        row["outcome_stage"] = visit["exclusion"]
        row.pop("target_index")
    else:
        assert visit["exclusion"] is None
    reason = label_exclusion(row)
    if identity == "ambiguous":
        assert reason == "ambiguous" and "ambiguous" in classify(row)[2]
    counts[identity] += 1
    if reason == "prompt_conflict":
        counts["prompt_conflict"] += 1
    if reason or corpus_privacy_errors(row):
        assert not supervised_examples([row], "v1")
        try:
            build_v1_completion(row)
        except ValueError:
            return counts
        raise AssertionError("excluded target produced a completion")
    assert supervised_examples([row], "v1") == [row]
    assert build_v1_completion(row) == str(target)
    counts["label_and_vocabulary_ready"] += int(all(recognized))
    return counts


def main():
    visits = json.load(sys.stdin)
    assert visits
    totals = Counter(label_and_vocabulary_ready=0)
    for visit in visits:
        totals.update(check_visit(visit))
    print("corpus_quality", json.dumps(totals, sort_keys=True))


if __name__ == "__main__":
    main()
