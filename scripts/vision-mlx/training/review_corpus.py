"""Index a frozen selector capture or join independent, private outcome receipts."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import tempfile

from corpus import (
    ACTIONABLE_ROLES, CANDIDATE_ACTION_BY_INTENT, corpus_privacy_errors,
    label_exclusion, normalize_corpus_example,
)
from corpus_split import deduplicate_examples, timestamp
from mlx_finetune import read_scope

DIGEST = re.compile(r"[a-f0-9]{64}")
CAPTURE_FIELDS = set("""
    corpusSchema privacyVersion runId profileId siteId timestamp purpose intentKind
    stuck contextCandidates modelResponse success journey step outcomeStage
""".split())
RECEIPT_FIELDS = set("""
    captureSha256 line recordSha256 runId evidenceSha256 journey labelEvidence
""".split())


class ReviewError(ValueError):
    """Only fixed diagnostics and physical line numbers may reach stderr."""


def require(condition, message):
    if not condition:
        raise ReviewError(message)


def unique_object(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs), "duplicate JSON key")
    return obj


def load_vocabulary():
    path = Path(__file__).resolve().parents[1] / "selector_labels.json"
    groups = json.loads(path.read_bytes(), object_pairs_hook=unique_object)
    require(isinstance(groups, dict) and groups.keys() == {"common", "link", "button", "purpose"},
            "invalid selector vocabulary groups")
    seen = set()
    for phrases in groups.values():
        require(isinstance(phrases, list), "expected selector phrases")
        for phrase in phrases:
            require(isinstance(phrase, str) and re.fullmatch(r"[A-Za-z &]{1,64}", phrase)
                    and phrase == phrase.strip() and phrase.lower() not in seen,
                    "invalid or repeated selector phrase")
            seen.add(phrase.lower())
    return {group: frozenset(phrases) for group, phrases in groups.items()}


VOCABULARY = load_vocabulary()
LABELS = VOCABULARY["common"]


def approved_label(value, role=None):
    """Review accepts only canonical output from the structural writer."""
    if role is not None and role not in ACTIONABLE_ROLES:
        return False
    return value in LABELS or value in VOCABULARY.get(role or "purpose", ())


def records(path, digest):
    with path.open("rb") as stream:
        number = 0
        while raw := stream.readline(65537):
            number += 1
            require(len(raw) <= 65536 and raw.endswith(b"\n"),
                    f"line {number} is oversized or incomplete")
            digest.update(raw)
            row = json.loads(raw.decode("utf-8"), object_pairs_hook=unique_object)
            require(isinstance(row, dict), f"expected object at line {number}")
            yield number, hashlib.sha256(raw).hexdigest(), row
        require(number, "empty input")


def receipt_map(path, digest):
    pending = {}
    evidence = set()
    for number, _, receipt in records(path, digest):
        line = receipt["line"]
        key = receipt["evidenceSha256"]
        require(type(line) is int and line > 0 and line not in pending,
                f"invalid or duplicate decision at receipt {number}")
        require(DIGEST.fullmatch(key) and key not in evidence,
                f"invalid or reused evidence at receipt {number}")
        evidence.add(key)
        pending[line] = receipt
    return pending


def check_capture(row, profile, site):
    require(row.keys() - {"targetIndex"} == CAPTURE_FIELDS
            and row["corpusSchema"] == "selector/1" and row["journey"] == "production"
            and row["step"] == row["intentKind"], "expected original selector/1 record")
    require((row["profileId"], row["siteId"]) == (profile, site)
            and DIGEST.fullmatch(row["runId"]), "invalid run or foreign scope")
    timestamp(row)
    require(re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,6})?Z", row["timestamp"])
            and not corpus_privacy_errors(row), "invalid timestamp or unsafe capture")


def attest(row, receipt):
    controls = row["contextCandidates"]
    require(approved_label(row["purpose"]) and all(
        isinstance(c, dict) and c.keys() == {"role", "name"}
        and c["role"] in ACTIONABLE_ROLES and approved_label(c["name"], c["role"]) for c in controls
    ), "unknown or redacted control or purpose")
    require(re.fullmatch(r"[a-z][a-z0-9-]{0,31}", receipt["journey"]),
            "expected a short journey identifier")
    response = row["modelResponse"]
    action = response["action"]
    kind = CANDIDATE_ACTION_BY_INTENT[row["intentKind"]]
    require(response.keys() == {"confidence", "action"}
            and type(response["confidence"]) in (int, float)
            and 0 <= response["confidence"] <= 1
            and (action == {"kind": "abstain"} or (
                action.keys() == {"kind", "index"} and action["kind"] == kind
                and type(action["index"]) is int and 0 <= action["index"] < len(controls)
            )), "invalid structural response")
    label = receipt["labelEvidence"]
    if label == "verifiedTarget":
        target = receipt["targetIndex"]
        require(receipt.keys() == RECEIPT_FIELDS | {"targetIndex", "role", "name", "destinationCount"}
                and type(receipt["destinationCount"]) is int and receipt["destinationCount"] == 1
                and row["outcomeStage"] == "visionFallback"
                and type(target) is int and 0 <= target < len(controls)
                and target == row.get("targetIndex") == action.get("index")
                and controls[target] == {"role": receipt["role"], "name": receipt["name"]},
                "target or destination mismatch")
    else:
        require(label == "confirmedAbsent"
                and receipt.keys() == RECEIPT_FIELDS | {"windowInspected", "matchingControls"}
                and receipt["windowInspected"] is True and type(receipt["matchingControls"]) is int
                and receipt["matchingControls"] == 0 and "targetIndex" not in row
                and row["outcomeStage"] in ("visionActFailed", "visionRejectionFloor"),
                "absence requires independent inspection of the whole window")
    reviewed = normalize_corpus_example(dict(row, journey=receipt["journey"], labelEvidence=label))
    require(not label_exclusion(reviewed) and reviewed["stuck"] in ("targetMissing", "targetAmbiguous"),
            "unsupported, ambiguous or inconsistent decision")
    return reviewed


def review(source, profile, site, receipts=None, output=None):
    require(DIGEST.fullmatch(profile) and DIGEST.fullmatch(site), "invalid scope digests")
    require((receipts is None) == (output is None), "supply --receipts and --output together")
    capture_hash, receipt_hash = hashlib.sha256(), hashlib.sha256()
    pending = receipt_map(receipts, receipt_hash) if receipts else {}
    index = []
    reviewed = []
    snapshots = set()
    for line, sha, row in records(source, capture_hash):
        try:
            check_capture(row, profile, site)
            if receipts is None:
                index.append(dict(line=line, recordSha256=sha, runId=row["runId"]))
            elif line in pending:
                receipt = pending.pop(line)
                snapshots.add(receipt["captureSha256"])
                require(receipt["recordSha256"] == sha and receipt["runId"] == row["runId"],
                        "record or run mismatch")
                reviewed.append(attest(row, receipt))
        except ReviewError as error:
            raise ReviewError(f"capture line {line}: {error}") from None

    report = dict(captureSha256=capture_hash.hexdigest(), records=line)
    if receipts is None:
        return dict(report, decisions=index)
    require(not pending, "receipt references a missing record")
    require(snapshots == {report["captureSha256"]}, "capture changed since indexing")
    tasks = deduplicate_examples(reviewed)
    with tempfile.NamedTemporaryFile(dir=output.parent, mode="w", encoding="utf-8") as stage:
        for row in reviewed:
            stage.write(json.dumps(row, sort_keys=True) + "\n")
        stage.flush()
        _, sha = read_scope(stage.name, profile, site)
        # Publish the validated inode without ever replacing an existing path.
        os.link(stage.name, output)
    positives = sum(row["label_evidence"] == "verifiedTarget" for row in reviewed)
    return dict(report, receiptsSha256=receipt_hash.hexdigest(), reviewedSha256=sha,
                verifiedTarget=positives, confirmedAbsent=len(reviewed) - positives,
                unresolved=line - len(reviewed), tasks=len(tasks),
                runs=len({row["run_id"] for row in reviewed}))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", required=True, type=Path)
    parser.add_argument("--profile-id", required=True)
    parser.add_argument("--site-id", required=True)
    parser.add_argument("--receipts", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    try:
        result = review(args.input, args.profile_id, args.site_id, args.receipts, args.output)
    except ReviewError as error:
        parser.error(str(error))
    except FileExistsError:
        parser.error("output already exists")
    except OSError:
        parser.error("unable to read inputs or publish a fresh private file")
    except (KeyError, TypeError, ValueError, RecursionError, OverflowError, AttributeError):
        parser.error("invalid record, receipt or conflicting supervision")
    print(json.dumps(result))


if __name__ == "__main__":
    main()
