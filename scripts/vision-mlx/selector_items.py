"""Conservative checks for a proposed single-item removal. No product catalog."""

from dataclasses import dataclass
from decimal import Decimal
import re


_CART_END = re.compile(r" (?:from|out of) (?:(?:my|the|your) )?(?:shopping )?(?:cart|basket)$")
_LINE = re.compile(r"^(?:entire )?(?:cart line|line item) for (?:the )?")
_COMPOUND = re.compile(r"\b(?:and|or|except|not|without|instead|but|then|unless|either|if|nor)\b|[/&;]")
_COLORS = frozenset("red orange yellow green blue purple pink black white brown gray navy".split())
_EDITION = frozenset("mini plus pro max lite standard".split())
_WIDTH = frozenset("wide regular narrow".split())
_NUMBERS = {word: str(i) for i, word in enumerate(
    "zero one two three four five six seven eight nine ten eleven twelve".split()
)}
_NUMBERS["both"] = "2"
_NUMBER = r"(?:\d+(?:\.\d+)?|" + "|".join(_NUMBERS) + r")"
_AMOUNT = re.compile(
    rf"(?<![\w.,-])(?P<n>{_NUMBER})[ -]?(?P<unit>ml|oz|ounces?|kg|g|lb|cm|mm|packs?|count)\b"
)
_SIZE = re.compile(rf"\bsize (?P<n>{_NUMBER})(?= |$)")
_CODE = re.compile(r"([a-z]+)-?(\d+[a-z]?)")


@dataclass(frozen=True)
class _Item:
    words: tuple[str, ...]
    host: tuple[str, ...]
    measures: tuple[tuple[str, Decimal], ...]

    @property
    def part(self):
        return self.words[len(self.host):]


def _item(text):
    action, _, item = text.rstrip(".").partition(" ")
    if action not in {"remove", "delete", "take"} or _COMPOUND.search(item) or " to " in item:
        return None
    if action == "take" and " out of " not in item:
        return None
    item = _CART_END.sub("", item).removeprefix("the ")
    item = _LINE.sub("", item)
    if not re.fullmatch(r"[\w .,-]+", item) or item.count(" for ") > 1:
        return None
    if " plus " in item and " plus replacement " not in item:
        return None
    item = re.sub(r"\bgrey\b", "gray", item).replace(", ", " ")
    item = re.sub(r"\b(wide|regular|narrow)-fit\b", r"\1", item)
    measures = []

    def measure(match):
        n = match["n"]
        count = Decimal(_NUMBERS.get(n, n))
        unit = match.groupdict().get("unit", "size")
        if unit in ("ounce", "ounces"):
            unit = "oz"
        if unit in ("pack", "packs"):
            # A two-pack is one product. Two packs is a line quantity.
            unit = "pack-size" if "-" in match[0] else "packs"
        measures.append((unit, count))
        return " "

    item = _SIZE.sub(measure, _AMOUNT.sub(measure, item))
    if measures:
        item = re.sub(r"\b(?:in|the|of|size)\b", " ", item)

    # Keep the relationship directional. "Cover for the reader" and
    # "reader replacement cover" put the host before the part here.
    part, relation, host = item.partition(" for ")
    marked = re.search(r"\b(?:spare|replacement)\b", part)
    words = tuple(re.sub(r"\b(?:spare|replacement)\b", " ", part).split())
    if relation:
        base = tuple(host.removeprefix("the ").split())
        return _Item(base + words, base, tuple(measures)) if base and words else None
    return _Item(words, words[:-1] if marked else (), tuple(measures)) if words else None


def _different(left, right):
    return len(left) == len(right) == 1 and left != right


def _model_conflict(left, right):
    def codes(words):
        return {m.groups() for word in words if (m := _CODE.fullmatch(word))}

    x, y = codes(left), codes(right)
    if len(x) != 1 or len(y) != 1:
        return False
    (prefix, number), = x
    (other, variant), = y
    return prefix == other and number != variant


def item_conflict(task, choice, names):
    wanted = _item(task)
    if not wanted:
        return False
    cart = _CART_END.search(task.rstrip(".")) or "cart line for " in task
    if cart and re.fullmatch(r"save [\w -]+ to (?:my )?favorites", choice) and not _COMPOUND.search(choice):
        return True
    selected = _item(choice)
    if not selected:
        return False
    if wanted.words == selected.host or selected.words == wanted.host:
        return True

    a, b = wanted.measures, selected.measures
    if len(a) == len(b) == 1 and a[0][0] == b[0][0] and a != b:
        return True
    left, right = set(wanted.words), set(selected.words)
    common = left & right
    if common and (cart or wanted.host or selected.host or a):
        if _different(left & _EDITION, right & _EDITION):
            return True
        if _model_conflict(left, right):
            return True
        if a == b and a and _different(left & _WIDTH, right & _WIDTH):
            return True
    if cart and _different(left & _COLORS, right & _COLORS):
        return True

    # Require parallel removal labels for an unfamiliar one-word substitution.
    # Neither an omitted detail nor an isolated synonym proves a conflict.
    if not (cart or wanted.host or a) or a != b or not common:
        return False
    if not _different(left - right, right - left) or not all(w.isalpha() for w in left ^ right):
        return False
    items = [item for name in names if (item := _item(name))]
    # A page can list the right part for a different device and the right
    # device with a different part, without offering the requested pair.
    if wanted.host and selected.host and (
        wanted.host == selected.host or wanted.part == selected.part
    ):
        related = [peer for peer in items if peer.host]
        if (any(peer.host == wanted.host for peer in related)
                and any(peer.part == wanted.part for peer in related)):
            return True
    peers = [set(item.words) for item in items]
    return any(left - right <= peer for peer in peers) and any(
        peer & right == common and len(peer - common) == 1 for peer in peers
    )
