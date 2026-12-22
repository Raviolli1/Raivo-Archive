"""Two-phase 12 GB VRAM PyTorch QAT fine-tuning loop for `RNLM2` (RWKV-7 World 0.1B).

Memory profile on RTX 12 GB VRAM / 32 GB RAM:
- `bf16` weights (~380 MB) + per-block gradient checkpointing
- `bitsandbytes` `AdamW8bit` (~380 MB optimizer state)
- `batch_size=1, seq_len=2048, grad_accum=32` -> ~5.5-8.0 GB peak VRAM

Phase 1: `bf16` domain adaptation on `.rbk` binary CBOR + conditioning prefixes (`2e-5 -> 2e-6`).
Phase 2: Straight-Through Estimator (STE) QAT matching `RNLM2` exact integer layouts & LUTs (`5e-6 -> 5e-7`).
Logs validation **bits-per-byte (bpb)** directly using `dataset_meta.json`.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import random
import sys
import time
from pathlib import Path
from typing import Any, Dict, Tuple

from rwkv7_model import (
    DEFAULT_HF_FILENAME,
    DEFAULT_HF_REPO,
    RWKV7Config,
    build_torch_rwkv7,
    download_base_checkpoint,
    load_blinkdl_checkpoint,
)


def _cosine_lr(step: int, total_steps: int, lr_max: float, lr_min: float) -> float:
    if total_steps <= 1:
        return lr_max
    progress = min(max(step / float(total_steps - 1), 0.0), 1.0)
    return lr_min + 0.5 * (lr_max - lr_min) * (1.0 + math.cos(math.pi * progress))


def _save_atomic_ckpt(path: Path, payload: Dict[str, Any]) -> None:
    import torch  # type: ignore

    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    torch.save(payload, str(tmp))
    os.replace(tmp, path)


def _make_optimizer(model: Any, lr: float, weight_decay: float, mode: str) -> Any:
    import torch  # type: ignore

    groups = model.configure_optimizer_groups(weight_decay=weight_decay)
    use_8bit = False
    if mode == "adamw8bit":
        use_8bit = True
    elif mode == "auto" and next(model.parameters()).is_cuda:
        try:
            import bitsandbytes  # type: ignore  # noqa: F401

            use_8bit = True
        except ImportError:
            use_8bit = False

    if use_8bit:
        import bitsandbytes as bnb  # type: ignore

        return bnb.optim.AdamW8bit(groups, lr=lr, betas=(0.9, 0.99))
    return torch.optim.AdamW(groups, lr=lr, betas=(0.9, 0.99))


def _sample_batch(
    data: Any,
    batch_size: int,
    seq_len: int,
    rng: random.Random,
    device: Any,
) -> Tuple[Any, Any]:
    import numpy as np  # type: ignore
    import torch  # type: ignore

    max_start = len(data) - seq_len - 1
    if max_start <= 0:
        raise ValueError(
            f"dataset split ({len(data)} tokens) is too small for seq_len={seq_len}"
        )
    xs = np.empty((batch_size, seq_len), dtype=np.int64)
    ys = np.empty((batch_size, seq_len), dtype=np.int64)
    for b in range(batch_size):
        start = rng.randint(0, max_start)
        window = data[start : start + seq_len + 1]
        xs[b] = window[:-1]
        ys[b] = window[1:]
    return (
        torch.from_numpy(xs).to(device=device, non_blocking=True),
        torch.from_numpy(ys).to(device=device, non_blocking=True),
    )


def _eval_val_bpb(
    model: Any,
    val_data: Any,
    val_tokens_per_byte: float,
    batch_size: int,
    seq_len: int,
    eval_batches: int,
    device: Any,
    use_bf16_amp: bool,
) -> Tuple[float, float]:
    import torch  # type: ignore

    model.eval()
    rng = random.Random(12345)
    total_loss = 0.0
    actual_batches = min(eval_batches, max(1, (len(val_data) - 1) // max(seq_len, 1)))
    with torch.no_grad():
        for _ in range(actual_batches):
            x, y = _sample_batch(val_data, batch_size, seq_len, rng, device)
            if use_bf16_amp:
                with torch.amp.autocast("cuda", dtype=torch.bfloat16):
                    _, loss = model(x, y)
            else:
                _, loss = model(x, y)
            total_loss += float(loss.item())
    model.train()
    mean_nats = total_loss / float(actual_batches)
    val_bpb = (mean_nats / math.log(2.0)) * val_tokens_per_byte
    return mean_nats, val_bpb


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Two-phase 12 GB VRAM PyTorch QAT fine-tuning for RNLM2 (RWKV-7)"
    )
    parser.add_argument("--data-dir", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--init-ckpt", type=Path, default=None)
    parser.add_argument("--hf-repo", type=str, default=DEFAULT_HF_REPO)
    parser.add_argument("--hf-filename", type=str, default=DEFAULT_HF_FILENAME)
    parser.add_argument("--resume", type=Path, default=None)
    parser.add_argument(
        "--quant-mode", choices=("q8", "q4_mixed", "q4_all"), default="q8"
    )
    parser.add_argument("--seq-len", type=int, default=2048)
    parser.add_argument("--batch-size", type=int, default=1)
    parser.add_argument("--grad-accum", type=int, default=32)
    parser.add_argument("--phase1-steps", type=int, default=2000)
    parser.add_argument("--phase2-steps", type=int, default=500)
    parser.add_argument("--lr-phase1", type=float, default=2e-5)
    parser.add_argument("--lr-phase1-min", type=float, default=2e-6)
    parser.add_argument("--lr-phase2", type=float, default=5e-6)
    parser.add_argument("--lr-phase2-min", type=float, default=5e-7)
    parser.add_argument("--grad-clip", type=float, default=1.0)
    parser.add_argument("--weight-decay", type=float, default=0.01)
    parser.add_argument("--eval-every", type=int, default=100)
    parser.add_argument("--eval-batches", type=int, default=32)
    parser.add_argument("--save-every", type=int, default=250)
    parser.add_argument(
        "--optim", choices=("auto", "adamw8bit", "adamw"), default="auto"
    )
    parser.add_argument(
        "--wkv-backend", choices=("auto", "fla", "torch"), default="auto"
    )
    parser.add_argument("--no-grad-ckpt", action="store_true")
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument(
        "--synthetic-tiny",
        action="store_true",
        help="Train a tiny random model on CPU/GPU for pipeline smoke testing.",
    )
    args = parser.parse_args()

    import numpy as np  # type: ignore
    import torch  # type: ignore

    torch.manual_seed(args.seed)
    rng = random.Random(args.seed)

    meta_path = args.data_dir / "dataset_meta.json"
    meta = json.loads(meta_path.read_text(encoding="utf-8"))
    val_total_tokens = max(int(meta.get("val_total_tokens", 1)), 1)
    val_raw_bytes = max(int(meta.get("val_raw_rbk_bytes", 1)), 1)
    val_tokens_per_byte = float(val_total_tokens) / float(val_raw_bytes)

    train_data = np.memmap(str(args.data_dir / "train.bin"), dtype=np.uint16, mode="r")
    val_data = np.memmap(str(args.data_dir / "val.bin"), dtype=np.uint16, mode="r")

    device = torch.device("cuda" if torch.cuda.is_available() else "cpu")
    use_bf16_amp = device.type == "cuda"

    args.out_dir.mkdir(parents=True, exist_ok=True)
    log_path = args.out_dir / "train_log.jsonl"

    if args.synthetic_tiny:
        tiny_cfg = RWKV7Config(
            vocab_size=int(meta["vocab_size"]),
            n_layer=2,
            n_embd=32,
            n_head=2,
            head_size=16,
            d_ffn=64,
            decay_lora=8,
            iclr_lora=8,
            val_lora=4,
            gate_lora=8,
            has_head_bias=False,
            has_ln0=True,
        )
        model = build_torch_rwkv7(
            tiny_cfg,
            wkv_backend="torch",
            gradient_checkpointing=not args.no_grad_ckpt,
        )
    else:
        ckpt_path = args.init_ckpt or download_base_checkpoint(
            repo_id=args.hf_repo, filename=args.hf_filename
        )
        print(f"[train_qat] loading base checkpoint: {ckpt_path}")
        model = load_blinkdl_checkpoint(
            ckpt_path,
            map_location="cpu",
            wkv_backend=args.wkv_backend,
            gradient_checkpointing=not args.no_grad_ckpt,
        )

    if use_bf16_amp:
        model = model.to(device=device, dtype=torch.bfloat16)
    else:
        model = model.to(device=device)

    total_steps = args.phase1_steps + args.phase2_steps
    start_step = 0
    best_phase1_bpb = float("inf")
    best_qat_bpb = float("inf")

    optimizer = _make_optimizer(model, args.lr_phase1, args.weight_decay, args.optim)

    if args.resume is not None:
        resume_obj = torch.load(str(args.resume), map_location=device, weights_only=False)
        model.load_state_dict(resume_obj["model_state_dict"], strict=True)
        if "optimizer_state_dict" in resume_obj:
            optimizer.load_state_dict(resume_obj["optimizer_state_dict"])
        start_step = int(resume_obj.get("step", 0))
        best_phase1_bpb = float(resume_obj.get("best_phase1_bpb", float("inf")))
        best_qat_bpb = float(resume_obj.get("best_val_bpb", float("inf")))
        print(f"[train_qat] resumed from {args.resume} at step {start_step}")

    def _ckpt_payload(step_idx: int, phase_num: int, val_bpb: float) -> Dict[str, Any]:
        return {
            "model_state_dict": model.state_dict(),
            "optimizer_state_dict": optimizer.state_dict(),
            "config": model.config.__dict__,
            "step": step_idx,
            "phase": phase_num,
            "quant_mode": args.quant_mode,
            "val_bpb": val_bpb,
            "best_phase1_bpb": best_phase1_bpb,
            "best_val_bpb": best_qat_bpb,
        }

    model.train()
    t_start = time.time()
    for step in range(start_step, total_steps):
        if step < args.phase1_steps:
            phase = 1
            model.set_qat(False, args.quant_mode)
            lr = _cosine_lr(step, args.phase1_steps, args.lr_phase1, args.lr_phase1_min)
        else:
            phase = 2
            model.set_qat(True, args.quant_mode)
            lr = _cosine_lr(
                step - args.phase1_steps,
                args.phase2_steps,
                args.lr_phase2,
                args.lr_phase2_min,
            )

        for pg in optimizer.param_groups:
            pg["lr"] = lr

        optimizer.zero_grad(set_to_none=True)
        step_loss = 0.0
        for _ in range(args.grad_accum):
            x, y = _sample_batch(train_data, args.batch_size, args.seq_len, rng, device)
            if use_bf16_amp:
                with torch.amp.autocast("cuda", dtype=torch.bfloat16):
                    _, loss = model(x, y)
            else:
                _, loss = model(x, y)
            scaled = loss / float(args.grad_accum)
            scaled.backward()
            step_loss += float(loss.item()) / float(args.grad_accum)

        torch.nn.utils.clip_grad_norm_(model.parameters(), args.grad_clip)
        optimizer.step()

        next_step = step + 1
        train_bpb = (step_loss / math.log(2.0)) * val_tokens_per_byte
        if next_step == 1 or next_step % 10 == 0 or next_step == total_steps:
            elapsed = time.time() - t_start
            print(
                f"[step {next_step}/{total_steps} | P{phase}] "
                f"lr={lr:.2e} loss={step_loss:.4f} train_bpb={train_bpb:.3f} elapsed={elapsed:.1f}s"
            )

        is_eval = (
            next_step % args.eval_every == 0
            or next_step == args.phase1_steps
            or next_step == total_steps
        )
        val_bpb = float("nan")
        if is_eval:
            val_loss, val_bpb = _eval_val_bpb(
                model,
                val_data,
                val_tokens_per_byte,
                args.batch_size,
                args.seq_len,
                args.eval_batches,
                device,
                use_bf16_amp,
            )
            log_entry = {
                "step": next_step,
                "phase": phase,
                "lr": lr,
                "train_loss": round(step_loss, 5),
                "train_bpb": round(train_bpb, 4),
                "val_loss": round(val_loss, 5),
                "val_bpb": round(val_bpb, 4),
            }
            with log_path.open("a", encoding="utf-8") as lf:
                lf.write(json.dumps(log_entry) + "\n")
            print(
                f"  -> EVAL step={next_step} P{phase}: val_loss={val_loss:.4f} val_bpb={val_bpb:.4f}"
            )
            if phase == 1 and val_bpb < best_phase1_bpb:
                best_phase1_bpb = val_bpb
                _save_atomic_ckpt(
                    args.out_dir / "best_phase1.pt",
                    _ckpt_payload(next_step, phase, val_bpb),
                )
            elif phase == 2 and val_bpb < best_qat_bpb:
                best_qat_bpb = val_bpb
                _save_atomic_ckpt(
                    args.out_dir / "best.pt",
                    _ckpt_payload(next_step, phase, val_bpb),
                )

        if next_step % args.save_every == 0 or next_step == total_steps:
            _save_atomic_ckpt(
                args.out_dir / "latest.pt",
                _ckpt_payload(next_step, phase, val_bpb if not math.isnan(val_bpb) else best_qat_bpb),
            )

    # Ensure best.pt always exists even if phase2_steps == 0
    best_path = args.out_dir / "best.pt"
    if not best_path.exists():
        p1_best = args.out_dir / "best_phase1.pt"
        src = p1_best if p1_best.exists() else (args.out_dir / "latest.pt")
        if src.exists():
            best_path.write_bytes(src.read_bytes())

    print(
        f"[train_qat] done. best_phase1_bpb={best_phase1_bpb:.4f} best_qat_bpb={best_qat_bpb:.4f}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
