"""Read-only site counts. Keep fingerprints and grouping keys in memory only."""

from collections import Counter, defaultdict
import hashlib
import json
from urllib.parse import urlsplit

from corpus import MAX_CANDIDATES, corpus_privacy_errors, label_exclusion, normalize_corpus_example
from corpus_split import digest, inventory, layout, task, validate_scope


def _fingerprints():
    return {
        "rows": set(), "runs": set(), "layouts": set(), "inventories": set(), "tasks": set(),
    }


class Counts:
    def __init__(self):
        self.rows = 0
        self.eligible_records = 0
        self.flags = Counter()
        self.all = _fingerprints()
        self.eligible = _fingerprints()
        self.labels = defaultdict(set)

    def add(self, keys, flags, label, scope=None):
        self.rows += 1
        self.flags.update(flags)
        for field, key in keys.items():
            self.all[field].add(key)
            if label is not None:
                self.eligible[field].add(key)
        if label is not None:
            self.eligible_records += 1
            self.labels[(scope, keys["tasks"])].add(label)

    def report(self, other=None):
        positives = sum(len(labels) == 1 and -1 not in labels for labels in self.labels.values())
        negatives = sum(labels == {-1} for labels in self.labels.values())
        conflicts = sum(len(labels) > 1 for labels in self.labels.values())
        eligible = {field: len(keys) for field, keys in self.eligible.items()}
        result = {
            "records": self.rows,
            "excluded_records": self.rows - self.eligible_records,
            "distinct": {field: len(keys) for field, keys in self.all.items()},
            "flags": dict(self.flags),
            "eligible": eligible,
            "unique_verified_targets": positives,
            "unique_confirmed_absences": negatives,
            "conflicting_tasks": conflicts,
            "usable_examples": positives + negatives,
            "insufficient_evidence": bool(
                conflicts or not positives or not negatives or eligible["runs"] < 2 or eligible["inventories"] < 2
            ),
        }
        if other is not None:
            for name, values, compared in (("overlap", self.all, other.all),
                                           ("eligible_overlap", self.eligible, other.eligible)):
                result[name] = {key: len(group & compared[key]) for key, group in values.items()}
        return result


def classify(raw):
    row = normalize_corpus_example(raw)
    controls = row.get("context_candidates") or []
    flags = set()
    if "privacy_version" not in row:
        flags.add("missing_privacy_version")
    if corpus_privacy_errors(row):
        flags.add("privacy")
    if row.get("intent_kind") == "extract":
        flags.add("off_route")
    if len(controls) > MAX_CANDIDATES:
        flags.add("oversized")
    target = row.get("target_index")
    if type(target) is int and target >= MAX_CANDIDATES and row.get("intent_kind") in ("locate", "fill"):
        flags.add("outside_selector_window")
    if row.get("label_evidence") not in ("verifiedTarget", "confirmedAbsent"):
        flags.add("unknown_outcome")
    reason = label_exclusion(row)
    if reason:
        flags.add(reason)
    site = row.get("site_id") or urlsplit(row.get("context_url") or "").hostname
    profile = row.get("profile_id")
    keys = {"rows": digest(row)}
    if controls:
        keys.update(layouts=digest(layout(row)), inventories=digest(inventory(row)), tasks=digest(task(row)))
        if type(target) is int and 0 <= target < len(controls):
            names = layout(row)
            if names.count(names[target]) > 1:
                flags.add("ambiguous")
    if row.get("run_id"):
        keys["runs"] = digest(row["run_id"])
    label = None if flags else (-1 if target is None else target)
    if label is not None:
        try:
            validate_scope([row])
        except ValueError:
            flags.add("missing_visit_metadata")
            label = None
    return digest((profile, site)), keys, flags, label


def collect(lines):
    aggregate = Counts()
    sites = defaultdict(Counts)
    spelling = Counter()
    checksum = hashlib.sha256()
    for line in lines:
        checksum.update(line)
        if not line.strip():
            continue
        try:
            raw = json.loads(line)
            site, keys, flags, label = classify(raw)
            spelling["camel" if "contextCandidates" in raw else "snake" if "context_candidates" in raw else "other"] += 1
        except (ValueError, TypeError, AttributeError, KeyError, RecursionError):
            site, keys, flags, label = None, {}, {"malformed"}, None
        aggregate.add(keys, flags, label, scope=site)
        sites[site].add(keys, flags, label)
    return aggregate, sites, spelling, checksum.hexdigest()


def summarize(lines, comparison=None):
    """Consume binary JSONL streams without ever serializing example data."""
    aggregate, sites, spelling, sha = collect(lines)
    other, other_sites = (None, {}) if comparison is None else collect(comparison)[:2]
    report = aggregate.report(other)
    report["sha256"] = sha
    report["field_style"] = dict(spelling)
    report["sites"] = [
        {"group": i, **counts.report(other_sites.get(key, Counts()) if other else None)}
        for i, (key, counts) in enumerate(sites.items(), 1)
    ]
    if len(sites) != 1:
        report["insufficient_evidence"] = True
    return report
