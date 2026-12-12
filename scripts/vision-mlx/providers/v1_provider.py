"""V1 wire-contract provider (BOBBY-VISION/1).

Serves the fine-tuned LoRA adapter over the bare-index wire contract:
prompt carries the task + page + numbered candidates; the model replies
with a single integer — the candidate index, or -1 to abstain. The
provider maps the index onto the canonical clickCandidate action and the
runtime resolves the element (runtime owns spatial grounding).

Backend model: text-only (the prompt carries the candidate list as text);
the adapter was trained by scripts/vision-mlx/training/mlx_finetune.py
--schema v1. Images are unused on this path by design (see the V1 wire
contract: selection from candidates, not pixels).

Selection:
    VISION_PROVIDER=v1
    VISION_V1_MODEL=mlx-community/Qwen2.5-7B-Instruct-4bit
    VISION_V1_ADAPTER=models/mlx-lora-bobby-v1/adapters.safetensors
"""

from __future__ import annotations

import logging
import selector_contract
from typing import Optional

from candidate_action_contract import CANDIDATE_ACTION_BY_INTENT
from .base import ProposeRequest, ProposeResponse, VisionProvider

log = logging.getLogger(__name__)

DEFAULT_MODEL = "mlx-community/Qwen2.5-7B-Instruct-4bit"

class MlxV1Provider(VisionProvider):
    name = "v1"

    def __init__(self, model_name: str = DEFAULT_MODEL, adapter_path: Optional[str] = None):
        self.model_name = model_name
        self.adapter_path = adapter_path
        self._model = None
        self._tokenizer = None

    def _ensure_loaded(self):
        if self._model is not None:
            return
        log.info("Loading %s (adapter: %s) ...", self.model_name, self.adapter_path)
        self._model, self._tokenizer = selector_contract.load_model(
            self.model_name,
            adapter_path=self.adapter_path,
        )
        log.info("Model loaded.")

    def propose(self, request: ProposeRequest) -> ProposeResponse:
        response, _ = self.propose_with_index(request)
        return response

    def propose_with_index(self, request: ProposeRequest):
        """Retain invalid vs explicit abstain for offline scoring only."""
        text = self._generate_index(request)
        index = self._parse_index(text, len(request.context.candidates) if request.context else 0)
        return self._response_for_index(request, index), index

    def _generate_index(self, request: ProposeRequest) -> str:
        self._ensure_loaded()
        return selector_contract.generate_index(
            self._model, self._tokenizer, self._build_v1_prompt(request),
        )

    def _response_for_index(
        self, request: ProposeRequest, index: Optional[int]
    ) -> ProposeResponse:
        n_candidates = len(request.context.candidates) if request.context else 0

        action_kind = CANDIDATE_ACTION_BY_INTENT.get(request.intent_kind)
        if action_kind is None:
            return self._abstention(request.intent_kind)

        if index is None or index < 0 or index >= n_candidates:
            # Abstain (or out-of-range noise treated as abstention, per the
            # wire contract): zero confidence fails the runtime floor, which
            # is the fallback path. The action KIND must stay intent-mapped:
            # the proxy validator rejects a clickCandidate on a fill/extract
            # intent as incompatible, turning a clean abstain into a 502.
            return self._abstention(request.intent_kind)

        return ProposeResponse(
            confidence=selector_contract.SELECTION_POLICY_SCORE,
            action={"kind": action_kind, "index": index},
        )

    @staticmethod
    def _abstention(intent_kind: str) -> ProposeResponse:
        action_kind = CANDIDATE_ACTION_BY_INTENT.get(intent_kind)
        if action_kind is None:
            return ProposeResponse(
                confidence=0.0,
                action={"kind": "click", "x": 0.0, "y": 0.0},
            )
        return ProposeResponse(
            confidence=0.0,
            action={"kind": action_kind, "index": 0},
        )

    def extract(self, schema: dict, content: str, purpose: Optional[str]) -> dict:
        # The V1 contract selects elements; structured extraction stays on
        # the JSON-schema providers (mlx-vlm / ollama / lmstudio).
        raise NotImplementedError("v1 provider does not serve extract")

    def _build_v1_prompt(self, request: ProposeRequest) -> str:
        ctx = request.context
        controls = [{"role": c.role, "name": c.name} for c in ctx.candidates] if ctx else []
        return selector_contract.build_prompt(request.purpose, ctx.url if ctx else None, controls)

    _parse_index = staticmethod(selector_contract.parse_index)
