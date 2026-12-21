"""Local MLX adapter layout and content identity, shared by training and evaluation."""

from contextlib import contextmanager
import hashlib
from pathlib import Path
import tempfile


REQUIRED_FILES = ("adapters.safetensors", "adapter_config.json", "metadata.json")


class PromotionError(ValueError):
    pass


def sha256_file(path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def adapter_files(adapter_dir: Path) -> list[Path]:
    if not adapter_dir.is_dir():
        raise PromotionError(f"adapter directory does not exist: {adapter_dir}")
    files = []
    for path in adapter_dir.rglob("*"):
        if path.is_symlink():
            raise PromotionError(f"adapter contains a symlink: {path.relative_to(adapter_dir)}")
        if path.is_file() and path.name not in {"assessment.json", "promotion.json"}:
            files.append(path)
    for name in REQUIRED_FILES:
        path = adapter_dir / name
        if path not in files or not path.stat().st_size:
            raise PromotionError(f"missing or empty adapter file: {name}")
    return sorted(files, key=lambda path: path.relative_to(adapter_dir).as_posix())


def adapter_digest(adapter_dir) -> str:
    adapter_dir = Path(adapter_dir)
    digest = hashlib.sha256()
    for path in adapter_files(adapter_dir):
        relative = path.relative_to(adapter_dir).as_posix().encode()
        payload_digest = bytes.fromhex(sha256_file(path))
        digest.update(len(relative).to_bytes(4, "big"))
        digest.update(relative)
        digest.update(payload_digest)
    return digest.hexdigest()


def require_fresh_output(destination: Path):
    if destination.is_symlink() or destination.exists():
        raise PromotionError("selector adapter already exists, choose a fresh --output directory")


@contextmanager
def stage_selector_adapter(destination: Path):
    """Expose the final three files together, never an in-progress MLX checkpoint."""
    require_fresh_output(destination)
    destination.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    with tempfile.TemporaryDirectory(prefix=".selector-fit-", dir=destination.parent) as directory:
        work = Path(directory)
        yield work
        adapter_files(work)
        bundle = work / "candidate"
        bundle.mkdir(mode=0o700)
        for name in REQUIRED_FILES:
            (work / name).rename(bundle / name)
            (bundle / name).chmod(0o600)
        # A competing fit may have completed while MLX was running. A directory
        # rename on this filesystem cannot replace another nonempty bundle.
        require_fresh_output(destination)
        bundle.rename(destination)
