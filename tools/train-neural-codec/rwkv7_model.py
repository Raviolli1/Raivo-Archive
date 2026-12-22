"""PyTorch `RWKV-7 "Goose" x070` model with 12 GB VRAM gradient checkpointing & QAT STE.

Matches BlinkDL's `rwkv7-g1d-0.1b-20260129-ctx8192.pth` checkpoint naming & math exactly:
- `bf16` weights (~380 MB) + gradient checkpointing + `bitsandbytes` `AdamW8bit` fits
  comfortably inside 12 GB VRAM at `seq_len=2048..4096`.
- Optional Triton/FLA chunked kernel (`flash-linear-attention`) with clean pure-PyTorch
  float32-state fallback (works on both Linux and Windows without Triton).
- Toggleable Straight-Through Estimator (STE) fake quantization matching `RNLM2`'s exact
  `Int8Row` / `Int4Group64` layouts and 257-entry LUT activations (`q8`, `q4_mixed`, `q4_all`).
- Re-exports `forward_int_exact`, `Rnlm2Model`, and `Rnlm2Config` from `int_exact.py` so
  callers can import them from either module without requiring PyTorch for offline parity.
"""

from __future__ import annotations

import math
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

from int_exact import (
    RWKV7_DECAY_LUT_Q15,
    SIGMOID_LUT_Q15,
    TANH_LUT_Q12,
    Rnlm2Config,
    Rnlm2Model,
    forward_int_exact,
)

DEFAULT_HF_REPO = "BlinkDL/rwkv7-g1"
DEFAULT_HF_FILENAME = "rwkv7-g1d-0.1b-20260129-ctx8192.pth"

__all__ = [
    "DEFAULT_HF_REPO",
    "DEFAULT_HF_FILENAME",
    "RWKV7Config",
    "Rnlm2Config",
    "Rnlm2Model",
    "forward_int_exact",
    "download_base_checkpoint",
    "build_torch_rwkv7",
    "load_blinkdl_checkpoint",
]


@dataclass
class RWKV7Config:
    vocab_size: int = 65_536
    n_layer: int = 12
    n_embd: int = 768
    n_head: int = 12
    head_size: int = 64
    d_ffn: int = 3_072
    decay_lora: int = 64
    iclr_lora: int = 64
    val_lora: int = 32
    gate_lora: int = 128
    has_head_bias: bool = False
    has_ln0: bool = True

    @classmethod
    def from_blinkdl_state_dict(cls, sd: Dict[str, Any]) -> "RWKV7Config":
        """Infer exact `RWKV7Config` directly from a BlinkDL `.pth` state dict."""
        vocab_size, n_embd = sd["emb.weight"].shape
        layer_indices = [
            int(k.split(".")[1]) for k in sd if k.startswith("blocks.")
        ]
        n_layer = max(layer_indices) + 1
        r_k = sd["blocks.0.att.r_k"]
        n_head, head_size = int(r_k.shape[0]), int(r_k.shape[1])
        d_ffn = int(sd["blocks.0.ffn.key.weight"].shape[0])

        w1_shape = tuple(int(d) for d in sd["blocks.0.att.w1"].shape)
        decay_lora = w1_shape[1] if w1_shape[0] == n_embd else w1_shape[0]

        a1_shape = tuple(int(d) for d in sd["blocks.0.att.a1"].shape)
        iclr_lora = a1_shape[1] if a1_shape[0] == n_embd else a1_shape[0]

        g1_shape = tuple(int(d) for d in sd["blocks.0.att.g1"].shape)
        gate_lora = g1_shape[1] if g1_shape[0] == n_embd else g1_shape[0]

        val_lora = 32
        if n_layer > 1 and "blocks.1.att.v1" in sd:
            v1_shape = tuple(int(d) for d in sd["blocks.1.att.v1"].shape)
            val_lora = v1_shape[1] if v1_shape[0] == n_embd else v1_shape[0]

        return cls(
            vocab_size=int(vocab_size),
            n_layer=n_layer,
            n_embd=int(n_embd),
            n_head=n_head,
            head_size=head_size,
            d_ffn=d_ffn,
            decay_lora=decay_lora,
            iclr_lora=iclr_lora,
            val_lora=val_lora,
            gate_lora=gate_lora,
            has_head_bias="head.bias" in sd,
            has_ln0="blocks.0.ln0.weight" in sd,
        )


def download_base_checkpoint(
    repo_id: str = DEFAULT_HF_REPO,
    filename: str = DEFAULT_HF_FILENAME,
    cache_dir: Optional[Path] = None,
) -> Path:
    """Download the Apache-2.0 BlinkDL RWKV-7 0.1B base checkpoint via `huggingface_hub`."""
    from huggingface_hub import hf_hub_download  # type: ignore

    local_path = hf_hub_download(
        repo_id=repo_id,
        filename=filename,
        cache_dir=str(cache_dir) if cache_dir else None,
    )
    return Path(local_path)


def _ensure_torch() -> Any:
    import torch  # type: ignore

    return torch


def build_torch_rwkv7(
    cfg: RWKV7Config,
    wkv_backend: str = "auto",
    gradient_checkpointing: bool = True,
) -> Any:
    """Construct the PyTorch `RWKV7Model` (lazy-imports `torch`)."""
    torch = _ensure_torch()
    nn = torch.nn
    F = torch.nn.functional
    from torch.utils.checkpoint import checkpoint as ckpt_fn  # type: ignore

    try:
        from fla.ops.rwkv7 import chunk_rwkv7 as fla_chunk_rwkv7  # type: ignore
    except ImportError:
        fla_chunk_rwkv7 = None

    _sigmoid_lut = torch.tensor(SIGMOID_LUT_Q15, dtype=torch.float32) / 32768.0
    _tanh_lut = torch.tensor(TANH_LUT_Q12, dtype=torch.float32) / 4096.0
    _decay_lut = torch.tensor(RWKV7_DECAY_LUT_Q15, dtype=torch.float32) / 32768.0

    def _lut_interp(x: Any, lut: Any, lo: float, hi: float) -> Any:
        lut_d = lut.to(device=x.device, dtype=torch.float32)
        xf = x.float().clamp(lo, hi)
        pos = (xf - lo) * (256.0 / (hi - lo))
        idx = pos.floor().long().clamp(0, 255)
        frac = pos - idx.float()
        a = lut_d[idx]
        b = lut_d[idx + 1]
        return (a * (1.0 - frac) + b * frac).to(x.dtype)

    def qat_sigmoid(x: Any) -> Any:
        smooth = torch.sigmoid(x.float()).to(x.dtype)
        lut_val = _lut_interp(x, _sigmoid_lut, -8.0, 8.0)
        return smooth + (lut_val - smooth).detach()

    def qat_tanh(x: Any) -> Any:
        smooth = torch.tanh(x.float()).to(x.dtype)
        lut_val = _lut_interp(x, _tanh_lut, -6.0, 6.0)
        return smooth + (lut_val - smooth).detach()

    def qat_rwkv7_decay(z: Any) -> Any:
        smooth = torch.exp(-0.606531 * torch.sigmoid(z.float())).to(z.dtype)
        lut_val = _lut_interp(z, _decay_lut, -8.0, 8.0)
        return smooth + (lut_val - smooth).detach()

    def fake_quant_int8_row(w: Any) -> Any:
        wf = w.float()
        max_abs = wf.abs().amax(dim=-1, keepdim=True)
        scale_q12 = (max_abs * 4096.0 * (128.0 / 127.0)).round().clamp(1.0, 2147483647.0)
        step = scale_q12 / (4096.0 * 128.0)
        q = (wf / step).round().clamp(-127.0, 127.0)
        wq = torch.where(max_abs < 1e-8, torch.zeros_like(wf), q * step).to(w.dtype)
        return w + (wq - w).detach()

    def fake_quant_int4_group64(w: Any) -> Any:
        wf = w.float()
        rows, cols = wf.shape
        gpr = (cols + 63) // 64
        pad_cols = gpr * 64 - cols
        if pad_cols > 0:
            wf_pad = F.pad(wf, (0, pad_cols))
        else:
            wf_pad = wf
        wg = wf_pad.view(rows, gpr, 64)
        max_abs = wg.abs().amax(dim=-1, keepdim=True)
        scale_q12 = (max_abs * 4096.0 * (8.0 / 7.0)).round().clamp(1.0, 32767.0)
        step = scale_q12 / (4096.0 * 8.0)
        q = (wg / step).round().clamp(-7.0, 7.0)
        wq = torch.where(max_abs < 1e-8, torch.zeros_like(wg), q * step)
        wq = wq.view(rows, gpr * 64)[:, :cols].to(w.dtype)
        return w + (wq - w).detach()

    def fake_quant_q12(x: Any, clamp_val: float = 128.0) -> Any:
        xf = x.float().clamp(-clamp_val, clamp_val)
        xq = (xf * 4096.0).round() / 4096.0
        xq = xq.to(x.dtype)
        return x + (xq - x).detach()

    def _quant_w(w: Any, qat: bool, quant_mode: str, is_large: bool) -> Any:
        if not qat:
            return w
        if quant_mode == "q8":
            return fake_quant_int8_row(w)
        if quant_mode == "q4_mixed":
            return fake_quant_int4_group64(w) if is_large else fake_quant_int8_row(w)
        if quant_mode == "q4_all":
            return fake_quant_int4_group64(w)
        raise ValueError(f"unsupported quant_mode '{quant_mode}'")

    def _linear_q(x: Any, weight: Any, qat: bool, quant_mode: str, is_large: bool) -> Any:
        wq = _quant_w(weight, qat, quant_mode, is_large)
        y = F.linear(x, wq)
        return fake_quant_q12(y) if qat else y

    def _lora_mat_q(
        x: Any, mat: Any, expected_in: int, qat: bool, quant_mode: str
    ) -> Any:
        # BlinkDL stores LoRA matrices as (in_features, out_features) (`x @ mat`).
        w_out_in = mat.transpose(0, 1) if mat.shape[0] == expected_in else mat
        wq = _quant_w(w_out_in, qat, quant_mode, is_large=False)
        y = F.linear(x, wq)
        return fake_quant_q12(y) if qat else y

    def _wkv7_recurrent_torch(
        r: Any, w_decay: Any, k: Any, v: Any, kk: Any, a_iclr: Any
    ) -> Any:
        # r, w_decay, k, v, kk, a_iclr: [B, T, H, N]
        bsz, seq_len, n_head, head_size = r.shape
        state = torch.zeros(
            (bsz, n_head, head_size, head_size),
            device=r.device,
            dtype=torch.float32,
        )
        rf = r.float()
        wf = w_decay.float()
        kf = k.float()
        vf = v.float()
        kkf = kk.float()
        af = a_iclr.float()
        outputs = []
        for t in range(seq_len):
            rt = rf[:, t]  # [B, H, N]
            wt = wf[:, t]
            kt = kf[:, t]
            vt = vf[:, t]
            kkt = kkf[:, t]
            at = af[:, t]
            # Left-associated O(N^2) delta-rule matching Rust rwkv7.rs:1128-1148
            sa = torch.einsum("bhij,bhj->bhi", state, kkt)
            kk_a = kkt * at
            state = (
                state * wt.unsqueeze(-2)
                - sa.unsqueeze(-1) * kk_a.unsqueeze(-2)
                + vt.unsqueeze(-1) * kt.unsqueeze(-2)
            )
            yt = torch.einsum("bhij,bhj->bhi", state, rt)
            outputs.append(yt)
        return torch.stack(outputs, dim=1).to(r.dtype)

    class RWKV7TimeMix(nn.Module):
        def __init__(self, layer_id: int) -> None:
            super().__init__()
            self.layer_id = layer_id
            c = cfg.n_embd
            self.x_r = nn.Parameter(torch.full((1, 1, c), 0.4))
            self.x_w = nn.Parameter(torch.full((1, 1, c), 0.5))
            self.x_k = nn.Parameter(torch.full((1, 1, c), 0.4))
            self.x_v = nn.Parameter(torch.full((1, 1, c), 0.3))
            self.x_a = nn.Parameter(torch.full((1, 1, c), 0.5))
            self.x_g = nn.Parameter(torch.full((1, 1, c), 0.4))

            self.w0 = nn.Parameter(torch.full((1, 1, c), -1.5))
            self.w1 = nn.Parameter(torch.zeros(c, cfg.decay_lora))
            self.w2 = nn.Parameter(torch.zeros(cfg.decay_lora, c))

            self.a0 = nn.Parameter(torch.zeros(1, 1, c))
            self.a1 = nn.Parameter(torch.zeros(c, cfg.iclr_lora))
            self.a2 = nn.Parameter(torch.zeros(cfg.iclr_lora, c))

            if layer_id > 0:
                self.v0 = nn.Parameter(torch.zeros(1, 1, c))
                self.v1 = nn.Parameter(torch.zeros(c, cfg.val_lora))
                self.v2 = nn.Parameter(torch.zeros(cfg.val_lora, c))

            self.g1 = nn.Parameter(torch.zeros(c, cfg.gate_lora))
            self.g2 = nn.Parameter(torch.zeros(cfg.gate_lora, c))

            self.k_k = nn.Parameter(torch.ones(1, 1, c))
            self.k_a = nn.Parameter(torch.ones(1, 1, c))
            self.r_k = nn.Parameter(torch.zeros(cfg.n_head, cfg.head_size))

            self.receptance = nn.Linear(c, c, bias=False)
            self.key = nn.Linear(c, c, bias=False)
            self.value = nn.Linear(c, c, bias=False)
            self.output = nn.Linear(c, c, bias=False)
            self.ln_x = nn.GroupNorm(cfg.n_head, c, eps=64e-5)

        def forward(
            self,
            x: Any,
            v_first: Optional[Any],
            qat: bool,
            quant_mode: str,
            backend: str,
        ) -> Tuple[Any, Any]:
            bsz, seq_len, c = x.shape
            h_cnt, hs = cfg.n_head, cfg.head_size

            # Token shift matching RWKV-7 (dx = prev - cur)
            zero_pad = torch.zeros_like(x[:, :1, :])
            x_prev = torch.cat([zero_pad, x[:, :-1, :]], dim=1)
            xx = x_prev - x

            xr = x + xx * self.x_r
            xw = x + xx * self.x_w
            xk = x + xx * self.x_k
            xv = x + xx * self.x_v
            xa = x + xx * self.x_a
            xg = x + xx * self.x_g

            r = _linear_q(xr, self.receptance.weight, qat, quant_mode, True)
            k = _linear_q(xk, self.key.weight, qat, quant_mode, True)
            v = _linear_q(xv, self.value.weight, qat, quant_mode, True)

            w_mid = _lora_mat_q(xw, self.w1, c, qat, quant_mode)
            w_mid = qat_tanh(w_mid) if qat else torch.tanh(w_mid)
            w_z = _lora_mat_q(w_mid, self.w2, cfg.decay_lora, qat, quant_mode) + self.w0

            a_mid = _lora_mat_q(xa, self.a1, c, qat, quant_mode)
            a_z = _lora_mat_q(a_mid, self.a2, cfg.iclr_lora, qat, quant_mode) + self.a0
            a = qat_sigmoid(a_z) if qat else torch.sigmoid(a_z)

            if self.layer_id == 0:
                v_first = v
            else:
                v_mid = _lora_mat_q(xv, self.v1, c, qat, quant_mode)
                v_z = _lora_mat_q(v_mid, self.v2, cfg.val_lora, qat, quant_mode) + self.v0
                v_gate = qat_sigmoid(v_z) if qat else torch.sigmoid(v_z)
                v = v + (v_first - v) * v_gate

            g_mid = _lora_mat_q(xg, self.g1, c, qat, quant_mode)
            g_mid = qat_sigmoid(g_mid) if qat else torch.sigmoid(g_mid)
            g = _lora_mat_q(g_mid, self.g2, cfg.gate_lora, qat, quant_mode)

            kk = F.normalize(
                (k * self.k_k).view(bsz, seq_len, h_cnt, hs).float(),
                dim=-1,
                p=2.0,
            ).view(bsz, seq_len, c).to(k.dtype)
            k = k * (1.0 + (a - 1.0) * self.k_a)

            w_decay = (
                qat_rwkv7_decay(w_z)
                if qat
                else torch.exp(-0.606531 * torch.sigmoid(w_z.float())).to(w_z.dtype)
            )

            rh = r.view(bsz, seq_len, h_cnt, hs)
            kh = k.view(bsz, seq_len, h_cnt, hs)
            vh = v.view(bsz, seq_len, h_cnt, hs)
            kkh = kk.view(bsz, seq_len, h_cnt, hs)
            ah = a.view(bsz, seq_len, h_cnt, hs)
            wh = w_decay.view(bsz, seq_len, h_cnt, hs)

            use_fla = (
                fla_chunk_rwkv7 is not None
                and backend in ("auto", "fla")
                and x.is_cuda
            )
            if use_fla:
                # fla expects log-decay w = -0.606531 * sigmoid(w_z), a = -kk, b = kk * a_iclr
                log_w = -0.606531 * torch.sigmoid(w_z.float()).view(
                    bsz, seq_len, h_cnt, hs
                )
                yh, _ = fla_chunk_rwkv7(
                    r=rh,
                    w=log_w,
                    k=kh,
                    v=vh,
                    a=-kkh,
                    b=kkh * ah,
                )
            else:
                yh = _wkv7_recurrent_torch(rh, wh, kh, vh, kkh, ah)

            y_flat = yh.reshape(bsz * seq_len, c)
            y_gn = self.ln_x(y_flat).view(bsz, seq_len, c)
            bonus = (
                (rh * kh * self.r_k.view(1, 1, h_cnt, hs)).sum(dim=-1, keepdim=True)
                * vh
            ).view(bsz, seq_len, c)
            y_out = (y_gn + bonus) * g
            out = _linear_q(y_out, self.output.weight, qat, quant_mode, True)
            return out, v_first

    class RWKV7ChannelMix(nn.Module):
        def __init__(self) -> None:
            super().__init__()
            c = cfg.n_embd
            self.x_k = nn.Parameter(torch.full((1, 1, c), 0.5))
            self.key = nn.Linear(c, cfg.d_ffn, bias=False)
            self.value = nn.Linear(cfg.d_ffn, c, bias=False)

        def forward(self, x: Any, qat: bool, quant_mode: str) -> Any:
            zero_pad = torch.zeros_like(x[:, :1, :])
            x_prev = torch.cat([zero_pad, x[:, :-1, :]], dim=1)
            xk = x + (x_prev - x) * self.x_k
            k = _linear_q(xk, self.key.weight, qat, quant_mode, True)
            k = torch.relu(k) ** 2
            if qat:
                k = fake_quant_q12(k)
            return _linear_q(k, self.value.weight, qat, quant_mode, True)

    class RWKV7Block(nn.Module):
        def __init__(self, layer_id: int) -> None:
            super().__init__()
            self.layer_id = layer_id
            if layer_id == 0 and cfg.has_ln0:
                self.ln0 = nn.LayerNorm(cfg.n_embd, eps=1e-5)
            self.ln1 = nn.LayerNorm(cfg.n_embd, eps=1e-5)
            self.ln2 = nn.LayerNorm(cfg.n_embd, eps=1e-5)
            self.att = RWKV7TimeMix(layer_id)
            self.ffn = RWKV7ChannelMix()

        def forward(
            self,
            x: Any,
            v_first: Optional[Any],
            qat: bool,
            quant_mode: str,
            backend: str,
        ) -> Tuple[Any, Any]:
            if self.layer_id == 0 and hasattr(self, "ln0"):
                x = self.ln0(x)
            att_out, v_first = self.att(self.ln1(x), v_first, qat, quant_mode, backend)
            x = x + att_out
            x = x + self.ffn(self.ln2(x), qat, quant_mode)
            if qat:
                x = fake_quant_q12(x)
            return x, v_first

    class RWKV7Model(nn.Module):
        def __init__(self) -> None:
            super().__init__()
            self.config = cfg
            self.wkv_backend = wkv_backend
            self.gradient_checkpointing = gradient_checkpointing
            self.qat_enabled = False
            self.quant_mode = "q8"

            self.emb = nn.Embedding(cfg.vocab_size, cfg.n_embd)
            self.blocks = nn.ModuleList(
                [RWKV7Block(i) for i in range(cfg.n_layer)]
            )
            self.ln_out = nn.LayerNorm(cfg.n_embd, eps=1e-5)
            self.head = nn.Linear(cfg.n_embd, cfg.vocab_size, bias=cfg.has_head_bias)

        def set_qat(self, enabled: bool, quant_mode: str = "q8") -> None:
            if quant_mode not in ("q8", "q4_mixed", "q4_all"):
                raise ValueError(f"unsupported quant_mode '{quant_mode}'")
            self.qat_enabled = bool(enabled)
            self.quant_mode = quant_mode

        def fold_ln0_into_emb(self) -> Any:
            emb_w = self.emb.weight.detach().float()
            if hasattr(self.blocks[0], "ln0"):
                ln0 = self.blocks[0].ln0
                emb_w = F.layer_norm(
                    emb_w,
                    (cfg.n_embd,),
                    weight=ln0.weight.detach().float(),
                    bias=ln0.bias.detach().float(),
                    eps=1e-5,
                )
            return emb_w

        def configure_optimizer_groups(
            self, weight_decay: float = 0.01
        ) -> List[Dict[str, Any]]:
            decay_params = []
            no_decay_params = []
            for name, param in self.named_parameters():
                if not param.requires_grad:
                    continue
                is_large_proj = (
                    param.ndim == 2
                    and (
                        ".att.receptance." in name
                        or ".att.key." in name
                        or ".att.value." in name
                        or ".att.output." in name
                        or ".ffn.key." in name
                        or ".ffn.value." in name
                    )
                )
                if is_large_proj:
                    decay_params.append(param)
                else:
                    no_decay_params.append(param)
            return [
                {"params": decay_params, "weight_decay": weight_decay},
                {"params": no_decay_params, "weight_decay": 0.0},
            ]

        def forward(
            self, input_ids: Any, targets: Optional[Any] = None
        ) -> Tuple[Any, Optional[Any]]:
            emb_w = _quant_w(
                self.emb.weight,
                self.qat_enabled,
                self.quant_mode,
                is_large=False,
            )
            x = F.embedding(input_ids, emb_w)
            v_first = None

            for block in self.blocks:
                if self.gradient_checkpointing and self.training:
                    v_arg = v_first if v_first is not None else x.new_zeros(1)
                    x, v_first = ckpt_fn(
                        lambda inp, vf, b=block: b(
                            inp,
                            None if b.layer_id == 0 else vf,
                            self.qat_enabled,
                            self.quant_mode,
                            self.wkv_backend,
                        ),
                        x,
                        v_arg,
                        use_reentrant=False,
                    )
                else:
                    x, v_first = block(
                        x,
                        v_first,
                        self.qat_enabled,
                        self.quant_mode,
                        self.wkv_backend,
                    )

            x = self.ln_out(x)
            head_w = _quant_w(
                self.head.weight,
                self.qat_enabled,
                self.quant_mode,
                is_large=True,
            )
            logits = F.linear(x, head_w, self.head.bias)
            loss = None
            if targets is not None:
                loss = F.cross_entropy(
                    logits.reshape(-1, logits.shape[-1]).float(),
                    targets.reshape(-1),
                )
            return logits, loss

    return RWKV7Model()


def load_blinkdl_checkpoint(
    path: Path,
    map_location: str = "cpu",
    wkv_backend: str = "auto",
    gradient_checkpointing: bool = True,
) -> Any:
    """Load an official BlinkDL RWKV-7 `.pth` (or `train_qat.py` `.pt`) checkpoint."""
    torch = _ensure_torch()
    raw = torch.load(str(path), map_location=map_location, weights_only=False)
    if isinstance(raw, dict) and "model_state_dict" in raw:
        sd = raw["model_state_dict"]
    else:
        sd = raw
    cfg = RWKV7Config.from_blinkdl_state_dict(sd)
    model = build_torch_rwkv7(
        cfg,
        wkv_backend=wkv_backend,
        gradient_checkpointing=gradient_checkpointing,
    )
    missing, unexpected = model.load_state_dict(sd, strict=False)
    if missing or unexpected:
        raise ValueError(
            f"BlinkDL checkpoint mismatch for {path}: missing={missing}, unexpected={unexpected}"
        )
    return model
