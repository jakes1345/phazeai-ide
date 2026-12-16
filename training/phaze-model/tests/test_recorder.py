"""The commit → Phaze agent run path, through the real recorder
(`examples/replay_trajectory`) and PhazeAI's real tools.

Skipped unless the recorder is built:
    cargo build -p phazeai-cli --example replay_trajectory
"""

import json
import random
from pathlib import Path

import pytest

import prepare_data as pd
from phaze_format import sample_from_requests

REPO_ROOT = Path(__file__).resolve().parents[3]
RECORDER = next(
    (
        p
        for p in (
            REPO_ROOT / "target" / "release" / "examples" / "replay_trajectory",
            REPO_ROOT / "target" / "debug" / "examples" / "replay_trajectory",
        )
        if p.is_file()
    ),
    None,
)
pytestmark = pytest.mark.skipif(RECORDER is None, reason="recorder not built")

OLD = """\
import os


def load_settings(path):
    with open(path) as f:
        return f.read()


def save_settings(path, text):
    with open(path, "w") as f:
        f.write(text)
"""
NEW = """\
import json
import os


def load_settings(path):
    with open(path) as f:
        return json.load(f)


def save_settings(path, settings):
    with open(path, "w") as f:
        json.dump(settings, f, indent=2)
"""


def candidate(old=OLD, new=NEW, path="app/settings.py"):
    return {
        "repos": "someone/tiny-app",
        "path": path,
        "old": old,
        "new": new,
        "subject": "Store settings as JSON",
        "lang": "Python",
        "license": "mit",
        "commit": "0123456789abcdef",
    }


NEIGHBORS = {"app/__init__.py": "", "README.md": "# tiny app\n", "app/main.py": "print('hi')\n"}


@pytest.fixture()
def recorder(tmp_path):
    rec = pd.Recorder(RECORDER, tmp_path / "scratch")
    yield rec
    rec.close()


def run(recorder, tmp_path, cand, rng):
    root = tmp_path / "jobs" / "1" / "tiny-app"
    job, meta = pd.commit_job(cand, root, NEIGHBORS, rng)
    result = recorder.run(job)
    written = (root / cand["path"]).read_text()
    return job, meta, result, written, root


@pytest.mark.parametrize("seed", range(6))
def test_commit_becomes_a_phaze_run_that_reproduces_it(recorder, tmp_path, seed):
    rng = random.Random(seed)
    job, meta, result, written, root = run(recorder, tmp_path, candidate(), rng)
    assert result["ok"], result.get("error")
    assert all(t["success"] for t in result["tool_results"]), result["tool_results"]
    assert written == NEW

    sample = pd.unhome(sample_from_requests(result["requests"], result["reply"]), str(root.parent))
    msgs = sample["messages"]
    assert msgs[0]["role"] == "system" and msgs[0]["content"].startswith("You are PhazeAI")
    assert f"- Working directory: {pd.SHOWN_HOME}/tiny-app" in msgs[0]["content"]
    assert str(tmp_path) not in json.dumps(sample)
    assert msgs[1] == {"role": "user", "content": job["prompt"]}
    names = {t["function"]["name"] for t in sample["tools"]}
    assert {"read_file", "edit_file", "grep", "glob", "write_file"} <= names
    calls = [c["function"]["name"] for m in msgs if m["role"] == "assistant" for c in m.get("tool_calls") or []]
    assert calls[-1] in ("edit_file", "write_file")
    assert "read_file" in calls
    if meta["variant"] in ("grep", "glob"):
        assert cand_path_in(msgs[3]["content"])
    # Every tool result is the real one.
    for m in msgs:
        if m["role"] == "tool":
            assert not m["content"].startswith("Error"), m["content"]
    assert msgs[-1]["role"] == "assistant" and "app/settings.py" in msgs[-1]["content"]


def cand_path_in(text):
    return "app/settings.py" in text


def test_new_file_is_written_whole(recorder, tmp_path):
    cand = candidate(old="", new="VERSION = '1.0'\n", path="app/version.py")
    job, meta, result, written, _ = run(recorder, tmp_path, cand, random.Random(0))
    assert result["ok"] and written == "VERSION = '1.0'\n"
    assert [c["name"] for t in job["turns"] for c in t.get("tool_calls", [])] == ["write_file"]


def test_a_wrong_edit_is_caught(recorder, tmp_path):
    """A run whose edit does not produce the commit's file is detectable:
    the anchor is missing, so Phaze's edit tool reports an error."""
    cand = candidate()
    root = tmp_path / "jobs" / "2" / "tiny-app"
    job, _ = pd.commit_job(cand, root, NEIGHBORS, random.Random(1))
    for turn in job["turns"]:
        for call in turn.get("tool_calls", []):
            if call["name"] == "edit_file":
                args = json.loads(call["arguments"])
                args["old_text"] = "not in the file"
                call["arguments"] = json.dumps(args)
    result = recorder.run(job)
    assert result["ok"]
    assert not all(t["success"] for t in result["tool_results"])
    assert (root / "app/settings.py").read_text() == OLD


def test_candidate_filters():
    good = {
        "license": "mit", "old_file": "a.py", "new_file": "a.py", "subject": "Fix the parser for empty input",
        "old_contents": "x = 1\n", "new_contents": "x = 2\n", "repos": "a/b", "lang": "Python", "commit": "c",
    }
    assert pd.commit_candidate(good) is not None
    assert pd.commit_candidate({**good, "license": "agpl-3.0"}) is None
    assert pd.commit_candidate({**good, "license": "unknown"}) is None
    assert pd.commit_candidate({**good, "new_file": "b.py"}) is None
    assert pd.commit_candidate({**good, "old_file": "../x.py", "new_file": "../x.py"}) is None
    assert pd.commit_candidate({**good, "old_file": ".github/x.yml", "new_file": ".github/x.yml"}) is None
    assert pd.commit_candidate({**good, "subject": "Merge branch 'dev'"}) is None
    assert pd.commit_candidate({**good, "new_contents": "x = 1\r\n"}) is None
