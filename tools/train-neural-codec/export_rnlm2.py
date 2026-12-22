"""Export PyTorch `RWKV-7 x070` checkpoints to `RNLM2` (`.rnlm`) and enforce 0-bit parity with Rust.

Supports two input modes:
1. `--checkpoint <path.pt|path.pth> --vocab <rwkv_vocab_v20230424.txt>`:
   - Loads either a `train_qat.py` wrapper dict (`{"model_state_dict": ...}`) or raw BlinkDL `.pth`.
   - Folds `blocks.0.ln0.{weight,bias}` into `emb.weight` offline (matches `rwkv_v7_demo_fast.py`).
   - Transposes BlinkDL LoRA matrices (`w1,w2,a1,a2,v1,v2,g1,g2`) from `(in, out)` to `RNLM2` `(out, in)`
     while keeping `emb`, `receptance/key/value/output`, `ffn.key/value`, and `head` in `(out, in)`.
   - Quantizes weights to `q8` (default), `q4_mixed`, or `q4_all` and embeds the zstd-compressed vocab.
2. `--from-rnlm2 <existing.rnlm>` (zero PyTorch required!):
   - Loads an existing `RNLM2` binary, optionally re-serializes it to `--output`, and runs the
     exact 0-bit Python <-> Rust parity gate.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence

from int_exact import (
    RNLM2_FLAG_HAS_HEAD_BIAS,
    Rnlm2Config,
    Rnlm2Layer,
    Rnlm2Model,
    Rnlm2ValueResidual,
    forward_int_exact,
    matrix_dtype_for_layer,
    quantize_matrix,
    quantize_vec_q12,
)
from rwkv_vocab import RWKV7_BOS_TOKEN, RwkvWorldTokenizer, sha256_file

PARITY_SAMPLE_BYTES = (
    b"[lang=en][year=1962][is_stem=true][domain=physics]"
    b"[author=R. Feynman][title=Statistical Mechanics]\n"
    b"In the winter of 1962, Clara Vance walked along the stone gallery of The Northern Observatory "
    b"reviewing her monograph on celestial mechanics and archival preservation. "
    b"In the winter of 1962, Clara Vance walked along the stone gallery again!\n"
    + "日本語テスト • Привет мир • العربية • $\\int_0^\\infty e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}$\n".encode(
        "utf-8"
    )
    + b"RBK1\x00\x01\x02\x00\xff\xfe\x80\xc0\xaf\x00END_MARKER\x00"
)


def find_rnlm_verify(explicit: Optional[Path] = None) -> List[str]:
    if explicit is not None:
        if not explicit.is_file():
            raise FileNotFoundError(f"--rnlm-verify-bin not found: {explicit}")
        return [str(explicit)]
    repo_root = Path(__file__).resolve().parents[2]
    exe = "rnlm-verify.exe" if os.name == "nt" else "rnlm-verify"
    for cand in (
        repo_root / "target" / "release" / exe,
        repo_root / "target" / "debug" / exe,
    ):
        if cand.is_file():
            return [str(cand)]
    found = shutil.which("rnlm-verify")
    if found:
        return [found]
    return [
        "cargo",
        "run",
        "--release",
        "-p",
        "neural-codec",
        "--bin",
        "rnlm-verify",
        "--",
    ]


def _quantize_oriented_lora(
    tensor: Any,
    expected_out: int,
    expected_in: int,
    dtype_tag: int,
    name: str,
) -> Any:
    shape = tuple(int(d) for d in tensor.shape)
    if shape == (expected_out, expected_in):
        mat = tensor
    elif shape == (expected_in, expected_out):
        # BlinkDL stores LoRA matrices as (in_features, out_features) for `x @ w1`.
        mat = tensor.transpose(0, 1).contiguous()
    else:
        raise ValueError(
            f"{name} shape {shape} incompatible with expected ({expected_out}, {expected_in})"
        )
    return quantize_matrix(dtype_tag, expected_out, expected_in, mat)


def export_from_torch_checkpoint(
    checkpoint_path: Path,
    vocab_path: Path,
    quant_mode: str,
    adaptive_ctx_order: int = 0,
    adaptive_mix_q10: int = 0,
) -> Rnlm2Model:
    import torch  # type: ignore
    import torch.nn.functional as F  # type: ignore

    from rwkv7_model import RWKV7Config

    raw = torch.load(str(checkpoint_path), map_location="cpu", weights_only=False)
    sd: Dict[str, Any] = (
        raw["model_state_dict"] if isinstance(raw, dict) and "model_state_dict" in raw else raw
    )
    tcfg = RWKV7Config.from_blinkdl_state_dict(sd)
    tokenizer = RwkvWorldTokenizer.from_vocab_txt(vocab_path, vocab_size=tcfg.vocab_size)

    # Fold blocks.0.ln0 into emb.weight offline (exact match to BlinkDL fast inference).
    emb_f = sd["emb.weight"].detach().float()
    if tcfg.has_ln0 and "blocks.0.ln0.weight" in sd:
        emb_f = F.layer_norm(
            emb_f,
            (tcfg.n_embd,),
            weight=sd["blocks.0.ln0.weight"].detach().float(),
            bias=sd["blocks.0.ln0.bias"].detach().float(),
            eps=1e-5,
        )

    small_dtype = matrix_dtype_for_layer(quant_mode, is_large=False)
    large_dtype = matrix_dtype_for_layer(quant_mode, is_large=True)
    v, c, f = tcfg.vocab_size, tcfg.n_embd, tcfg.d_ffn

    emb_w = quantize_matrix(small_dtype, v, c, emb_f)
    layers: List[Rnlm2Layer] = []
    for l_idx in range(tcfg.n_layer):
        p = f"blocks.{l_idx}"
        vr = None
        if l_idx > 0:
            vr = Rnlm2ValueResidual(
                v0=quantize_vec_q12(sd[f"{p}.att.v0"], c),
                v1=_quantize_oriented_lora(
                    sd[f"{p}.att.v1"], tcfg.val_lora, c, small_dtype, f"{p}.att.v1"
                ),
                v2=_quantize_oriented_lora(
                    sd[f"{p}.att.v2"], c, tcfg.val_lora, small_dtype, f"{p}.att.v2"
                ),
            )
        layers.append(
            Rnlm2Layer(
                ln1_w=quantize_vec_q12(sd[f"{p}.ln1.weight"], c),
                ln1_b=quantize_vec_q12(sd[f"{p}.ln1.bias"], c),
                x_r=quantize_vec_q12(sd[f"{p}.att.x_r"], c),
                x_w=quantize_vec_q12(sd[f"{p}.att.x_w"], c),
                x_k=quantize_vec_q12(sd[f"{p}.att.x_k"], c),
                x_v=quantize_vec_q12(sd[f"{p}.att.x_v"], c),
                x_a=quantize_vec_q12(sd[f"{p}.att.x_a"], c),
                x_g=quantize_vec_q12(sd[f"{p}.att.x_g"], c),
                w0=quantize_vec_q12(sd[f"{p}.att.w0"], c),
                w1=_quantize_oriented_lora(
                    sd[f"{p}.att.w1"], tcfg.decay_lora, c, small_dtype, f"{p}.att.w1"
                ),
                w2=_quantize_oriented_lora(
                    sd[f"{p}.att.w2"], c, tcfg.decay_lora, small_dtype, f"{p}.att.w2"
                ),
                a0=quantize_vec_q12(sd[f"{p}.att.a0"], c),
                a1=_quantize_oriented_lora(
                    sd[f"{p}.att.a1"], tcfg.iclr_lora, c, small_dtype, f"{p}.att.a1"
                ),
                a2=_quantize_oriented_lora(
                    sd[f"{p}.att.a2"], c, tcfg.iclr_lora, small_dtype, f"{p}.att.a2"
                ),
                value_residual=vr,
                g1=_quantize_oriented_lora(
                    sd[f"{p}.att.g1"], tcfg.gate_lora, c, small_dtype, f"{p}.att.g1"
                ),
                g2=_quantize_oriented_lora(
                    sd[f"{p}.att.g2"], c, tcfg.gate_lora, small_dtype, f"{p}.att.g2"
                ),
                k_k=quantize_vec_q12(sd[f"{p}.att.k_k"], c),
                k_a=quantize_vec_q12(sd[f"{p}.att.k_a"], c),
                r_k=quantize_vec_q12(sd[f"{p}.att.r_k"], c),
                receptance=quantize_matrix(large_dtype, c, c, sd[f"{p}.att.receptance.weight"]),
                key=quantize_matrix(large_dtype, c, c, sd[f"{p}.att.key.weight"]),
                value=quantize_matrix(large_dtype, c, c, sd[f"{p}.att.value.weight"]),
                output=quantize_matrix(large_dtype, c, c, sd[f"{p}.att.output.weight"]),
                ln_x_w=quantize_vec_q12(sd[f"{p}.att.ln_x.weight"], c),
                ln_x_b=quantize_vec_q12(sd[f"{p}.att.ln_x.bias"], c),
                ln2_w=quantize_vec_q12(sd[f"{p}.ln2.weight"], c),
                ln2_b=quantize_vec_q12(sd[f"{p}.ln2.bias"], c),
                ffn_x_k=quantize_vec_q12(sd[f"{p}.ffn.x_k"], c),
                ffn_key=quantize_matrix(large_dtype, f, c, sd[f"{p}.ffn.key.weight"]),
                ffn_value=quantize_matrix(large_dtype, c, f, sd[f"{p}.ffn.value.weight"]),
            )
        )

    has_head_bias = "head.bias" in sd
    head_b = quantize_vec_q12(sd["head.bias"], v) if has_head_bias else None
    cfg = Rnlm2Config(
        vocab_size=v,
        n_layer=tcfg.n_layer,
        n_embd=c,
        n_head=tcfg.n_head,
        head_size=tcfg.head_size,
        d_ffn=f,
        decay_lora=tcfg.decay_lora,
        iclr_lora=tcfg.iclr_lora,
        val_lora=tcfg.val_lora,
        gate_lora=tcfg.gate_lora,
        quant_mode=quant_mode,
        adaptive_ctx_order=adaptive_ctx_order,
        adaptive_mix_q10=adaptive_mix_q10,
        flags=RNLM2_FLAG_HAS_HEAD_BIAS if has_head_bias else 0,
    )
    return Rnlm2Model(
        config=cfg,
        tokenizer=tokenizer,
        emb_w=emb_w,
        layers=layers,
        ln_out_w=quantize_vec_q12(sd["ln_out.weight"], c),
        ln_out_b=quantize_vec_q12(sd["ln_out.bias"], c),
        head_w=quantize_matrix(large_dtype, v, c, sd["head.weight"]),
        head_b=head_b,
    )


def build_parity_tokens(tokenizer: RwkvWorldTokenizer, max_tokens: int) -> List[int]:
    encoded = tokenizer.encode_bytes(PARITY_SAMPLE_BYTES)
    assert tokenizer.decode_tokens(encoded) == PARITY_SAMPLE_BYTES
    tokens = [RWKV7_BOS_TOKEN]
    while len(tokens) < max_tokens:
        tokens.extend(encoded)
    return tokens[:max_tokens]


def verify_zero_bit_parity(
    model_path: Path,
    verify_tokens: int,
    rnlm_verify_bin: Optional[Path] = None,
    bench_file: Optional[Path] = None,
) -> Dict[str, Any]:
    """Run Python `forward_int_exact` and Rust `rnlm-verify` and assert 0-bit SHA-256 identity."""
    model_bytes = model_path.read_bytes()
    model = Rnlm2Model.from_bytes(model_bytes)
    tokens: Sequence[int] = build_parity_tokens(model.tokenizer, max(1, verify_tokens))
    py_res = forward_int_exact(model, tokens)

    verify_cmd_prefix = find_rnlm_verify(rnlm_verify_bin)
    with tempfile.TemporaryDirectory(prefix="raivo_parity_") as td:
        tok_file = Path(td) / "tokens.json"
        tok_file.write_text(json.dumps(list(tokens)), encoding="utf-8")
        cmd = [*verify_cmd_prefix, "--model", str(model_path), "--tokens", str(tok_file)]
        if bench_file is not None:
            cmd.extend(["--bench-file", str(bench_file)])
        proc = subprocess.run(cmd, capture_output=True, text=True)
        if proc.returncode != 0:
            raise RuntimeError(
                f"rnlm-verify failed (exit {proc.returncode}):\n"
                f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
            )
        rust_res = json.loads(proc.stdout)

    tv = rust_res["token_verify"]
    py_steps = py_res["steps"]
    rs_steps = tv["steps"]
    if len(py_steps) != len(rs_steps):
        raise AssertionError(
            f"step count mismatch: python={len(py_steps)} rust={len(rs_steps)}"
        )

    for idx, (ps, rs) in enumerate(zip(py_steps, rs_steps)):
        if (
            ps["logits_sha256"] != rs["logits_sha256"]
            or ps["cdf_sha256"] != rs["cdf_sha256"]
            or ps["argmax"] != rs["argmax"]
            or ps["top_logit_q12"] != rs["top_logit_q12"]
            or ps["min_logit_q12"] != rs["min_logit_q12"]
        ):
            raise AssertionError(
                f"0-bit parity divergence at step {idx} (input_token={ps['input_token']}):\n"
                f"  python logits_sha={ps['logits_sha256']} cdf_sha={ps['cdf_sha256']} "
                f"head16={ps['logits_q12_head16']}\n"
                f"  rust   logits_sha={rs['logits_sha256']} cdf_sha={rs['cdf_sha256']} "
                f"head16={rs['logits_q12_head16']}"
            )

    if py_res["all_logits_sha256"] != tv["all_logits_sha256"]:
        raise AssertionError("all_logits_sha256 mismatch despite matching steps")
    if py_res["all_cdf_sha256"] != tv["all_cdf_sha256"]:
        raise AssertionError("all_cdf_sha256 mismatch despite matching steps")

    if bench_file is not None and not rust_res.get("benchmark", {}).get("lossless_verified"):
        raise AssertionError("rnlm-verify --bench-file lossless verification failed")

    return {
        "parity_verified": True,
        "tokens_verified": len(tokens),
        "all_logits_sha256": py_res["all_logits_sha256"],
        "all_cdf_sha256": py_res["all_cdf_sha256"],
        "rust_benchmark": rust_res.get("benchmark"),
    }


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Export PyTorch RWKV-7 checkpoint -> RNLM2 (.rnlm) and verify 0-bit Rust parity"
    )
    src = parser.add_mutually_exclusive_group(required=True)
    src.add_argument("--checkpoint", type=Path, help="PyTorch .pt/.pth checkpoint path")
    src.add_argument(
        "--from-rnlm2",
        type=Path,
        help="Re-serialize and 0-bit verify an existing RNLM2 .rnlm file (no PyTorch needed)",
    )
    parser.add_argument("--vocab", type=Path, help="Path to rwkv_vocab_v20230424.txt")
    parser.add_argument("--output", type=Path, required=True, help="Output .rnlm file path")
    parser.add_argument(
        "--quant-mode", choices=("q8", "q4_mixed", "q4_all"), default="q8"
    )
    parser.add_argument("--adaptive-ctx-order", type=int, default=0)
    parser.add_argument("--adaptive-mix-q10", type=int, default=0)
    parser.add_argument("--verify-tokens", type=int, default=500)
    parser.add_argument("--rnlm-verify-bin", type=Path, default=None)
    parser.add_argument("--bench-file", type=Path, default=None)
    parser.add_argument("--skip-verify", action="store_true")
    args = parser.parse_args()

    if args.from_rnlm2 is not None:
        model = Rnlm2Model.from_bytes(args.from_rnlm2.read_bytes())
        out_bytes = model.encode_bytes()
    else:
        if args.vocab is None:
            parser.error("--vocab is required when exporting from --checkpoint")
        model = export_from_torch_checkpoint(
            checkpoint_path=args.checkpoint,
            vocab_path=args.vocab,
            quant_mode=args.quant_mode,
            adaptive_ctx_order=args.adaptive_ctx_order,
            adaptive_mix_q10=args.adaptive_mix_q10,
        )
        out_bytes = model.encode_bytes()

    args.output.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = args.output.with_suffix(args.output.suffix + ".tmp")
    tmp_path.write_bytes(out_bytes)
    os.replace(tmp_path, args.output)

    digest = sha256_file(args.output)
    assert digest == hashlib.sha256(out_bytes).hexdigest()

    summary: Dict[str, Any] = {
        "output_path": str(args.output),
        "sha256": digest,
        "byte_len": len(out_bytes),
        "quant_mode": model.config.quant_mode,
        "param_count": model.config.param_count(),
        "parity_verified": False,
    }

    if not args.skip_verify:
        parity = verify_zero_bit_parity(
            model_path=args.output,
            verify_tokens=args.verify_tokens,
            rnlm_verify_bin=args.rnlm_verify_bin,
            bench_file=args.bench_file,
        )
        summary.update(parity)

    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
