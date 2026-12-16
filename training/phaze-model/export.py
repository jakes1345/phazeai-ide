#!/usr/bin/env python3
"""Turn a trained adapter into the Phaze model: merged weights, GGUF files
for PhazeAI's built-in llama.cpp and Ollama, and a model card.

    python training/phaze-model/export.py --adapter training/phaze-model/output/adapter \\
        --llama-cpp ~/llama.cpp --quant Q4_K_M --ollama

Steps:

1. **Merge.** The adapter is added into the base model's own checkpoint one
   safetensors file at a time (W += scale · B·A, in float32, saved in the
   base's dtype), so it needs about one shard of RAM (~5 GB for the 9B), not
   the whole model. The result has exactly the base's layout, picture
   encoder included, so every tool that reads Qwen3.5 reads it.
2. **GGUF** (with `--llama-cpp`, a llama.cpp checkout with `llama-quantize`
   built): `convert_hf_to_gguf.py` to bf16, then `llama-quantize` to each
   `--quant`. The chat template goes into the GGUF from the checkpoint, which
   is what `llama-server --jinja` (PhazeAI Local) uses.
3. **Ollama** (with `--ollama`): a Modelfile that takes the template and
   settings of the `qwen3.5:9b` model you already have (`ollama show
   --modelfile`) with this GGUF as its weights, then `ollama create`.

Disk: the merged checkpoint is as big as the base (19 GB for the 9B), the
bf16 GGUF as well, and Q4_K_M about 5.6 GB. The bf16 GGUF is deleted after
quantizing unless `--keep-bf16`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import re
import shutil
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
WEIGHT_FILES = re.compile(r"\.(safetensors|bin|pt|pth|gguf)$")


def resolve_base(base: str, revision: str | None) -> Path:
    path = Path(base).expanduser()
    if path.is_dir():
        return path
    from huggingface_hub import snapshot_download

    print(f"Downloading {base} (weights, config, tokenizer)…", flush=True)
    return Path(
        snapshot_download(
            base,
            revision=revision,
            allow_patterns=["*.safetensors", "*.json", "*.jinja", "*.txt", "LICENSE*", "*.model"],
        )
    )


def adapter_scale(cfg: dict) -> float:
    if cfg.get("use_dora"):
        sys.exit("This adapter uses DoRA, which this merge does not handle.")
    if cfg.get("rank_pattern") or cfg.get("alpha_pattern"):
        sys.exit("This adapter has per-layer ranks (rank_pattern/alpha_pattern), which this merge does not handle.")
    if cfg.get("fan_in_fan_out"):
        sys.exit("This adapter was trained with fan_in_fan_out, which this merge does not handle.")
    r = cfg["r"]
    alpha = cfg.get("lora_alpha", r)
    return alpha / math.sqrt(r) if cfg.get("use_rslora") else alpha / r


def base_key_candidates(module: str) -> list[str]:
    """Names the base checkpoint may give the weight of adapter `module`
    (e.g. `model.layers.3.mlp.up_proj`): the text model's own, or the one
    inside Qwen3.5's vision-language checkpoint."""
    keys = [module + ".weight"]
    if module.startswith("model.") and not module.startswith("model.language_model."):
        keys.append("model.language_model." + module[len("model.") :] + ".weight")
    return keys


def load_adapter(adapter: Path) -> tuple[dict, dict]:
    """The adapter's config and its (A, B) pairs by module name."""
    from safetensors.torch import load_file

    cfg = json.loads((adapter / "adapter_config.json").read_text())
    weights = load_file(str(adapter / "adapter_model.safetensors"))
    pairs: dict[str, dict] = {}
    for key, tensor in weights.items():
        m = re.match(r"^base_model\.model\.(.+)\.lora_([AB])(?:\.default)?\.weight$", key)
        if not m:
            sys.exit(f"unexpected tensor in the adapter: {key}")
        pairs.setdefault(m.group(1), {})[m.group(2)] = tensor
    for module, ab in pairs.items():
        if set(ab) != {"A", "B"}:
            sys.exit(f"the adapter has only half of {module}")
    return cfg, pairs


def merge(base_dir: Path, adapter: Path, out: Path) -> None:
    import torch
    from safetensors import safe_open
    from safetensors.torch import save_file

    cfg, pairs = load_adapter(adapter)
    scale = adapter_scale(cfg)
    shards = sorted(base_dir.glob("*.safetensors"))
    if not shards:
        sys.exit(f"no .safetensors files in {base_dir}")

    # Which shard holds which weight.
    where: dict[str, Path] = {}
    for shard in shards:
        with safe_open(str(shard), framework="pt") as f:
            for key in f.keys():
                where[key] = shard
    plan: dict[Path, dict[str, str]] = {}
    for module in pairs:
        key = next((k for k in base_key_candidates(module) if k in where), None)
        if key is None:
            sys.exit(f"the base model has no weight for adapter module {module}")
        plan.setdefault(where[key], {})[key] = module

    out.mkdir(parents=True, exist_ok=True)
    for f in base_dir.iterdir():
        if f.is_file() and not WEIGHT_FILES.search(f.name):
            shutil.copy2(f, out / f.name)
    merged = 0
    for shard in shards:
        tensors = {}
        with safe_open(str(shard), framework="pt") as f:
            metadata = f.metadata() or {}
            for key in f.keys():
                tensors[key] = f.get_tensor(key)
        for key, module in plan.get(shard, {}).items():
            w = tensors[key]
            a = pairs[module]["A"].to(torch.float32)
            b = pairs[module]["B"].to(torch.float32)
            delta = (b @ a) * scale
            if delta.shape != w.shape:
                sys.exit(f"{module}: adapter shape {tuple(delta.shape)} does not fit {tuple(w.shape)}")
            tensors[key] = (w.to(torch.float32) + delta).to(w.dtype).contiguous()
            merged += 1
        save_file(tensors, str(out / shard.name), metadata={**metadata, "format": "pt"})
        print(f"  {shard.name}: {len(plan.get(shard, {}))} layers merged", flush=True)
        del tensors
    if merged != len(pairs):
        sys.exit(f"merged {merged} of {len(pairs)} adapter layers")
    print(f"Merged {merged} layers (scale {scale:g}) into {out}")


def sha256_of(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def find_quantize(llama_cpp: Path) -> Path:
    for candidate in (
        llama_cpp / "build" / "bin" / "llama-quantize",
        llama_cpp / "build" / "bin" / "Release" / "llama-quantize.exe",
        llama_cpp / "llama-quantize",
    ):
        if candidate.is_file():
            return candidate
    found = shutil.which("llama-quantize")
    if found:
        return Path(found)
    sys.exit(
        f"llama-quantize not found under {llama_cpp}. Build llama.cpp first "
        "(cmake -B build && cmake --build build --config Release -j)."
    )


def to_gguf(merged: Path, llama_cpp: Path, name: str, quants: list[str], keep_bf16: bool) -> list[Path]:
    convert = llama_cpp / "convert_hf_to_gguf.py"
    if not convert.is_file():
        sys.exit(f"{convert} not found: --llama-cpp must point at a llama.cpp source checkout")
    quantize = find_quantize(llama_cpp)
    out_dir = merged.parent / "gguf"
    out_dir.mkdir(parents=True, exist_ok=True)
    bf16 = out_dir / f"{name}-BF16.gguf"
    print("Converting to GGUF (bf16)…", flush=True)
    subprocess.run(
        [sys.executable, str(convert), str(merged), "--outtype", "bf16", "--outfile", str(bf16)],
        check=True,
    )
    files = []
    for q in quants:
        target = out_dir / f"{name}-{q}.gguf"
        print(f"Quantizing to {q}…", flush=True)
        subprocess.run([str(quantize), str(bf16), str(target), q], check=True)
        files.append(target)
    if keep_bf16:
        files.append(bf16)
    else:
        bf16.unlink()
    return files


def ollama_create(gguf: Path, name: str, ollama_base: str) -> None:
    """`ollama create name`, with the chat template and settings of
    `ollama_base` (the stock Qwen3.5 model) and this GGUF's weights."""
    if not shutil.which("ollama"):
        sys.exit("ollama is not installed or not on PATH")
    shown = subprocess.run(
        ["ollama", "show", "--modelfile", ollama_base], capture_output=True, text=True
    )
    if shown.returncode != 0:
        sys.exit(f"`ollama show --modelfile {ollama_base}` failed: pull it first (ollama pull {ollama_base})")
    kept = [
        line
        for line in shown.stdout.splitlines()
        if line.strip() and not line.startswith("#") and not line.upper().startswith("FROM ")
    ]
    modelfile = gguf.parent / f"Modelfile.{name}"
    modelfile.write_text(f"FROM ./{gguf.name}\n" + "\n".join(kept) + "\n")
    subprocess.run(["ollama", "create", name, "-f", str(modelfile)], cwd=gguf.parent, check=True)
    print(f"Ollama model `{name}` created. Try: ollama run {name}")


MODEL_CARD = """\
---
license: apache-2.0
base_model: {base}
tags: [phazeai, code, agent, tool-use]
---

# {name}

A fine-tune of [{base}](https://huggingface.co/{base}) for
[PhazeAI](https://github.com/jakes1345/phazeai-ide): trained on PhazeAI's own
tool calls and edit format (`read_file`, `grep`, `edit_file`, ...), recorded
from PhazeAI's agent working through real commits, plus coding answers and
general tool use. Made with LoRA (rank {rank}) and merged into the base.

License: Apache-2.0, like the base model. See ATTRIBUTION.md for the training
data and its licenses.
"""


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--adapter", default=str(HERE / "output" / "adapter"))
    p.add_argument("--base", help="base model; default: the one the adapter was trained on")
    p.add_argument("--revision", help="base model revision")
    p.add_argument("--out", default=str(HERE / "output" / "merged"))
    p.add_argument("--name", default="phaze-9b", help="model name for files and Ollama")
    p.add_argument("--llama-cpp", help="llama.cpp source checkout (with llama-quantize built) to make GGUF files")
    p.add_argument("--quant", nargs="+", default=["Q4_K_M"], help="GGUF types, e.g. Q4_K_M Q5_K_M Q8_0")
    p.add_argument("--keep-bf16", action="store_true", help="keep the bf16 GGUF")
    p.add_argument("--ollama", action="store_true", help="create an Ollama model from the first GGUF")
    p.add_argument("--ollama-base", default="qwen3.5:9b", help="Ollama model whose template to reuse")
    p.add_argument("--delete-merged", action="store_true", help="delete the merged checkpoint after making GGUF files")
    args = p.parse_args()

    adapter = Path(args.adapter)
    cfg = json.loads((adapter / "adapter_config.json").read_text())
    base = args.base or cfg.get("base_model_name_or_path")
    if not base:
        sys.exit("--base is needed: the adapter does not name its base model")
    base_dir = resolve_base(base, args.revision)
    out = Path(args.out)
    print(f"Merging {adapter} into {base}…", flush=True)
    merge(base_dir, adapter, out)

    (out / "README.md").write_text(MODEL_CARD.format(base=base, name=args.name, rank=cfg["r"]))
    attribution = HERE / "data" / "ATTRIBUTION.md"
    if attribution.is_file():
        shutil.copy2(attribution, out / "ATTRIBUTION.md")

    if args.llama_cpp:
        files = to_gguf(out, Path(args.llama_cpp).expanduser(), args.name, args.quant, args.keep_bf16)
        print("\nGGUF files (size and SHA-256, for PhazeAI's model catalog once they are hosted):")
        for f in files:
            print(f"  {f}  {f.stat().st_size} bytes  {sha256_of(f)}")
        if args.ollama:
            ollama_create(files[0], args.name, args.ollama_base)
        if args.delete_merged:
            shutil.rmtree(out)
    elif args.ollama:
        sys.exit("--ollama needs --llama-cpp (Ollama is given the GGUF file)")


if __name__ == "__main__":
    main()
