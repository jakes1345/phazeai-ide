"""Shared fixtures: a tiny tokenizer with Qwen3.5's real chat template and a
tiny randomly initialised Qwen3.5 model, so the pipeline runs on a CPU in
seconds with nothing downloaded.

`fixtures/qwen3_5_chat_template.jinja` is `chat_template.jinja` from
Qwen/Qwen3.5-9B (Apache-2.0), byte for byte.
"""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))

TEMPLATE = (HERE / "fixtures" / "qwen3_5_chat_template.jinja").read_text()
SPECIAL = [
    "<|endoftext|>", "<|im_start|>", "<|im_end|>", "<think>", "</think>",
    "<tool_call>", "</tool_call>", "<tool_response>", "</tool_response>",
    "<|vision_start|>", "<|vision_end|>", "<|image_pad|>", "<|video_pad|>",
]
VOCAB = 512


def build_tokenizer():
    from tokenizers import Tokenizer, decoders, models, pre_tokenizers, trainers
    from transformers import PreTrainedTokenizerFast

    tok = Tokenizer(models.BPE())
    tok.pre_tokenizer = pre_tokenizers.ByteLevel(add_prefix_space=False)
    tok.decoder = decoders.ByteLevel()
    corpus = [
        TEMPLATE,
        "def add(a, b):\n    return a + b\n",
        "read_file edit_file grep glob path old_text new_text content tool_call function parameter",
        "You are PhazeAI, a coding agent in the user's IDE.",
    ] * 20
    trainer = trainers.BpeTrainer(
        vocab_size=VOCAB - len(SPECIAL),
        special_tokens=SPECIAL,
        initial_alphabet=pre_tokenizers.ByteLevel.alphabet(),
        show_progress=False,
    )
    tok.train_from_iterator(corpus, trainer)
    fast = PreTrainedTokenizerFast(
        tokenizer_object=tok,
        eos_token="<|im_end|>",
        pad_token="<|endoftext|>",
        additional_special_tokens=SPECIAL[1:],
    )
    fast.chat_template = TEMPLATE
    return fast


@pytest.fixture(scope="session")
def tokenizer():
    return build_tokenizer()


def tiny_config():
    from transformers import Qwen3_5Config

    text = dict(
        hidden_size=64, intermediate_size=128, num_hidden_layers=4,
        layer_types=["linear_attention"] * 3 + ["full_attention"], full_attention_interval=4,
        num_attention_heads=4, num_key_value_heads=2, head_dim=16,
        linear_num_key_heads=2, linear_num_value_heads=4, linear_key_head_dim=16,
        linear_value_head_dim=16, linear_conv_kernel_dim=4, vocab_size=VOCAB,
        max_position_embeddings=2048, mtp_num_hidden_layers=0, attn_output_gate=True,
        rope_parameters={
            "rope_type": "default", "rope_theta": 10000.0, "partial_rotary_factor": 0.25,
            "mrope_section": [1, 1, 0], "mrope_interleaved": True,
        },
    )
    vision = dict(
        depth=1, hidden_size=32, intermediate_size=64, num_heads=2, out_hidden_size=64,
        patch_size=16, spatial_merge_size=2, temporal_patch_size=2, num_position_embeddings=64,
    )
    return Qwen3_5Config(
        text_config=text, vision_config=vision, image_token_id=VOCAB - 1,
        video_token_id=VOCAB - 2, vision_start_token_id=VOCAB - 3, vision_end_token_id=VOCAB - 4,
    )


@pytest.fixture(scope="session")
def tiny_base(tmp_path_factory, tokenizer):
    """A tiny Qwen3.5 vision-language checkpoint (the layout of the real one)
    with the tokenizer, saved in two shards like the real model."""
    import torch
    from transformers import Qwen3_5ForConditionalGeneration

    torch.manual_seed(0)
    model = Qwen3_5ForConditionalGeneration(tiny_config())
    out = tmp_path_factory.mktemp("tiny-qwen3.5")
    model.save_pretrained(out, max_shard_size="150KB")
    tokenizer.save_pretrained(out)
    return out
