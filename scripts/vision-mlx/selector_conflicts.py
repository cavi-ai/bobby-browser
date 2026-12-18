"""Narrow English contradictions for a proposed follow action. Never rank labels."""

import re

from selector_items import item_conflict


_FORMATS = frozenset("csv pdf xlsx json xml zip".split())
_MONTHS = frozenset(
    "january february march april may june july august september october november december".split()
)
_CHANNELS = frozenset({"email", "push", "sms", "phone"})
_ALERTS = {"alert", "alerts", "notification", "notifications"}
_FREQUENCY = {"frequency", "cadence"}
_REFERENCE = re.compile(
    r"\b(order|ticket|invoice|issue)(?: (?:number )?|(?=#))#? ?([a-z0-9]+(?:-[a-z0-9]+)*)\b"
)
_DURATION = re.compile(r"(?<![\w.,/-])(one|two|[0-9]{1,6})\s+(minute|hour|day|week)s?\b")
_MINUTES = {"minute": 1, "hour": 60, "day": 1440, "week": 10080}
_SCHEDULE = {"move", "reschedule", "shift", "delay", "postpone", "advance"}
_DIRECTION = {"earlier": -1, "advance": -1, "later": 1, "delay": 1, "postpone": 1}
_REPORT = {"download", "export", "preview"}


def _reference(text):
    # Compare IDs as strings, including leading zeroes, only for the same object.
    match = _REFERENCE.search(text)
    if not match or not any(c.isdigit() for c in match[2]):
        return None
    # Another number can be an alternative without the noun ("order 7 or 8").
    if re.search(r"\d", text[:match.start()]) or re.search(r"\d", text[match.end():]):
        return None
    return match.groups()


def _durations(text):
    result = set()
    for amount, unit in _DURATION.findall(text):
        count = int(amount) if amount.isdigit() else {"one": 1, "two": 2}[amount]
        result.add(count * _MINUTES[unit])
    return result


def _channels(words):
    return {"sms" if w == "text" else w for w in words} & _CHANNELS


def _directions(words):
    return {_DIRECTION[w] for w in words if w in _DIRECTION}


def _different(left, right):
    # Missing details, multiple values or alternatives are insufficient evidence.
    return len(left) == len(right) == 1 and left != right


def _command(text):
    text = re.sub(r"^(?:please )?(?:click (?:the )?)?", "", " ".join(text.casefold().split()))
    text = re.sub(r"^turn on\b", "enable", text)
    text = re.sub(r"^turn off\b", "disable", text)
    return text


def follow_conflict(purpose: str, label: str, names=()) -> bool:
    task, choice = _command(purpose), _command(label)
    if task == choice:
        return False

    wanted, selected = _reference(task), _reference(choice)
    if wanted and selected and wanted[0] == selected[0] and wanted[1] != selected[1]:
        return True

    action, proposed = task.partition(" ")[0], choice.partition(" ")[0]
    if action in {"remove", "delete", "take", "drop"}:
        return item_conflict(task, choice, (_command(name) for name in names))
    if action in {"open", "view"} and proposed in {"cancel", "delete", "copy"}:
        return True
    if action in {"save", "keep"}:
        if proposed in {"discard", "delete"}:
            return True
        if proposed == "publish" and re.search(r"\bwithout publishing\b", task):
            return True

    left, right = set(re.findall(r"\w+", task)), set(re.findall(r"\w+", choice))
    # A preview alone doesn't persist changes. Leave compound actions alone.
    if action in {"save", "keep"} and proposed == "preview":
        persist = left & {"draft", "changes"} or ("copy" in left and left & _FORMATS)
        return bool(persist) and "preview" not in left and not right & {"save", "keep", "download", "export"}
    if action in _REPORT and proposed in _REPORT:
        return (
            (action == "preview") != (proposed == "preview")
            or _different(left & _FORMATS, right & _FORMATS)
            or _different(left & _MONTHS, right & _MONTHS)
        )
    if action in {"enable", "disable"}:
        if proposed in {"enable", "disable"}:
            if action != proposed:
                return True
            if left & _ALERTS:
                return _different(_channels(left), _channels(right))
        # Changing delivery frequency does not switch the notification on or off.
        if proposed in {"edit", "change", "adjust"} and left & _ALERTS and not left & _FREQUENCY:
            return bool(right & _FREQUENCY) and not right & {"enable", "disable", "on", "off"}
    if action in _SCHEDULE and proposed in _SCHEDULE:
        if _different(_durations(task), _durations(choice)):
            return True
        if _different(set(re.findall(r"\bcheck[- ](in|out)\b", task)),
                      set(re.findall(r"\bcheck[- ](in|out)\b", choice))):
            return True
        return _different(_directions(left), _directions(right))
    return False
