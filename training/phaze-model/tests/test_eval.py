"""evaluate.py's step grading against a local stand-in for an OpenAI-compatible
server: a model that does what the recorded run did scores full marks, one
that never calls a tool scores none, one whose edit misses scores none on
the edit."""

import json
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from types import SimpleNamespace

import pytest

import evaluate as ev
from test_format import sample

FILE = "def add(a, b):\n    return a - b\n"


def reply_for(model: str, messages: list[dict]) -> dict:
    step = sum(1 for m in messages if m["role"] == "assistant")
    if model == "silent":
        return {"role": "assistant", "content": "I can't do that."}
    calls = {
        0: ("read_file", {"path": "calc.py"}),
        1: ("edit_file", {"path": "calc.py", "old_text": "a - b" if model == "good" else "a * b", "new_text": "a + b"}),
    }
    if step in calls:
        name, args = calls[step]
        return {
            "role": "assistant",
            "content": "",
            "tool_calls": [{"id": "x", "type": "function", "function": {"name": name, "arguments": json.dumps(args)}}],
        }
    return {"role": "assistant", "content": "Fixed."}


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert body["tools"] and body["temperature"] == 0
        out = {
            "choices": [{"message": reply_for(body["model"], body["messages"])}],
            "usage": {"completion_tokens": 7},
        }
        data = json.dumps(out).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):
        pass


@pytest.fixture()
def server():
    httpd = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{httpd.server_port}/v1"
    httpd.shutdown()


def test_grading(server, tmp_path, capsys):
    s = sample()
    s.update(id="v1", source="commits", group="g", meta={"path": "calc.py", "file_before": FILE})
    val = tmp_path / "val.jsonl"
    val.write_text(json.dumps(s) + "\n")
    out = tmp_path / "results.json"
    args = SimpleNamespace(
        data=str(val), model=["good", "silent", "misses"], base_url=server, api_key="k",
        limit=10, max_tokens=100, timeout=10, extra=None, out=str(out),
    )
    ev.grade_tool_calls(args)
    r = json.loads(out.read_text())
    good, silent, misses = r["good"], r["silent"], r["misses"]
    for k in ("called", "schema_ok", "same_tool", "same_path", "anchor_ok", "exact_edit", "stopped"):
        assert good[k] == 1.0, k
    assert good["mean_output_tokens"] == 7 and good["request_errors"] == 0
    assert silent["called"] == 0.0 and silent["exact_edit"] == 0.0 and silent["stopped"] == 1.0
    assert misses["same_tool"] == 1.0 and misses["anchor_ok"] == 0.0 and misses["exact_edit"] == 0.0
    assert "exact_edit" in capsys.readouterr().out


def test_apply_calls_follows_phaze_rules():
    calls = [{"name": "edit_file", "arguments": {"path": "f", "old_text": "x", "new_text": "y"}}]
    assert ev.apply_calls("x x", calls, "f") == (False, None)  # ambiguous: Phaze refuses
    assert ev.apply_calls("x", calls, "f") == (True, "y")
    calls[0]["arguments"]["replace_all"] = True
    assert ev.apply_calls("x x", calls, "f") == (False, "y y")
