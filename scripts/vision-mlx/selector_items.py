"""Conservative checks for a proposed single-item removal. No product catalog."""

from dataclasses import dataclass
from decimal import Decimal
import re


_CART_END = re.compile(r" (?:from|out of) (?:(?:my|the|your) )?(?:shopping )?(?:cart|basket)$")
_LINE = re.compile(r"^(?:entire )?(?:cart line|line item) for (?:the )?")
_COMPOUND = re.compile(r"\b(?:and|or|except|not|without|instead|but|then|unless|either|if|nor)\b|[/&;]")
_COLORS = frozenset("red orange yellow green blue purple pink black white brown gray navy cyan magenta".split())
_SHAPES = frozenset("round square oval rectangular triangular hexagonal".split())
_FINISHES = frozenset("gloss matte satin".split())
_WOODS = frozenset("walnut oak pine maple ash birch cedar teak cherry mahogany".split())
_DESCRIPTORS = _SHAPES | _FINISHES | _WOODS
_ALIASES = {"grey": "gray", "circular": "round", "rectangle": "rectangular", "glossy": "gloss"}
_ACCESSORIES = frozenset("case cover stand mount holder tripod sleeve charger adapter strap cable".split())
_SURFACE = re.compile(r"\bwith (?:an? )?(\w+) (?:top|seat|surface|finish)\b")
_COMPATIBLE = re.compile(r"\b(?:that fits|(?:that is )?compatible with)\b")
_EDITION = frozenset("mini plus pro max lite standard".split())
_WIDTH = frozenset("wide regular narrow".split())
_NUMBERS = {word: str(i) for i, word in enumerate(
    "zero one two three four five six seven eight nine ten eleven twelve".split()
)}
_NUMBERS["both"] = "2"
_NUMBER = r"(?:\d+(?:\.\d+)?|" + "|".join(_NUMBERS) + r")"
_PACK_SIZE = re.compile(rf"\bpack of (?P<n>{_NUMBER})(?= |$)")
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


def _surface(match):
    word = match[1]
    if _ALIASES.get(word, word) in _DESCRIPTORS | _COLORS:
        return word
    return match[0]


def _words(text):
    return tuple(_ALIASES.get(word, word) for word in text.split())


def _item(text):
    action, _, item = text.rstrip(".").partition(" ")
    if action not in {"remove", "delete", "take", "drop"} or _COMPOUND.search(item) or " to " in item:
        return None
    if action == "take" and item.startswith("out "):
        item = item[4:]
    elif action in {"take", "drop"} and not _CART_END.search(item):
        return None
    item = re.sub(r"^(?:the|an?) ", "", _CART_END.sub("", item))
    item = _COMPATIBLE.sub("for", _LINE.sub("", item))
    if not re.fullmatch(r"[\w .,-]+", item) or item.count(" for ") > 1:
        return None
    if " plus " in item and " plus replacement " not in item:
        return None
    item = _SURFACE.sub(_surface, item.replace(", ", " "))
    item = re.sub(r"\bmodel (?=[a-z]+-?\d)", "", item)
    item = re.sub(r"\b(wide|regular|narrow)-fit\b", r"\1", item)
    # Keep the relationship directional. "Cover for the reader" and
    # "reader replacement cover" put the host before the part here.
    part, relation, host = item.partition(" for ")
    part, measures = _measurements(part)
    marked = re.search(r"\b(?:spare|replacement)\b", part)
    words = _words(re.sub(r"\b(?:spare|replacement)\b", " ", part))
    if not words:
        return None
    if relation:
        host, dimensions = _measurements(host)
        base = _words(host.removeprefix("the "))
        # An accessory size cannot contradict the device size.
        measures += tuple(("host-" + unit, n) for unit, n in dimensions)
        return _Item(base + words, base, measures) if base else None
    return _Item(words, words[:-1] if marked else (), measures)


def _measurements(item):
    measures = []

    def measure(match):
        n = match["n"]
        count = Decimal(_NUMBERS.get(n, n))
        unit = "pack-size" if match.re is _PACK_SIZE else match.groupdict().get("unit", "size")
        if unit in ("ounce", "ounces"):
            unit = "oz"
        if unit in ("pack", "packs"):
            # A two-pack is one product. Two packs is a line quantity.
            unit = "pack-size" if "-" in match[0] else "packs"
        measures.append((unit, count))
        return " "

    # Consume "12 oz" before looking for "pack of 12". The former says
    # nothing about how many cans are in the pack.
    item = _AMOUNT.sub(measure, item)
    item = _SIZE.sub(measure, _PACK_SIZE.sub(measure, item))
    if measures:
        item = re.sub(r"\b(?:in|the|of|size)\b", " ", item)

    return item.strip(), tuple(measures)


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


def _accessory_of(part, product):
    # "Recorder model A2" and "A2 recorder" describe the same host. A
    # bare model number or a partial prefix alone cannot establish identity.
    host = part.host
    if not host and len(part.words) >= 3 and part.words[-1] in _ACCESSORIES:
        host = part.words[:-1]
    if not host or (len(host) == 1 and _CODE.fullmatch(host[0])):
        return False
    if host == product.words:
        return True
    return (len(host) == len(product.words) and set(host) == set(product.words)
            and any(_CODE.fullmatch(word) for word in host))


def _variant_conflict(left, right):
    if _different(left & _COLORS, right & _COLORS):
        return True
    return bool(left & right) and (
        any(_different(left & group, right & group) for group in (_WOODS, _SHAPES, _FINISHES, _EDITION))
        or _model_conflict(left, right)
    )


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
    if _accessory_of(selected, wanted) or _accessory_of(wanted, selected):
        return True

    a, b = wanted.measures, selected.measures
    if len(a) == len(b) == 1 and a[0][0] == b[0][0] and a != b:
        return True
    left, right = set(wanted.words), set(selected.words)
    common = left & right
    if wanted.host and selected.host:
        # The color of a case cannot contradict the color of its device.
        if (_variant_conflict(set(wanted.host), set(selected.host))
                or _variant_conflict(set(wanted.part), set(selected.part))):
            return True
        if wanted.host != selected.host and wanted.part != selected.part:
            return False
    elif wanted.host or selected.host:
        return False
    elif cart or a or left & _DESCRIPTORS:
        if _variant_conflict(left, right):
            return True
        if common and a == b and a and _different(left & _WIDTH, right & _WIDTH):
            return True
    else:
        return False

    # Require parallel removal labels for an unfamiliar one-word substitution.
    # Neither an omitted detail nor an isolated synonym proves a conflict.
    if a != b or not common:
        return False
    if not _different(left - right, right - left) or not all(w.isalpha() for w in left ^ right):
        return False
    items = [item for name in names if (item := _item(name))]
    # A page can list the right part for a different device and the right
    # device with a different part, without offering the requested pair.
    if wanted.host and selected.host:
        related = [peer for peer in items if peer.host]
        if (any(peer.host == wanted.host for peer in related)
                and any(peer.part == wanted.part for peer in related)):
            return True
    # Another finish on the same pair of product types still confirms the
    # substitution. Keep descriptive words when they are themselves at issue.
    shared_traits = common & _DESCRIPTORS
    if shared_traits and common - shared_traits and not (left ^ right) & _DESCRIPTORS:
        common -= shared_traits
        left -= _DESCRIPTORS
        right -= _DESCRIPTORS
        peers = [set(item.words) - _DESCRIPTORS for item in items]
    else:
        peers = [set(item.words) for item in items]
    return any(left - right <= peer for peer in peers) and any(
        peer & right == common and len(peer - common) == 1 for peer in peers
    )
