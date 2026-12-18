"""Corpus normalization, privacy checks and supervision shared by MLX commands."""

import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from candidate_action_contract import CANDIDATE_ACTION_BY_INTENT
from selector_contract import MAX_CANDIDATES, exact_competitor

ACTIONABLE_ROLES = frozenset(
    [
        "button",
        "link",
        "textbox",
        "combobox",
        "checkbox",
        "radio",
        "option",
        "spinbutton",
        "tab",
        "menuitem",
        "searchbox",
        "switch",
    ]
)

def selected_index(example: dict):
    """Read the corpus boundary explicitly (Rust camelCase or legacy snake_case)."""
    camel = example.get("targetIndex")
    snake = example.get("target_index")
    if camel is not None and snake is not None and camel != snake:
        raise ValueError("conflicting target index fields")
    return camel if camel is not None else snake


def model_response(example: dict) -> dict:
    camel = example.get("modelResponse")
    snake = example.get("model_response")
    if camel is not None and snake is not None and camel != snake:
        raise ValueError("conflicting model response fields")
    return camel if camel is not None else (snake or {})


def normalize_corpus_example(example: dict) -> dict:
    """Normalize the serialized Rust corpus schema without guessing payload fields."""
    if not isinstance(example, dict):
        raise ValueError("expected a JSON object")
    normalized = dict(example)
    for camel, snake in (
        ("intentKind", "intent_kind"),
        ("contextUrl", "context_url"),
        ("contextCandidates", "context_candidates"),
        ("targetIndex", "target_index"),
        ("modelResponse", "model_response"),
        ("outcomeStage", "outcome_stage"),
        ("privacyVersion", "privacy_version"),
        ("labelEvidence", "label_evidence"),
        ("runId", "run_id"),
        ("siteId", "site_id"),
        ("profileId", "profile_id"),
        ("corpusSchema", "corpus_schema"),
    ):
        if camel in example and snake in example and (
            type(example[camel]) is not type(example[snake]) or example[camel] != example[snake]
        ):
            raise ValueError(f"conflicting {camel}/{snake} fields")
        if camel in example:
            normalized[snake] = normalized.pop(camel)
    context = normalized.get("context")
    if isinstance(context, dict):
        for source, target in (
            ("url", "context_url"),
            ("candidates", "context_candidates"),
            ("recentCommandKinds", "context_recent_commands"),
        ):
            if source not in context:
                continue
            if target in normalized and normalized[target] != context[source]:
                raise ValueError(f"conflicting context.{source}/{target} fields")
            normalized[target] = context[source]
    return normalized


def corpus_privacy_errors(example: dict) -> list[str]:
    """Return reasons a record is unsafe to persist or train on."""
    example = normalize_corpus_example(example)
    errors = []
    if type(example.get("privacy_version")) is not int or example["privacy_version"] != 1:
        errors.append("privacy_version must be 1")

    url = example.get("context_url")
    if url:
        from urllib.parse import urlsplit

        try:
            parsed = urlsplit(url if isinstance(url, str) else "")
        except ValueError:
            return ["unsafe context_url"]
        if (
            parsed.scheme not in ("http", "https")
            or parsed.username is not None
            or parsed.password is not None
            or parsed.query
            or parsed.fragment
        ):
            errors.append("unsafe context_url")
        previous_sensitive = False
        for segment in parsed.path.split("/"):
            compact = "".join(ch for ch in segment if ch.isalnum())
            uuid_shape = len(segment) == 36 and all(
                segment[index] == "-" for index in (8, 13, 18, 23)
            )
            if previous_sensitive and segment != ":id":
                errors.append("unsafe context_url path segment")
            elif uuid_shape or (
                len(segment) >= 24
                and len(compact) * 10 >= len(segment) * 8
                and any(ch.isdigit() for ch in segment)
                and any(ch.isalpha() for ch in segment)
            ):
                errors.append("unsafe context_url path segment")
            previous_sensitive = segment.lower() in {
                "auth", "code", "credential", "invite", "key", "magic",
                "password", "reset", "secret", "session", "token",
            }

    response = model_response(example)
    if not isinstance(response, dict) or not isinstance(response.get("action", {}), dict):
        return ["invalid model response"]
    action = response.get("action", {})
    if action.get("kind") in ("typeText", "extractValue") or any(
        field in action for field in ("text", "value")
    ):
        errors.append("payload-bearing action is forbidden")

    forbidden_fields = {
        "password",
        "token",
        "secret",
        "authorization",
        "cookie",
        "modeltext",
        "modelextracted",
        "errormessage",
    }
    opaque_metadata_fields = {
        "imageb64",
        "imagehash",
        "contexturl",
        "timestamp",
    }

    def inspect(value, path="record"):
        if isinstance(value, dict):
            for key, child in value.items():
                compact = "".join(ch for ch in key.lower() if ch.isalnum())
                if compact in forbidden_fields:
                    errors.append(f"forbidden sensitive field {path}.{key}")
                if (path == "record" and key in {"run_id", "site_id", "profile_id"}
                        and isinstance(child, str) and re.fullmatch(r"[0-9a-f]{64}", child)):
                    continue
                if compact not in opaque_metadata_fields:
                    inspect(child, f"{path}.{key}")
        elif isinstance(value, list):
            for index, child in enumerate(value):
                inspect(child, f"{path}[{index}]")
        elif isinstance(value, str):
            lower = value.lower()
            explicit = any(
                marker in lower
                for marker in ("bearer ", "basic ", "sk-", "ghp_", "github_pat_", "akia")
            )
            tokens = [token.strip("\"'()[]{}<>,;:!?") for token in value.split()]
            email = any(
                "@" in token and "." in token.rsplit("@", 1)[-1]
                for token in tokens
            )
            high_entropy = any(
                len(token) >= 24
                and sum(ch.isalnum() for ch in token) * 10 >= len(token) * 8
                and any(ch.isdigit() for ch in token)
                and any(ch.isalpha() for ch in token)
                for token in tokens
            )
            if explicit or email or high_entropy:
                errors.append(f"sensitive value at {path}")

    inspect(example)
    return list(dict.fromkeys(errors))


def ambiguous_target(controls, index, schema="v1"):
    """A number can distinguish controls in the browser but is hidden from V1."""
    target = controls[index]
    if schema == "v1" and target.get("ordinal") is not None:
        return True
    name = " ".join(target["name"].casefold().split())
    return not name or any(
        i != index and c["role"] == target["role"]
        and " ".join(c["name"].casefold().split()) == name
        for i, c in enumerate(controls)
    )


def label_exclusion(row: dict, schema: str = "v1") -> str | None:
    """Check normalized labels. Neither an action nor a runtime failure is evidence."""
    controls = row.get("context_candidates")
    if not isinstance(controls, list) or not controls:
        return "empty_window"
    if not isinstance(row.get("purpose"), str) or not row["purpose"].strip():
        return "missing_purpose"
    if "[redacted]" in row["purpose"].casefold():
        return "redacted_purpose"
    kind = row.get("intent_kind")
    if not isinstance(kind, str) or kind not in CANDIDATE_ACTION_BY_INTENT:
        return "off_route"
    if schema == "v1" and kind == "extract":
        return "off_route"
    if schema == "v1" and len(controls) > MAX_CANDIDATES:
        return "oversized"
    for c in controls:
        if (not isinstance(c, dict) or not isinstance(c.get("role"), str)
                or not isinstance(c.get("name"), str) or c["role"] not in ACTIONABLE_ROLES):
            return "invalid_control"
        if "[redacted]" in c["name"].casefold():
            return "redacted_control"
    if row.get("outcome_stage") in ("scriptedAmbiguous", "visionPointAmbiguous", "visionTargetAmbiguous"):
        return "ambiguous"
    target = row.get("target_index")
    evidence = row.get("label_evidence")
    if evidence == "verifiedTarget":
        if row.get("success") is not True or row.get("negative"):
            return "inconsistent_label"
        if type(target) is not int or not 0 <= target < len(controls):
            return "invalid_target"
        if ambiguous_target(controls, target, schema):
            return "ambiguous"
    elif evidence == "confirmedAbsent":
        if target is not None or row.get("success") is not False:
            return "inconsistent_label"
        if schema != "v1":
            return "unsupported_absence"
    else:
        return "unknown_outcome"
    if schema == "v1":
        exact = exact_competitor(row["purpose"], (c["name"] for c in controls))
        if exact is not None and target != exact:
            return "prompt_conflict"
    return None


def supervised_examples(examples, schema: str = "candidate", excluded=None) -> list:
    """Filter diagnostics before prompting, scoring, or writing supervised data."""
    supervised = []
    for example in examples:
        row = normalize_corpus_example(example)
        reason = "privacy" if corpus_privacy_errors(row) else label_exclusion(row, schema)
        if reason is None:
            supervised.append(row)
        elif excluded is not None:
            excluded[reason] = excluded.get(reason, 0) + 1
    return supervised
