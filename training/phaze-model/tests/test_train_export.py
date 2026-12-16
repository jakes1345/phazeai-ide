"""train.py and export.py end to end on a tiny random Qwen3.5 on the CPU:
an adapter is trained on Phaze-format data, merged into the base's own
vision-language checkpoint shard by shard, and the merged model computes
exactly what the base plus adapter computes."""

import json
import subprocess
import sys
from pathlib import Path

import pytest

from test_format import sample

HERE = Path(__file__).resolve().parent.parent


@pytest.fixture(scope="module")
def trained(tiny_base, tmp_path_factory):
    data = tmp_path_factory.mktemp("data")
    rows = []
    for i in range(6):
        s = sample()
        s.update(id=f"s{i}", source="commits", group=f"g{i}", meta={})
        rows.append(json.dumps(s))
    (data / "train.jsonl").write_text("\n".join(rows) + "\n")
    (data / "val.jsonl").write_text(rows[0] + "\n")
    out = tmp_path_factory.mktemp("out")
    proc = subprocess.run(
        [
            sys.executable, str(HERE / "train.py"),
            "--base", str(tiny_base), "--data", str(data), "--out", str(out),
            "--max-steps", "3", "--grad-accum", "2", "--lr", "5e-2", "--dtype", "fp32",
            "--eval-steps", "2", "--save-steps", "100", "--logging-steps", "1",
        ],
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, proc.stdout[-3000:] + proc.stderr[-3000:]
    return out


def test_training_writes_an_adapter(trained):
    adapter = trained / "adapter"
    cfg = json.loads((adapter / "adapter_config.json").read_text())
    assert cfg["r"] == 16 and cfg["lora_alpha"] == 32
    assert set(cfg["target_modules"]) >= {"q_proj", "in_proj_qkv", "out_proj", "down_proj"}
    info = json.loads((trained / "train_info.json").read_text())
    assert info["train_conversations"] == 6
    assert "eval_loss" in info["metrics"]


def test_merge_matches_base_plus_adapter(trained, tiny_base, tmp_path):
    import torch
    from peft import PeftModel
    from transformers import AutoModelForCausalLM

    merged = tmp_path / "merged"
    proc = subprocess.run(
        [
            sys.executable, str(HERE / "export.py"),
            "--adapter", str(trained / "adapter"), "--base", str(tiny_base), "--out", str(merged),
        ],
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, proc.stdout[-3000:] + proc.stderr[-3000:]

    # The merged checkpoint keeps the base's layout: same files, same tensor names.
    from safetensors import safe_open

    def names(d):
        keys = set()
        for f in sorted(Path(d).glob("*.safetensors")):
            with safe_open(str(f), framework="pt") as h:
                keys |= set(h.keys())
        return keys

    assert names(merged) == names(tiny_base)
    assert any(k.startswith("model.visual.") for k in names(merged))
    assert (merged / "README.md").read_text().startswith("---\nlicense: apache-2.0")

    ids = torch.tensor([[5, 17, 42, 99, 7, 3, 250, 12]])
    with torch.no_grad():
        base = AutoModelForCausalLM.from_pretrained(tiny_base, dtype=torch.float32)
        base_logits = base(input_ids=ids).logits
        with_adapter = PeftModel.from_pretrained(base, trained / "adapter")
        want = with_adapter(input_ids=ids).logits
        got = AutoModelForCausalLM.from_pretrained(merged, dtype=torch.float32)(input_ids=ids).logits
    assert (want - base_logits).abs().max() > 1e-3, "the adapter changed nothing"
    assert torch.allclose(got, want, atol=1e-4), (got - want).abs().max()
