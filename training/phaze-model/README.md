# The Phaze model

A small model of PhazeAI's own: Qwen3.5-9B fine-tuned on how PhazeAI's agent
works (its tools, its edit format, its system prompt), so the free local
model that runs on an 8 GB graphics card gets PhazeAI's tool calls and edits
right more often. Everything here is free to run; nothing costs money unless
you rent a GPU.

Status: **the pipeline is built and tested on a tiny model; no real training
run has happened yet.** See "What has and hasn't been run" at the end.

## The plan

| Step | Script | Where it runs |
|---|---|---|
| 1. Build training data from PhazeAI's real agent | `prepare_data.py` | any computer (CPU, about 1.6 GB downloaded) |
| 2. Fine-tune a LoRA adapter | `train.py` | a GPU: yours, or Kaggle's free T4 |
| 3. Merge, convert to GGUF, add to Ollama | `export.py` | any computer with about 60 GB free disk (9B) |
| 4. Compare with the stock model | `evaluate.py` | wherever the models are served |

```bash
pip install -r training/phaze-model/requirements.txt   # plus PyTorch for your GPU
python training/phaze-model/prepare_data.py
python training/phaze-model/train.py --4bit            # 16 GB card; drop --4bit on 24 GB+
python training/phaze-model/export.py --llama-cpp ~/llama.cpp --ollama
python training/phaze-model/evaluate.py tool-calls --model qwen3.5:9b --model phaze-9b
python training/phaze-model/evaluate.py agent --model qwen3.5:9b --model phaze-9b --runs 3
```

## Base model

**Qwen/Qwen3.5-9B**, Apache-2.0 (checked on the model card, 2026-12-16), the
model PhazeAI already uses by default (`qwen3.5:9b` in Ollama,
`qwen3.5-9b-q4_k_m` in PhazeAI Local). Apache-2.0 lets a fine-tune be renamed
and given away. At Q4_K_M it is about 5.6 GB and runs whole on an 8 GB card
with PhazeAI's 16k context, the size PhazeAI promises to support.

Qwen3.5-4B (Apache-2.0 too) works with the same scripts (`--base
Qwen/Qwen3.5-4B`) for 4–6 GB cards, and is the quicker first run.

Qwen3.5 is a vision-language model with a hybrid architecture (Gated
DeltaNet layers plus full attention every fourth layer). `train.py` loads
only its language model; `export.py` merges the adapter back into the full
checkpoint, so the result has exactly the original's layout and every tool
that reads Qwen3.5 reads it.

## Training data

What the model learns from, and why each part is allowed. Only sources whose
license allows training a model that is then given away are used, and no
output of a model whose terms forbid training competing models (OpenAI,
Anthropic, Google and others) is in the data. That includes Claude: PhazeAI's
own sessions with Claude are not used.

| Source | License | What it teaches | Default amount |
|---|---|---|---|
| [CommitPackFT](https://huggingface.co/datasets/bigcode/commitpackft) commits, replayed through PhazeAI's agent | MIT; only commits from MIT, Apache-2.0, BSD, ISC, CC0, Unlicense or Artistic-2.0 repositories | PhazeAI's tools and edit format on real changes | 8,000 |
| [OpenCodeInstruct](https://huggingface.co/datasets/nvidia/OpenCodeInstruct) | CC BY 4.0; answers by Qwen2.5-Coder-32B-Instruct (Apache-2.0) | coding answers inside PhazeAI's prompt, and when no tool is needed | 3,000 |
| [Nemotron post-training, tool calling](https://huggingface.co/datasets/nvidia/Nemotron-Post-Training-Dataset-v1) | CC BY 4.0; only rows written by DeepSeek-R1 (MIT) or Qwen3-235B (Apache-2.0) | calling tools it has never seen, with its reasoning kept | 2,000 |

`prepare_data.py` writes `data/ATTRIBUTION.md` with the credits CC BY asks
for; `export.py` puts it next to the model.

### How a commit becomes a PhazeAI run

This is the part that makes it a *Phaze* model. For each commit (the file
before, the file after, the commit message as the request):

1. A folder is set up with the old file and up to six other files of the same
   repository; half get a git repository so the system prompt shows a branch.
2. The turns a good agent would take are written down: find the file (`grep`
   for a name in the changed lines, or `glob`, or the request names it),
   `read_file`, then `edit_file` calls whose `old_text` is unique in the file
   at that moment (`edits.py`), or `write_file` for a new file or a rewrite.
3. Those turns run through **PhazeAI's own agent** (`crates/phazeai-cli/examples/replay_trajectory.rs`
   builds exactly what `phazeai -p` builds, with the built-in model's
   settings) against a stand-in model server on 127.0.0.1. The real tools run,
   so every tool result, line-numbered file, error message and cut is
   PhazeAI's, and the server keeps the JSON body of each request: exactly what
   llama-server or Ollama would be sent.
4. The run is kept only if every tool call succeeded and the file it left is
   byte for byte the commit's new file.

Because the data is recorded rather than written by hand, it changes when
PhazeAI changes: rerun `prepare_data.py` after a tool, the system prompt or
the edit format changes.

Phaze's eval tasks (`evals/`) are kept out of the data: any sample that
shares a 13-word run with a task's prompt, code or hidden tests is dropped.
The validation split holds out whole repositories, so it measures work on
code the model never saw.

### What the model is trained on

Only what it writes: assistant turns, their tool calls and the end-of-turn
token. The system prompt, the request and tool results are context. Qwen3.5
puts an empty `<think></think>` block in front of assistant turns that have
no recorded reasoning; that block is context too, so the model is not taught
to skip thinking. The tool-calling rows keep their reasoning and it is
trained, so the model keeps thinking well where it thinks.

## Training

`train.py` trains a LoRA adapter (rank 16, alpha 32, learning rate 1e-4, one
epoch, conversations up to 4,096 tokens) on the language model's attention,
DeltaNet and MLP projections. The picture encoder is untouched.

What fits where (the 9B has 9.65 billion parameters):

| Setup | Base model in memory | Fits |
|---|---|---|
| `--4bit` (QLoRA, bitsandbytes) | about 5–6 GB | a 16 GB card, Kaggle's T4 |
| plain LoRA in bf16 | about 18 GB of weights alone | 24 GB cards and up |
| `--base Qwen/Qwen3.5-4B`, bf16 | about 9 GB | a 16 GB card |

Two cautions on QLoRA with Qwen3.5: Unsloth's Qwen3.5 guide advises against
4-bit training for it because its quantization error is higher than usual,
and bitsandbytes on AMD cards depends on the ROCm build. So on a 16 GB card
the 4B in bf16 is the safer first run, and `evaluate.py` shows whether the
9B QLoRA result beats the stock model before anyone ships it.

Qwen3.5's DeltaNet layers fall back to slow plain-PyTorch code unless
`flash-linear-attention` and `causal-conv1d` are installed for your GPU
(both optional, in `requirements.txt` as comments).

**Kaggle (free):** two T4 GPUs (16 GB each, no bf16, so `train.py` picks fp16)
and about 30 GPU hours a week, 12 hours per session. Build the data on your
own computer (it needs Rust to build the recorder), upload the `data/` folder
as a private Kaggle dataset, then in a notebook:

```bash
pip install -r training/phaze-model/requirements.txt bitsandbytes
python training/phaze-model/train.py --data /kaggle/input/<your-dataset> \
    --out /kaggle/working/phaze --4bit --save-steps 100
# a session that runs out of time: start a new one and add --resume
```

The default data is about 13,000 conversations. Training speed on these GPUs
has not been measured; `--limit 500 --max-steps 30` makes a short trial run
to time it first.

## Export

`export.py` merges the adapter shard by shard (about 5 GB of RAM for the 9B,
not the whole model), copies the tokenizer and chat template, writes a model
card, then with `--llama-cpp` (a llama.cpp checkout with `llama-quantize`
built) converts to GGUF and quantizes (Q4_K_M by default), printing each
file's size and SHA-256. With `--ollama` it makes an Ollama model that uses
the chat template of the stock `qwen3.5:9b` with the new weights.

Disk needed for the 9B: the base download (19 GB), the merged checkpoint
(19 GB, `--delete-merged` removes it afterwards), a bf16 GGUF (18 GB, deleted
after quantizing) and the Q4_K_M file (about 5.6 GB).

Putting it in PhazeAI's built-in model list (`local_ai/catalog.rs`) needs the
GGUF hosted somewhere PhazeAI can download it with a pinned hash, such as a
Hugging Face repository. That is a later step, once the evaluation shows the
model is better.

## Evaluation

Both checks compare models served on your own machine, so they cost nothing.

- `evaluate.py tool-calls` replays held-out PhazeAI runs step by step and
  grades each answer: did it call a tool when one was due, with valid
  arguments, the same tool and file, an `old_text` that occurs exactly once
  (PhazeAI refuses anything else), edits that produce the commit's exact
  file, and did it stop when the work was done. It also reports output tokens
  per step.
- `evaluate.py agent` runs `phazeai eval` on `evals/` (real tasks graded by
  hidden tests) for each model and compares solved tasks, tokens and time.

## Tests

```bash
pip install pytest
cargo build -p phazeai-cli --example replay_trajectory   # for the recorder tests
python -m pytest training/phaze-model/tests
```

They run on a CPU in about 20 seconds with nothing downloaded: a tiny random
Qwen3.5 (the real architecture, small sizes) and a tiny tokenizer carrying
Qwen3.5's real chat template. They cover edit planning (including anchors
Phaze would apply in the wrong place), the training mask, the recorder on
real commits through PhazeAI's real tools, the whole data build with local
stand-ins for the three datasets, training an adapter, the shard-by-shard
merge (its output computes exactly what base plus adapter computes), and the
evaluation's grading.

## What has and hasn't been run

Run here: everything in the tests, on a CPU, including the recorder against
PhazeAI's real agent and tools.

Not run yet (no GPU and no Hugging Face access where this was built):
downloading the real datasets and building the full data set; training on
the real 9B or 4B; QLoRA on any GPU; converting the merged model with
llama.cpp (the merge keeps the original checkpoint's layout, which is what
llama.cpp converts for the stock Qwen3.5 GGUFs, but this exact step is
unverified); the Ollama Modelfile; and both evaluations against real models.

## The older scripts in `training/`

`training/prepare_tool_data.py` writes hand-made examples whose `edit_file`
calls use `search`/`replace`, which PhazeAI's `edit_file` does not accept (it
takes `old_text`/`new_text`), and `training/prepare_data.py` downloads
CodeAlpaca, which was generated with an OpenAI model. This folder replaces
both for the Phaze model; they are left in place until their owner decides
what to do with them.
