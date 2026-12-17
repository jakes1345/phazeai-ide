"""prepare_data.py end to end, offline: the three datasets are replaced by
small local files in their real formats (CommitPackFT's JSON lines, the
NVIDIA sets' parquet columns), everything else is the real pipeline,
recorder included."""

import json
import sys

import pytest

import prepare_data as pd
from test_recorder import NEW, OLD, RECORDER

pytestmark = pytest.mark.skipif(RECORDER is None, reason="recorder not built")


def commit_rows():
    base = {
        "old_file": "app/settings.py", "new_file": "app/settings.py", "lang": "Python",
        "old_contents": OLD, "new_contents": NEW, "subject": "Store settings as JSON",
        "message": "Store settings as JSON\n",
    }
    rows = []
    for i in range(12):
        rows.append({**base, "commit": f"{i:040x}", "repos": f"owner/app{i}", "license": "mit",
                     "subject": f"Store settings as JSON (part {i})"})
    rows.append({**base, "commit": "a" * 40, "repos": "owner/gpl", "license": "agpl-3.0"})
    # Another file of one picked repository, which becomes a neighbor.
    rows.append({**base, "commit": "b" * 40, "repos": "owner/app0", "license": "mit",
                 "old_file": "app/util.py", "new_file": "app/util.py",
                 "old_contents": "def helper():\n    return 1\n", "new_contents": "def helper():\n    return 2\n",
                 "subject": "Return two from the helper"})
    return rows


def write_parquet(path, rows):
    import pyarrow as pa
    import pyarrow.parquet as pq

    pq.write_table(pa.Table.from_pylist(rows), path)


@pytest.fixture()
def fake_hub(tmp_path, monkeypatch):
    jsonl = tmp_path / "python.jsonl"
    jsonl.write_text("\n".join(json.dumps(r) for r in commit_rows()) + "\n")

    def oci_shard(n):
        path = tmp_path / f"oci-{n}.parquet"
        write_parquet(path, [
            {"id": f"q{n}-{i}", "input": f"Write a function that returns {n * 100 + i} squared.",
             "output": f"```python\ndef f():\n    return {n * 100 + i} ** 2\n```",
             "average_test_score": "1.0" if i % 3 else "0.6"}
            for i in range(9)
        ])
        return path

    tool_def = [{"type": "function", "function": {"name": "get_weather", "description": "Weather for a city.",
                 "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}}]
    def convo(gen, i):
        return {
            "uuid": f"u{gen}{i}", "license": "CC BY 4.0", "generator": gen, "version": "v1",
            "category": "tool_calling", "reasoning": "on",
            "messages": [
                {"role": "user", "content": f"Weather in city {i} ({gen})?", "tool_calls": []},
                {"role": "assistant", "content": "<think>\nLook it up.\n</think>", "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "get_weather", "arguments": json.dumps({"city": f"c{i}"})}}]},
                {"role": "tool", "content": "{\"temp\": 20}", "tool_calls": []},
                {"role": "assistant", "content": "<think>\nAnswer.\n</think>\n\nIt is 20 degrees.", "tool_calls": []},
            ],
            "metadata": json.dumps({"tools": tool_def}),
        }
    nem = tmp_path / "tool.parquet"
    write_parquet(nem, [convo("Qwen3-235B-A22B", i) for i in range(4)]
                  + [convo("DeepSeek-R1-0528", i) for i in range(4)]
                  + [convo("gpt-4o", i) for i in range(4)])

    def download(repo, filename, revision):
        if repo == pd.COMMITPACKFT:
            if filename == "data/python/data.jsonl":
                return jsonl
            raise FileNotFoundError(filename)
        if repo == pd.OPENCODEINSTRUCT:
            return oci_shard(int(filename.split("-")[1]))
        if repo == pd.NEMOTRON:
            if filename.startswith("data/tool-00000"):
                return nem
            raise FileNotFoundError(filename)
        raise AssertionError(repo)

    monkeypatch.setattr(pd, "hf_download", download)
    monkeypatch.setattr(pd, "hf_revision", lambda repo, rev: "offline")
    return tmp_path


def test_prepare_end_to_end(fake_hub, tmp_path, monkeypatch):
    out = tmp_path / "data"
    monkeypatch.setattr(sys, "argv", [
        "prepare_data.py", "--out", str(out), "--commits", "8", "--code", "5", "--tools", "6",
        "--languages", "python", "--recorder", str(RECORDER), "--val-fraction", "0.2",
    ])
    pd.main()
    rows = [json.loads(l) for f in ("train.jsonl", "val.jsonl") for l in (out / f).read_text().splitlines()]
    manifest = json.loads((out / "manifest.json").read_text())
    by = {}
    for r in rows:
        by.setdefault(r["source"], []).append(r)

    # Commits: only permissive repositories, each run reproduces its commit.
    commits = by["commits"]
    assert len(commits) == 8
    assert all(r["meta"]["license"] == "mit" for r in commits)
    assert not any(r["meta"]["repo"] == "owner/gpl" for r in commits)
    for r in commits:
        assert r["messages"][0]["content"].startswith("You are PhazeAI")
        assert "/tmp" not in json.dumps(r)

    # Coding answers: only those that passed every test, in Phaze's prompt.
    code = by["code"]
    assert len(code) == 5
    assert all(r["tools"] and r["messages"][0]["role"] == "system" for r in code)
    passed = {f"oci-q{n}-{i}" for n in range(50) for i in range(9) if i % 3}
    assert {r["id"] for r in code} <= passed

    # General tool use: DeepSeek and Qwen rows only.
    tools = by["tools"]
    assert len(tools) == 6
    assert {r["meta"]["generator"] for r in tools} <= {"Qwen3-235B-A22B", "DeepSeek-R1-0528"}

    assert manifest["train"] + manifest["val"] == len(rows)
    assert manifest["by_source"] == {"commits": 8, "code": 5, "tools": 6}
    assert (out / "ATTRIBUTION.md").read_text().startswith("# Training data sources")


def test_eval_tasks_are_kept_out(tmp_path):
    (tmp_path / "t").mkdir()
    (tmp_path / "t" / "task.toml").write_text(
        'prompt = "Parse a duration like 1h30m into seconds and reject anything that is not a duration"\n'
    )
    grams = pd.eval_ngrams(tmp_path)
    leaked = {"messages": [{"role": "user", "content": "Please parse a duration like 1h30m into seconds and reject anything that is not a duration, thanks"}]}
    clean = {"messages": [{"role": "user", "content": "Write a function that adds two numbers together and returns the sum of them all"}]}
    assert pd.ngrams(pd.sample_text(leaked)) & grams
    assert not pd.ngrams(pd.sample_text(clean)) & grams
