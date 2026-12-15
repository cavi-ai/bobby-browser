"""Narrow English contradictions for a proposed follow action. Never rank labels."""

import re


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
_CART_END = re.compile(r" (?:from|out of) (?:(?:my|the|your) )?(?:shopping )?(?:cart|basket)$")
_COLORS = frozenset("red orange yellow green blue purple pink black white brown gray".split())
_COMPOUND = re.compile(r"\b(?:and|or|except|not|without|instead|but|then|unless|either|plus)\b|[/&;]")
_MEASURE = re.compile(r"(?<![\w.,-])(\d+(?:\.\d+)?)[ -]?(ml|oz|kg|g|lb|cm|mm|pack|count)\b")
_SIZE = re.compile(r"\bsize (\d+(?:\.\d+)?)(?= |$)")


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


def _item(text):
    action, _, item = text.rstrip(".").partition(" ")
    if action not in {"remove", "delete", "take"} or _COMPOUND.search(item) or " to " in item:
        return None
    if action == "take" and " out of " not in item:
        return None
    item = _CART_END.sub("", item).removeprefix("the ")
    if not item or not re.fullmatch(r"[\w .,-]+", item):
        return None
    return re.sub(r"\bgrey\b", "gray", item).replace(", ", " ")


def _measurements(item):
    return [(float(n), unit) for n, unit in _MEASURE.findall(item)] + [
        (float(n), "size") for n in _SIZE.findall(item)
    ]


def _cart_conflict(task, choice, names):
    wanted = _item(task)
    if not wanted:
        return False
    cart = _CART_END.search(task.rstrip("."))
    if cart and re.fullmatch(r"save [\w -]+ to (?:my )?favorites", choice) and not _COMPOUND.search(choice):
        return True
    selected = _item(choice)
    if not selected:
        return False
    # Compare a single measurement only within the same unit. Do not infer
    # equivalence or disagreement from bare numbers or mixed dimensions.
    a, b = _measurements(wanted), _measurements(selected)
    if len(a) == len(b) == 1 and a[0][1] == b[0][1] and a != b:
        return True
    if not cart:
        return False
    left, right = set(wanted.split()), set(selected.split())
    if _different(left & _COLORS, right & _COLORS):
        return True
    if a != b:
        return False

    # Require a parallel label confirming the variable word. A shorter name,
    # a lone synonym or an omitted detail is not enough to veto a proposal.
    common = left & right
    if not common or len(left - right) != 1 or len(right - left) != 1:
        return False
    if not all(word.isalpha() for word in left ^ right):
        return False
    peers = [set(item.split()) for name in names if (item := _item(_command(name)))]
    return any(left - right <= peer for peer in peers) and any(
        peer & right == common and len(peer - common) == 1 for peer in peers
    )


def follow_conflict(purpose: str, label: str, names=()) -> bool:
    task, choice = _command(purpose), _command(label)
    if task == choice:
        return False

    wanted, selected = _reference(task), _reference(choice)
    if wanted and selected and wanted[0] == selected[0] and wanted[1] != selected[1]:
        return True

    action, proposed = task.partition(" ")[0], choice.partition(" ")[0]
    if action in {"remove", "delete", "take"}:
        return _cart_conflict(task, choice, names)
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
