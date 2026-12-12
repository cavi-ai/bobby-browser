"""BOBBY-VISION/1 prompt and inference contract. MLX imports stay lazy."""

import re
from pathlib import Path


PROMPT_VERSION = "BOBBY-VISION/1-structural"
PREFIX = """BOBBY-VISION/1
ROLE: element selector for a browser automation runtime
RULES: reply with ONLY the index of the element that satisfies the task. No text, no JSON, no explanation. If nothing fits, reply -1."""
MAX_CANDIDATES = 5
MAX_TOKENS = 8
# The proxy needs a score for routing. This constant is not a probability.
SELECTION_POLICY_SCORE = 0.95


def build_prompt(purpose: str, candidates: list[dict]) -> str:
    """Scope is selected outside the prompt. Structural replay has no page URL."""
    parts = [PREFIX, "", f"TASK: {purpose}"]
    if candidates:
        parts.append("ELEMENTS:")
        parts.extend(f"{i}|{c['role']}|{c['name']}" for i, c in enumerate(candidates))
    return "\n".join(parts)


def parse_index(text: str, n_candidates: int) -> int | None:
    """Return -1 only for explicit abstention. Invalid output is unscored."""
    token = text.strip()
    if token == "-1":
        return -1
    if len(token) > len(str(n_candidates)) or not re.fullmatch(r"0|[1-9][0-9]*", token):
        return None
    index = int(token)
    return index if index < n_candidates else None


def load_model(model_name, adapter_path=None):
    """Serving and evaluation both use the adapter's own layer configuration."""
    from mlx_lm import load

    if adapter_path:
        path = Path(adapter_path)
        if path.name == "adapters.safetensors":
            path = path.parent
        if not all((path / name).is_file() for name in ("adapter_config.json", "adapters.safetensors")):
            raise ValueError("expected adapter directory containing adapter_config.json and adapters.safetensors")
        adapter_path = str(path)
    return load(model_name, adapter_path=adapter_path)


def generate_index(model, tokenizer, prompt: str) -> str:
    from mlx_lm import generate
    from mlx_lm.sample_utils import make_sampler

    if hasattr(tokenizer, "apply_chat_template"):
        messages = [{"role": "user", "content": prompt}]
        kwargs = {"tokenize": False, "add_generation_prompt": True}
        try:
            prompt = tokenizer.apply_chat_template(messages, enable_thinking=False, **kwargs)
        except TypeError:
            prompt = tokenizer.apply_chat_template(messages, **kwargs)
    response = generate(
        model, tokenizer, prompt, max_tokens=MAX_TOKENS, sampler=make_sampler(temp=0.0),
        verbose=False,
    )
    return response if isinstance(response, str) else getattr(response, "text", "")
