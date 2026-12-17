#!/usr/bin/env python3
"""Fine-tune the Phaze model: a LoRA adapter on Qwen3.5's language model.

    # 24 GB or more of video memory: plain LoRA in bf16
    python training/phaze-model/train.py --data training/phaze-model/data

    # 16 GB (Kaggle's T4, a 16 GB Radeon or GeForce): QLoRA, the base in 4 bits
    python training/phaze-model/train.py --data training/phaze-model/data --4bit

    # Smaller and faster first run: the 4B base fits 16 GB in bf16
    python training/phaze-model/train.py --base Qwen/Qwen3.5-4B --data ...

Only the text model is loaded (`AutoModelForCausalLM` reads the language
model out of Qwen3.5's vision-language checkpoint); the picture encoder is
left as it is, and `export.py` merges the adapter back into the full
checkpoint. The loss covers only what the model writes (see
`phaze_format.encode`).

Output: `<out>/adapter/` (the LoRA weights, a few hundred MB), checkpoints
under `<out>/checkpoints/` to resume from, and `<out>/train_info.json`.
"""

from __future__ import annotations

import argparse
import json
import math
import sys
import time
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from phaze_format import encode  # noqa: E402

# Linear layers of Qwen3.5's language model that get a LoRA adapter: the
# full-attention layers' projections, the Gated DeltaNet layers' input and
# output projections, and every MLP. The DeltaNet gates' tiny `in_proj_a/b`
# (one output per head) and the picture encoder are left alone.
LORA_TARGETS = [
    "q_proj", "k_proj", "v_proj", "o_proj",
    "in_proj_qkv", "in_proj_z", "out_proj",
    "gate_proj", "up_proj", "down_proj",
]


def read_jsonl(path: Path, sources: set[str] | None, limit: int | None) -> list[dict]:
    rows = []
    if not path.is_file():
        return rows
    with path.open(encoding="utf-8") as f:
        for line in f:
            if not line.strip():
                continue
            row = json.loads(line)
            if sources and row.get("source") not in sources:
                continue
            rows.append(row)
            if limit and len(rows) >= limit:
                break
    return rows


def tokenize_rows(tokenizer, rows: list[dict], max_len: int, label: str) -> list[dict]:
    kept, dropped = [], Counter()
    trained = Counter()
    for row in rows:
        enc = encode(tokenizer, row, max_len)
        if enc is None:
            dropped[row.get("source", "?")] += 1
            continue
        kept.append({"input_ids": enc.input_ids, "labels": enc.labels})
        trained[row.get("source", "?")] += enc.trained_tokens
    lengths = sorted(len(k["input_ids"]) for k in kept)
    median = lengths[len(lengths) // 2] if lengths else 0
    print(
        f"{label}: {len(kept)} conversations (dropped, longer than {max_len} tokens or "
        f"nothing to learn: {dict(dropped)}); median length {median} tokens; "
        f"trained tokens by source: {dict(trained)}",
        flush=True,
    )
    return kept


class Collator:
    """Pads a batch to its longest row; padding is never learned."""

    def __init__(self, pad_id: int):
        self.pad_id = pad_id

    def __call__(self, batch: list[dict]):
        import torch

        width = max(len(b["input_ids"]) for b in batch)
        ids, labels, mask = [], [], []
        for b in batch:
            n = len(b["input_ids"])
            pad = width - n
            ids.append(b["input_ids"] + [self.pad_id] * pad)
            labels.append(b["labels"] + [-100] * pad)
            mask.append([1] * n + [0] * pad)
        return {
            "input_ids": torch.tensor(ids, dtype=torch.long),
            "labels": torch.tensor(labels, dtype=torch.long),
            "attention_mask": torch.tensor(mask, dtype=torch.long),
        }


def pick_dtype(name: str):
    import torch

    if name == "fp32":
        return torch.float32
    if name == "bf16":
        return torch.bfloat16
    if name == "fp16":
        return torch.float16
    # auto: bf16 where the GPU does it natively (Ampere and newer, RDNA3+),
    # fp16 on older cards such as Kaggle's T4, fp32 on a CPU.
    if torch.cuda.is_available():
        return torch.bfloat16 if torch.cuda.is_bf16_supported() else torch.float16
    return torch.float32


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--base", default="Qwen/Qwen3.5-9B", help="base model (Hugging Face id or folder)")
    p.add_argument("--revision", default=None, help="base model revision (commit) to pin")
    p.add_argument("--data", default=str(HERE / "data"), help="folder with train.jsonl and val.jsonl")
    p.add_argument("--out", default=str(HERE / "output"))
    p.add_argument("--sources", nargs="*", help="only these sources (commits, code, tools)")
    p.add_argument("--limit", type=int, help="use at most this many training conversations")
    p.add_argument("--max-len", type=int, default=4096, help="longest conversation in tokens")
    p.add_argument("--epochs", type=float, default=1.0)
    p.add_argument("--max-steps", type=int, default=-1, help="stop after this many optimizer steps")
    p.add_argument("--lr", type=float, default=1e-4)
    p.add_argument("--rank", type=int, default=16)
    p.add_argument("--alpha", type=int, default=32)
    p.add_argument("--dropout", type=float, default=0.05)
    p.add_argument("--batch", type=int, default=1, help="conversations per device per step")
    p.add_argument("--grad-accum", type=int, default=16)
    p.add_argument("--4bit", dest="four_bit", action="store_true", help="QLoRA: load the base in 4 bits (bitsandbytes)")
    p.add_argument("--dtype", choices=["auto", "bf16", "fp16", "fp32"], default="auto")
    p.add_argument("--no-gradient-checkpointing", action="store_true")
    p.add_argument("--save-steps", type=int, default=200)
    p.add_argument("--eval-steps", type=int, default=200)
    p.add_argument("--logging-steps", type=int, default=10)
    p.add_argument("--seed", type=int, default=1234)
    p.add_argument("--resume", action="store_true", help="carry on from the last checkpoint in --out")
    p.add_argument("--device-map", default="auto", help='"auto" spreads the model over every GPU')
    args = p.parse_args()

    import torch
    from peft import LoraConfig, get_peft_model, prepare_model_for_kbit_training
    from transformers import AutoModelForCausalLM, AutoTokenizer, Trainer, TrainingArguments, set_seed

    set_seed(args.seed)
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    data = Path(args.data)
    sources = set(args.sources) if args.sources else None

    tokenizer = AutoTokenizer.from_pretrained(args.base, revision=args.revision)
    if tokenizer.pad_token_id is None:
        tokenizer.pad_token = tokenizer.eos_token

    train_rows = read_jsonl(data / "train.jsonl", sources, args.limit)
    val_rows = read_jsonl(data / "val.jsonl", sources, None)
    if not train_rows:
        sys.exit(f"no training conversations in {data / 'train.jsonl'}: run prepare_data.py first")
    train_set = tokenize_rows(tokenizer, train_rows, args.max_len, "train")
    val_set = tokenize_rows(tokenizer, val_rows, args.max_len, "val")
    if not train_set:
        sys.exit("nothing left to train on after tokenizing")

    dtype = pick_dtype(args.dtype)
    load = {"dtype": dtype, "revision": args.revision}
    if torch.cuda.is_available():
        load["device_map"] = args.device_map
    if args.four_bit:
        from transformers import BitsAndBytesConfig

        load["quantization_config"] = BitsAndBytesConfig(
            load_in_4bit=True,
            bnb_4bit_quant_type="nf4",
            bnb_4bit_use_double_quant=True,
            bnb_4bit_compute_dtype=dtype,
        )
    print(f"Loading {args.base} ({'4-bit' if args.four_bit else dtype})…", flush=True)
    model = AutoModelForCausalLM.from_pretrained(args.base, **load)
    model.config.use_cache = False
    checkpointing = not args.no_gradient_checkpointing
    if args.four_bit:
        model = prepare_model_for_kbit_training(model, use_gradient_checkpointing=checkpointing)

    lora = LoraConfig(
        r=args.rank,
        lora_alpha=args.alpha,
        lora_dropout=args.dropout,
        target_modules=LORA_TARGETS,
        bias="none",
        task_type="CAUSAL_LM",
    )
    model = get_peft_model(model, lora)
    model.print_trainable_parameters()

    steps_per_epoch = math.ceil(len(train_set) / (args.batch * args.grad_accum))
    half = dtype == torch.float16
    targs = TrainingArguments(
        output_dir=str(out / "checkpoints"),
        per_device_train_batch_size=args.batch,
        per_device_eval_batch_size=args.batch,
        gradient_accumulation_steps=args.grad_accum,
        learning_rate=args.lr,
        num_train_epochs=args.epochs,
        max_steps=args.max_steps,
        lr_scheduler_type="cosine",
        warmup_steps=max(1, int(0.03 * steps_per_epoch * args.epochs)),
        weight_decay=0.0,
        logging_steps=args.logging_steps,
        save_steps=args.save_steps,
        save_total_limit=2,
        eval_strategy="steps" if val_set else "no",
        eval_steps=args.eval_steps,
        bf16=dtype == torch.bfloat16,
        fp16=half,
        gradient_checkpointing=checkpointing,
        gradient_checkpointing_kwargs={"use_reentrant": False} if checkpointing else None,
        optim="paged_adamw_8bit" if args.four_bit else "adamw_torch",
        report_to="none",
        remove_unused_columns=False,
        seed=args.seed,
        dataloader_num_workers=0,
    )
    trainer = Trainer(
        model=model,
        args=targs,
        train_dataset=train_set,
        eval_dataset=val_set or None,
        data_collator=Collator(tokenizer.pad_token_id),
    )
    started = time.time()
    resume = args.resume and any((out / "checkpoints").glob("checkpoint-*"))
    result = trainer.train(resume_from_checkpoint=True if resume else None)
    metrics = dict(result.metrics)
    if val_set:
        metrics.update(trainer.evaluate())

    adapter_dir = out / "adapter"
    model.save_pretrained(adapter_dir)
    tokenizer.save_pretrained(adapter_dir)
    manifest = data / "manifest.json"
    info = {
        "base": args.base,
        "base_revision": args.revision,
        "args": vars(args),
        "train_conversations": len(train_set),
        "val_conversations": len(val_set),
        "metrics": metrics,
        "seconds": round(time.time() - started),
        "lora_targets": LORA_TARGETS,
        "data_manifest": json.loads(manifest.read_text()) if manifest.is_file() else None,
    }
    (out / "train_info.json").write_text(json.dumps(info, indent=2) + "\n")
    print(f"\nAdapter saved to {adapter_dir}. Next: python training/phaze-model/export.py --adapter {adapter_dir}")


if __name__ == "__main__":
    main()
