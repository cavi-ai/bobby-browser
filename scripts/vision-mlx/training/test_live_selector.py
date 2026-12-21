"""Read-only checks for destination-verified public navigation. No corpus writer."""

from collections import Counter
import json
from pathlib import Path
import sys

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from corpus import ACTIONABLE_ROLES, corpus_privacy_errors, label_exclusion, supervised_examples
from corpus_summary import classify
from mlx_finetune import build_v1_completion
from review_corpus import approved_label


def check_visit(visit, source):
    """Separate text identity, privacy projection and training eligibility."""
    controls = visit[source]["candidates"]
    target = visit[source]["index"]
    identity = visit[source]["identity"]
    # The Rust writer already canonicalized or redacted every phrase.
    assert 0 < len(controls) <= 5
    recognized = [approved_label(visit["purpose"])]
    recognized.extend(approved_label(c["name"], c["role"]) for c in controls)
    assert recognized[0] or visit["purpose"] == "[redacted]"
    assert all(ok or c["name"] == "[redacted]" for ok, c in zip(recognized[1:], controls))
    distinct = {(c["role"], c["name"]) for c, ok in zip(controls, recognized[1:]) if ok}
    counts = Counter(
        visits=1, controls=len(controls), recognized_controls=sum(recognized[1:]),
        distinct_recognized_controls=len(distinct),
        recognized_purposes=int(recognized[0]), vocabulary_ready=int(all(recognized)),
    )
    if source in ("links", "destinations"):
        assert all(c["role"] == "link" for c in controls)
        counts["distinct_destinations"] = visit[source]["distinct_destinations"]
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
        if all(recognized) and controls[target].get("ordinal") is not None:
            assert label_exclusion(row) == "ambiguous"
        row["outcome_stage"] = visit["exclusion"]
        row.pop("target_index")
    else:
        assert visit["exclusion"] is None
    reason = label_exclusion(row)
    if not all(recognized):
        if reason == "invalid_control":
            assert any(c["role"] not in ACTIONABLE_ROLES for c in controls)
        else:
            assert reason in ("redacted_control", "redacted_purpose")
    elif identity == "ambiguous":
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
    if not __debug__:
        raise RuntimeError("live checks require assertions")
    visits = json.load(sys.stdin)
    assert visits
    inventory = Counter(visits=len(visits))
    for visit in visits:
        observed = visit["inventory"]
        assert set(observed) == {"controls", "recognized_controls", "recognized_unique_controls"}
        assert 0 <= observed["recognized_unique_controls"] <= observed["recognized_controls"] <= observed["controls"]
        inventory.update(observed)
        original, grouped = visit["semantic"], visit["grouped"]
        if original["index"] is not None:
            # A repeated label can move earlier but cannot acquire an identity.
            assert grouped["identity"] == original["identity"]
            assert grouped["index"] <= original["index"]
            if original["identity"] == "unique":
                selected = original["candidates"][original["index"]]
                assert grouped["candidates"][grouped["index"]] == selected
        links, destinations = visit["links"], visit["destinations"]
        assert 0 <= links["distinct_destinations"] <= len(links["candidates"])
        assert links["distinct_destinations"] <= destinations["distinct_destinations"]
        assert destinations["distinct_destinations"] == len(destinations["candidates"])
        assert destinations["index"] == 0
        if links["index"] is None:
            assert links["distinct_destinations"] == 0
        else:
            # Removing a URL-less sibling must never remove its ambiguity.
            assert links["distinct_destinations"] > 0
            assert links["identity"] == destinations["identity"]
            assert links["candidates"][links["index"]] == destinations["candidates"][0]
    print("corpus_inventory", json.dumps(inventory, sort_keys=True))
    for source, report in (
        ("semantic", "corpus_quality"),
        ("grouped", "corpus_grouped_quality"),
        ("links", "corpus_link_quality"),
        ("destinations", "corpus_destination_quality"),
    ):
        totals = Counter(label_and_vocabulary_ready=0)
        for visit in visits:
            counts = check_visit(visit, source)
            assert counts["controls"] <= visit["inventory"]["controls"]
            assert counts["recognized_controls"] <= visit["inventory"]["recognized_controls"]
            totals.update(counts)
        print(report, json.dumps(totals, sort_keys=True))


if __name__ == "__main__":
    main()
