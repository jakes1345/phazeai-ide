#!/usr/bin/env python3
"""Compare the base model with the Phaze model.

Two checks, run against models you serve yourself (Ollama, or PhazeAI's
llama-server), so nothing here costs money:

**tool-calls**: replays the held-out agent runs (`val.jsonl`, from
repositories the model never trained on) one step at a time. At each step
the model gets the conversation so far, exactly as Phaze sent it, and its
answer is graded against what the real run did:

    called       answered with a tool call when one was due
    schema_ok    the call names a real tool with valid arguments
    same_tool    the same tool the run used
    same_path    the same file
    anchor_ok    an edit's old_text occurs exactly once in the file (Phaze
                 refuses an edit whose text is missing or ambiguous)
    exact_edit   the step's edits turn the file into the commit's version
    stopped      answered in text, with no call, once the work was done
    tokens       output tokens per step (lower is cheaper and faster)

    python training/phaze-model/evaluate.py tool-calls --model qwen3.5:9b --model phaze-9b

**agent**: runs `phazeai eval` (real tasks in `evals/`, graded by hidden
tests) once per model and compares how many each solved and what it used:

    python training/phaze-model/evaluate.py agent --provider ollama \\
        --model qwen3.5:9b --model phaze-9b --runs 3
"""

from __future__ import annotations

import argparse
import json
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent.parent
sys.path.insert(0, str(HERE))

from phaze_format import check_call  # noqa: E402

METRICS = ["called", "schema_ok", "same_tool", "same_path", "anchor_ok", "exact_edit", "stopped"]


def to_wire(messages: list[dict]) -> list[dict]:
    """Messages as the OpenAI-compatible API takes them (arguments as text)."""
    out = []
    for m in messages:
        w = {"role": m["role"], "content": m.get("content") or ""}
        if m.get("tool_calls"):
            w["tool_calls"] = [
                {
                    "id": c.get("id") or f"call_{i}",
                    "type": "function",
                    "function": {
                        "name": c["function"]["name"],
                        "arguments": json.dumps(c["function"]["arguments"], ensure_ascii=False),
                    },
                }
                for i, c in enumerate(m["tool_calls"])
            ]
        if m.get("tool_call_id"):
            w["tool_call_id"] = m["tool_call_id"]
        out.append(w)
    return out


def chat(base_url: str, api_key: str, body: dict, timeout: float) -> dict:
    req = urllib.request.Request(
        base_url.rstrip("/") + "/chat/completions",
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {api_key}"},
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read())


def parse_calls(message: dict) -> list[dict] | None:
    """The model's tool calls with parsed arguments; None when one of them
    is not valid JSON."""
    calls = []
    for c in message.get("tool_calls") or []:
        fn = c.get("function") or {}
        raw = fn.get("arguments")
        try:
            args = json.loads(raw) if isinstance(raw, str) else (raw or {})
        except json.JSONDecodeError:
            return None
        calls.append({"name": fn.get("name"), "arguments": args})
    return calls


def apply_calls(text: str, calls: list[dict], path: str) -> tuple[bool, str | None]:
    """(first anchor unique, resulting text) for the edit_file calls on `path`,
    applied as Phaze's edit tool does; text None when one fails."""
    first_ok = None
    for c in calls:
        a = c["arguments"]
        if c["name"] == "write_file" and a.get("path") == path and isinstance(a.get("content"), str):
            text = a["content"]
            first_ok = True if first_ok is None else first_ok
            continue
        if c["name"] != "edit_file" or a.get("path") != path:
            continue
        old, new = a.get("old_text"), a.get("new_text")
        if not isinstance(old, str) or not isinstance(new, str) or not old:
            return bool(first_ok), None
        count = text.count(old)
        if first_ok is None:
            first_ok = count == 1
        if count != 1:
            if a.get("replace_all") and count:
                text = text.replace(old, new)
                continue
            return bool(first_ok), None
        text = text.replace(old, new, 1)
    return bool(first_ok), text


def steps_of(sample: dict):
    """(index, reference message) of each assistant turn to grade."""
    for i, m in enumerate(sample["messages"]):
        if m["role"] == "assistant" and i > 0:
            yield i, m


def grade_tool_calls(args) -> None:
    rows = []
    with open(args.data, encoding="utf-8") as f:
        for line in f:
            row = json.loads(line)
            if row.get("source") == "commits":
                rows.append(row)
    rows = rows[: args.limit]
    if not rows:
        sys.exit(f"no held-out agent runs in {args.data}")
    extra = json.loads(args.extra) if args.extra else {}
    results = {}
    for model in args.model:
        totals = {k: [] for k in METRICS}
        tokens = []
        errors = 0
        started = time.time()
        for n, sample in enumerate(rows, 1):
            meta = sample.get("meta") or {}
            path = meta.get("path")
            before = meta.get("file_before")
            for i, ref in steps_of(sample):
                body = {
                    "model": model,
                    "messages": to_wire(sample["messages"][:i]),
                    "tools": sample.get("tools") or [],
                    "temperature": 0,
                    "max_tokens": args.max_tokens,
                    "stream": False,
                    **extra,
                }
                try:
                    resp = chat(args.base_url, args.api_key, body, args.timeout)
                except (urllib.error.URLError, TimeoutError, json.JSONDecodeError) as e:
                    errors += 1
                    if errors == 1:
                        print(f"  {model}: request failed: {e}", file=sys.stderr)
                    continue
                msg = (resp.get("choices") or [{}])[0].get("message") or {}
                usage = resp.get("usage") or {}
                if "completion_tokens" in usage:
                    tokens.append(usage["completion_tokens"])
                calls = parse_calls(msg)
                ref_calls = [
                    {"name": c["function"]["name"], "arguments": c["function"]["arguments"]}
                    for c in ref.get("tool_calls") or []
                ]
                if not ref_calls:
                    totals["stopped"].append(bool(calls is not None and not calls))
                    continue
                called = bool(calls)
                totals["called"].append(called)
                if not called:
                    for k in ("schema_ok", "same_tool", "same_path"):
                        totals[k].append(False)
                    if ref_calls[0]["name"] in ("edit_file", "write_file") and before is not None:
                        totals["anchor_ok"].append(False)
                        totals["exact_edit"].append(False)
                    continue
                totals["schema_ok"].append(all(check_call(c, sample.get("tools")) is None for c in calls))
                totals["same_tool"].append(calls[0]["name"] == ref_calls[0]["name"])
                ref_path = ref_calls[0]["arguments"].get("path")
                if ref_path is not None:
                    totals["same_path"].append(calls[0]["arguments"].get("path") == ref_path)
                if ref_calls[0]["name"] in ("edit_file", "write_file") and before is not None and path:
                    _, want = apply_calls(before, ref_calls, path)
                    anchor, got = apply_calls(before, calls, path)
                    totals["anchor_ok"].append(anchor)
                    totals["exact_edit"].append(got is not None and got == want)
            if n % 25 == 0:
                print(f"  {model}: {n}/{len(rows)} runs", flush=True)
        summary = {k: (round(sum(v) / len(v), 3) if v else None) for k, v in totals.items()}
        summary["steps"] = sum(len(v) for k, v in totals.items() if k in ("called", "stopped"))
        summary["mean_output_tokens"] = round(statistics.mean(tokens), 1) if tokens else None
        summary["request_errors"] = errors
        summary["seconds"] = round(time.time() - started)
        results[model] = summary

    print_table(results, METRICS + ["mean_output_tokens", "steps", "request_errors"])
    if args.out:
        Path(args.out).write_text(json.dumps(results, indent=2) + "\n")
        print(f"Results written to {args.out}")


def print_table(results: dict, keys: list[str]) -> None:
    models = list(results)
    width = max(20, *(len(m) + 2 for m in models))
    print("\n" + "metric".ljust(22) + "".join(m.ljust(width) for m in models))
    for k in keys:
        cells = []
        for m in models:
            v = results[m].get(k)
            cells.append(("-" if v is None else str(v)).ljust(width))
        print(k.ljust(22) + "".join(cells))


def find_phazeai(explicit: str | None) -> str:
    if explicit:
        return explicit
    for profile in ("release", "debug"):
        p = REPO_ROOT / "target" / profile / "phazeai"
        if p.is_file():
            return str(p)
    found = shutil.which("phazeai")
    if found:
        return found
    sys.exit("phazeai not found: build it (cargo build --release -p phazeai-cli) or pass --phazeai")


def run_agent_evals(args) -> None:
    phazeai = find_phazeai(args.phazeai)
    results = {}
    with tempfile.TemporaryDirectory(prefix="phaze-eval-") as tmp:
        for model in args.model:
            out = Path(tmp) / f"{len(results)}.jsonl"
            cmd = [phazeai, "eval", args.evals, "--model", model, "--runs", str(args.runs), "--out", str(out)]
            if args.provider:
                cmd += ["--provider", args.provider]
            print("$ " + " ".join(cmd), flush=True)
            subprocess.run(cmd, check=False)
            runs = [json.loads(l) for l in out.read_text().splitlines() if l.strip()] if out.is_file() else []
            graded = [r for r in runs if not r.get("error")]
            def mean(key):
                vals = [r[key] for r in graded if r.get(key) is not None]
                return round(statistics.mean(vals), 1) if vals else None
            results[model] = {
                "solved": f"{sum(r['solved'] for r in graded)}/{len(graded)}",
                "solved_rate": round(sum(r["solved"] for r in graded) / len(graded), 3) if graded else None,
                "mean_input_tokens": mean("input_tokens"),
                "mean_output_tokens": mean("output_tokens"),
                "mean_seconds": mean("agent_seconds"),
                "ungraded": len(runs) - len(graded),
            }
    print_table(results, ["solved", "solved_rate", "mean_input_tokens", "mean_output_tokens", "mean_seconds", "ungraded"])
    if args.out:
        Path(args.out).write_text(json.dumps(results, indent=2) + "\n")


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)

    t = sub.add_parser("tool-calls", help="grade each step of held-out agent runs")
    t.add_argument("--model", action="append", required=True, help="model name (repeat to compare)")
    t.add_argument("--data", default=str(HERE / "data" / "val.jsonl"))
    t.add_argument("--base-url", default="http://127.0.0.1:11434/v1", help="OpenAI-compatible endpoint (Ollama by default)")
    t.add_argument("--api-key", default="local")
    t.add_argument("--limit", type=int, default=200, help="held-out runs to use")
    t.add_argument("--max-tokens", type=int, default=4096)
    t.add_argument("--timeout", type=float, default=300)
    t.add_argument(
        "--extra",
        help='more request fields as JSON, e.g. \'{"chat_template_kwargs": {"enable_thinking": false}}\' for llama-server',
    )
    t.add_argument("--out", help="write the results as JSON here")
    t.set_defaults(func=grade_tool_calls)

    a = sub.add_parser("agent", help="run phazeai eval for each model")
    a.add_argument("--model", action="append", required=True)
    a.add_argument("--provider", default="ollama")
    a.add_argument("--runs", type=int, default=3)
    a.add_argument("--evals", default=str(REPO_ROOT / "evals"))
    a.add_argument("--phazeai", help="path to the phazeai binary")
    a.add_argument("--out")
    a.set_defaults(func=run_agent_evals)

    args = p.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
