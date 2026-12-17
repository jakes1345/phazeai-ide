"""What a Phaze training sample is, and how it becomes tokens to train on.

A sample is one conversation in the shape PhazeAI sends a model over the
OpenAI-compatible API (the same JSON llama-server and Ollama receive):

    {"messages": [{"role": "system" | "user" | "assistant" | "tool", ...}],
     "tools": [{"type": "function", "function": {...}}] or None,
     "source": "...", "id": "..."}

Assistant tool calls are kept as `{"id", "type", "function": {"name",
"arguments"}}` with `arguments` as a dict (parsed from the JSON text on the
wire, in the same key order), because Qwen3.5's chat template iterates them.

The model is trained only on what it writes: assistant turns (their text,
their tool calls and the `<|im_end|>` that ends them). System prompts, user
messages and tool results are context. The empty `<think>\\n\\n</think>\\n\\n`
block Qwen3.5's template puts in front of an assistant turn that has no
recorded reasoning is context too, so the model is not taught to skip
thinking; reasoning that a sample does carry (the tool-use set's) is trained.
"""

from __future__ import annotations

import json
import re
from dataclasses import dataclass
from typing import Any, Iterable

ASSISTANT_HEADER = "<|im_start|>assistant\n"
END_OF_TURN = "<|im_end|>"
EMPTY_THINK = "<think>\n\n</think>\n\n"

# Repository licenses (CommitPackFT's per-commit `license` field) whose code
# may be used to train a model that is shipped under Apache-2.0. Copyleft
# (agpl, lgpl), file-level copyleft (mpl, epl) and "unknown" are left out.
PERMISSIVE_CODE_LICENSES = frozenset(
    {
        "mit",
        "apache-2.0",
        "bsd-2-clause",
        "bsd-3-clause",
        "isc",
        "cc0-1.0",
        "unlicense",
        "artistic-2.0",
    }
)

# Models whose outputs may be used to train another model that is given away
# and can compete with them: DeepSeek (MIT; its terms allow distillation) and
# Qwen (Apache-2.0). Outputs of models whose terms forbid training competing
# models (OpenAI, Anthropic, Google, ...) never enter the data.
ALLOWED_GENERATOR = re.compile(r"^(deepseek|qwen)", re.IGNORECASE)


def wire_to_messages(wire_messages: Iterable[dict]) -> list[dict]:
    """Messages as Phaze sent them, with tool-call arguments parsed."""
    out = []
    for m in wire_messages:
        msg: dict[str, Any] = {"role": m["role"], "content": m.get("content") or ""}
        if m.get("tool_calls"):
            calls = []
            for call in m["tool_calls"]:
                fn = call["function"]
                args = fn.get("arguments")
                if isinstance(args, str):
                    args = json.loads(args) if args.strip() else {}
                calls.append(
                    {
                        "id": call.get("id", ""),
                        "type": call.get("type", "function"),
                        "function": {"name": fn["name"], "arguments": args},
                    }
                )
            msg["tool_calls"] = calls
        if m.get("tool_call_id"):
            msg["tool_call_id"] = m["tool_call_id"]
        out.append(msg)
    return out


def sample_from_requests(requests: list[dict], reply: str) -> dict:
    """A training conversation from what one Phaze run sent: the last request
    (system prompt, task, every tool call and result) and the final reply."""
    last = requests[-1]
    messages = wire_to_messages(last["messages"])
    messages.append({"role": "assistant", "content": reply})
    return {"messages": messages, "tools": last.get("tools") or None}


def train_spans(text: str) -> list[tuple[int, int]]:
    """Character spans of `text` (a rendered conversation) to train on: each
    assistant turn after its header, through its `<|im_end|>`, minus a
    leading empty think block."""
    spans = []
    at = 0
    while True:
        start = text.find(ASSISTANT_HEADER, at)
        if start < 0:
            break
        start += len(ASSISTANT_HEADER)
        end = text.find(END_OF_TURN, start)
        if end < 0:
            # An unfinished turn (a generation prompt) is not trained on.
            break
        end += len(END_OF_TURN)
        if text.startswith(EMPTY_THINK, start):
            start += len(EMPTY_THINK)
        if end > start:
            spans.append((start, end))
        at = end
    return spans


def render(tokenizer, sample: dict) -> str:
    """The conversation as the chat template writes it."""
    return tokenizer.apply_chat_template(
        sample["messages"],
        tools=sample.get("tools") or None,
        tokenize=False,
        add_generation_prompt=False,
    )


@dataclass
class Encoded:
    input_ids: list[int]
    labels: list[int]

    @property
    def trained_tokens(self) -> int:
        return sum(1 for label in self.labels if label != -100)


def encode(tokenizer, sample: dict, max_len: int) -> Encoded | None:
    """Token ids and labels (-100 where nothing is learned) for `sample`, or
    None when it is longer than `max_len` tokens or has nothing to learn.

    A token is learned when it lies wholly inside a span from
    [`train_spans`]; the spans start and end at special tokens, so no token
    straddles an edge in practice."""
    text = render(tokenizer, sample)
    spans = train_spans(text)
    if not spans:
        return None
    enc = tokenizer(text, add_special_tokens=False, return_offsets_mapping=True)
    ids = enc["input_ids"]
    if len(ids) > max_len:
        return None
    labels = [-100] * len(ids)
    span_i = 0
    for i, (s, e) in enumerate(enc["offset_mapping"]):
        if e <= s:
            continue
        while span_i < len(spans) and spans[span_i][1] <= s:
            span_i += 1
        if span_i == len(spans):
            break
        a, b = spans[span_i]
        if s >= a and e <= b:
            labels[i] = ids[i]
    out = Encoded(ids, labels)
    return out if out.trained_tokens else None


def tool_names(sample: dict) -> set[str]:
    return {t["function"]["name"] for t in (sample.get("tools") or [])}


def check_call(call: dict, tools: list[dict]) -> str | None:
    """Why `call` ({"name", "arguments"}) does not fit the offered `tools`,
    or None when it does: a known tool, its required parameters present,
    no unknown ones, and the JSON type of each value as declared."""
    by_name = {t["function"]["name"]: t["function"] for t in tools or []}
    fn = by_name.get(call.get("name"))
    if fn is None:
        return f"unknown tool {call.get('name')!r}"
    args = call.get("arguments")
    if not isinstance(args, dict):
        return "arguments are not an object"
    schema = fn.get("parameters") or {}
    props = schema.get("properties") or {}
    for key in schema.get("required") or []:
        if key not in args:
            return f"missing required {key!r}"
    types = {
        "string": str,
        "integer": int,
        "number": (int, float),
        "boolean": bool,
        "object": dict,
        "array": list,
    }
    for key, value in args.items():
        if key not in props:
            return f"unknown parameter {key!r}"
        want = props[key].get("type")
        py = types.get(want)
        if py is None:
            continue
        if want in ("integer", "number") and isinstance(value, bool):
            return f"{key!r} should be {want}"
        if not isinstance(value, py):
            return f"{key!r} should be {want}"
    return None
