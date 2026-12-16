import json

from phaze_format import (
    EMPTY_THINK,
    check_call,
    encode,
    render,
    sample_from_requests,
    train_spans,
    wire_to_messages,
)

TOOLS = [
    {
        "type": "function",
        "function": {
            "name": "edit_file",
            "description": "Replace old_text with new_text in a file.",
            "parameters": {
                "type": "object",
                "properties": {
                    "new_text": {"type": "string"},
                    "old_text": {"type": "string"},
                    "path": {"type": "string"},
                    "replace_all": {"type": "boolean"},
                },
                "required": ["path", "old_text", "new_text"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "Read a file.",
            "parameters": {
                "type": "object",
                "properties": {"limit": {"type": "integer"}, "path": {"type": "string"}},
                "required": ["path"],
            },
        },
    },
]

# A request the way Phaze sends it (see the recorder's output).
REQUEST = {
    "messages": [
        {"role": "system", "content": "You are PhazeAI, a coding agent."},
        {"role": "user", "content": "Fix add() in calc.py"},
        {
            "role": "assistant",
            "content": "",
            "tool_calls": [
                {"id": "call_0", "type": "function",
                 "function": {"name": "read_file", "arguments": "{\"path\":\"calc.py\"}"}}
            ],
        },
        {"role": "tool", "tool_call_id": "call_0", "content": "1\tdef add(a, b):\n\t    return a - b"},
        {
            "role": "assistant",
            "content": "",
            "tool_calls": [
                {"id": "call_1", "type": "function",
                 "function": {"name": "edit_file",
                              "arguments": "{\"path\":\"calc.py\",\"old_text\":\"a - b\",\"new_text\":\"a + b\"}"}}
            ],
        },
        {"role": "tool", "tool_call_id": "call_1", "content": "Edited calc.py (1 replacement)"},
    ],
    "tools": TOOLS,
}


def sample():
    return sample_from_requests([REQUEST], "Fixed `add()`.")


def test_arguments_are_parsed_in_wire_order():
    msgs = wire_to_messages(REQUEST["messages"])
    args = msgs[4]["tool_calls"][0]["function"]["arguments"]
    assert list(args) == ["path", "old_text", "new_text"]
    assert msgs[3]["role"] == "tool" and msgs[3]["tool_call_id"] == "call_0"


def test_rendering_uses_qwen_tool_call_format(tokenizer):
    text = render(tokenizer, sample())
    assert "<tools>\n" + json.dumps(TOOLS[0]) in text
    assert "<tool_call>\n<function=edit_file>\n<parameter=path>\ncalc.py\n</parameter>" in text
    assert "<tool_response>\nEdited calc.py (1 replacement)\n</tool_response>" in text
    # Turns with no recorded reasoning get the empty think block.
    assert text.count(EMPTY_THINK) == 3


def test_only_assistant_output_is_trained(tokenizer):
    s = sample()
    text = render(tokenizer, s)
    spans = train_spans(text)
    assert len(spans) == 3
    trained = "".join(text[a:b] for a, b in spans)
    assert "<function=read_file>" in trained and "<function=edit_file>" in trained
    assert "Fixed `add()`." in trained
    assert trained.count("<|im_end|>") == 3
    for not_trained in ("PhazeAI", "Fix add()", "<tool_response>", "Edited calc.py", "<think>"):
        assert not_trained not in trained

    enc = encode(tokenizer, s, max_len=10_000)
    assert enc is not None and len(enc.input_ids) == len(enc.labels)
    learned = tokenizer.decode([t for t, l in zip(enc.input_ids, enc.labels) if l != -100])
    assert learned.replace(" ", "") == trained.replace(" ", "")


def test_reasoning_that_was_recorded_is_trained(tokenizer):
    s = {
        "messages": [
            {"role": "user", "content": "What's 2+2?"},
            {"role": "assistant", "content": "<think>\nAdd them.\n</think>\n\n4"},
        ],
        "tools": None,
    }
    text = render(tokenizer, s)
    (span,) = train_spans(text)
    assert text[span[0] : span[1]].startswith("<think>\nAdd them.")


def test_too_long_is_dropped(tokenizer):
    assert encode(tokenizer, sample(), max_len=20) is None


def test_check_call():
    assert check_call({"name": "read_file", "arguments": {"path": "a"}}, TOOLS) is None
    assert "unknown tool" in check_call({"name": "rm", "arguments": {}}, TOOLS)
    assert "missing" in check_call({"name": "edit_file", "arguments": {"path": "a"}}, TOOLS)
    assert "unknown parameter" in check_call({"name": "read_file", "arguments": {"path": "a", "x": 1}}, TOOLS)
    assert "integer" in check_call({"name": "read_file", "arguments": {"path": "a", "limit": "3"}}, TOOLS)
    assert "integer" in check_call({"name": "read_file", "arguments": {"path": "a", "limit": True}}, TOOLS)
