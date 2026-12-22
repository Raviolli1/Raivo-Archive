"""Bit-exact integer-only `RNLM2` (`RWKV-7 x070`) simulator & binary codec.

Matches `crates/neural-codec/src/math.rs`, `rwkv7.rs`, and `rnlm_verify.rs` with 0-bit parity:
- Uses the exact 4 frozen 257-entry LUT arrays copied verbatim from `math.rs`.
- Uses pure Python arbitrary-precision integers (or vectorized NumPy `int64` when installed)
  with zero floating-point operations anywhere in inference, state updates, norms, or CDFs.
- Encodes/decodes the exact 64-byte `RNLM2` header and tensor stream.
- Supports `TokenCacheAdapter` (FNV-1a 4-slot order 1..=4) and `RNLM2_FLAG_HAS_HEAD_BIAS`.
"""

from __future__ import annotations

import hashlib
import math
import struct
from dataclasses import dataclass
from typing import Any, Dict, List, Optional, Sequence, Tuple, Union

try:
    import numpy as np  # type: ignore
except ImportError:  # pragma: no cover - pure-Python fallback used when numpy absent
    np = None  # type: ignore

from rwkv_vocab import RWKV7_BOS_TOKEN, RwkvWorldTokenizer

# ---------------------------------------------------------------------------
# RNLM2 Wire & Fixed-Point Constants (exact match to math.rs & rwkv7.rs)
# ---------------------------------------------------------------------------

RNLM_MAGIC = b"RNLM"
RNLM_VERSION_2 = 2
RNLM_ARCH_RWKV7_X070_V1 = 2
RNLM_HEADER_LEN = 64
RNLM_HEADER_FMT = "<4sIIIIIIIIHHHHBBHIIQ"
assert struct.calcsize(RNLM_HEADER_FMT) == RNLM_HEADER_LEN

RNLM2_FLAG_HAS_HEAD_BIAS = 1 << 0

QUANT_MODE_TO_ID = {"q8": 0, "q4_mixed": 1, "q4_all": 2}
QUANT_ID_TO_MODE = {0: "q8", 1: "q4_mixed", 2: "q4_all"}

MATRIX_DTYPE_INT8_ROW = 0
MATRIX_DTYPE_INT4_GROUP64 = 1

Q12_BITS = 12
Q12_SCALE = 1 << Q12_BITS  # 4096
Q15_BITS = 15
Q15_SCALE = 1 << Q15_BITS  # 32768

ACT_CLAMP_Q12 = 524_288
STATE_CLAMP_Q15 = 1 << 24  # 16_777_216
EPS_LN_Q24 = 168
EPS_GN_Q24 = 10_737

PROB_BITS_24 = 24
PROB_SCALE_24 = 1 << PROB_BITS_24  # 16_777_216
MAX_RNLM2_VOCAB_SIZE = 65_536

I32_MIN = -(1 << 31)
I32_MAX = (1 << 31) - 1

# Exact verbatim copies from crates/neural-codec/src/math.rs lines 346-436.
SIGMOID_LUT_Q15: Tuple[int, ...] = (
    11, 12, 12, 13, 14, 15, 16, 17, 18, 19, 21, 22, 23, 25, 26, 28,
    30, 32, 34, 36, 38, 41, 43, 46, 49, 52, 56, 59, 63, 67, 72, 76,
    81, 86, 92, 98, 104, 111, 118, 125, 133, 142, 151, 161, 171, 182, 194, 206,
    219, 233, 248, 264, 281, 299, 318, 338, 360, 383, 407, 433, 461, 490, 521, 554,
    589, 627, 666, 708, 753, 800, 851, 904, 961, 1021, 1084, 1152, 1223, 1299, 1379, 1464,
    1554, 1649, 1750, 1856, 1969, 2088, 2213, 2346, 2486, 2633, 2789, 2952, 3124, 3306, 3496, 3696,
    3906, 4126, 4357, 4599, 4851, 5115, 5391, 5678, 5978, 6289, 6613, 6949, 7297, 7658, 8031, 8416,
    8813, 9221, 9641, 10072, 10513, 10964, 11424, 11894, 12371, 12856, 13348, 13845, 14347, 14852, 15361, 15872,
    16384, 16896, 17407, 17916, 18421, 18923, 19420, 19912, 20397, 20874, 21344, 21804, 22255, 22696, 23127, 23547,
    23955, 24352, 24737, 25110, 25471, 25819, 26155, 26479, 26790, 27090, 27377, 27653, 27917, 28169, 28411, 28642,
    28862, 29072, 29272, 29462, 29644, 29816, 29979, 30135, 30282, 30422, 30555, 30680, 30799, 30912, 31018, 31119,
    31214, 31304, 31389, 31469, 31545, 31616, 31684, 31747, 31807, 31864, 31917, 31968, 32015, 32060, 32102, 32141,
    32179, 32214, 32247, 32278, 32307, 32335, 32361, 32385, 32408, 32430, 32450, 32469, 32487, 32504, 32520, 32535,
    32549, 32562, 32574, 32586, 32597, 32607, 32617, 32626, 32635, 32643, 32650, 32657, 32664, 32670, 32676, 32682,
    32687, 32692, 32696, 32701, 32705, 32709, 32712, 32716, 32719, 32722, 32725, 32727, 32730, 32732, 32734, 32736,
    32738, 32740, 32742, 32743, 32745, 32746, 32747, 32749, 32750, 32751, 32752, 32753, 32754, 32755, 32756, 32756,
    32757,
)

TANH_LUT_Q12: Tuple[int, ...] = (
    -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096,
    -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4095, -4095, -4095, -4095, -4095, -4095, -4095,
    -4095, -4095, -4095, -4095, -4095, -4094, -4094, -4094, -4094, -4094, -4093, -4093, -4093, -4093, -4092, -4092,
    -4091, -4091, -4091, -4090, -4089, -4089, -4088, -4087, -4086, -4085, -4084, -4083, -4082, -4081, -4079, -4078,
    -4076, -4074, -4072, -4069, -4067, -4064, -4061, -4057, -4053, -4049, -4044, -4039, -4034, -4028, -4021, -4014,
    -4006, -3997, -3988, -3977, -3966, -3953, -3939, -3924, -3908, -3890, -3870, -3848, -3825, -3799, -3771, -3741,
    -3707, -3671, -3632, -3589, -3543, -3492, -3438, -3379, -3315, -3246, -3172, -3092, -3007, -2915, -2817, -2713,
    -2602, -2484, -2359, -2227, -2088, -1943, -1791, -1632, -1468, -1298, -1123, -943, -759, -572, -383, -192,
    0, 192, 383, 572, 759, 943, 1123, 1298, 1468, 1632, 1791, 1943, 2088, 2227, 2359, 2484,
    2602, 2713, 2817, 2915, 3007, 3092, 3172, 3246, 3315, 3379, 3438, 3492, 3543, 3589, 3632, 3671,
    3707, 3741, 3771, 3799, 3825, 3848, 3870, 3890, 3908, 3924, 3939, 3953, 3966, 3977, 3988, 3997,
    4006, 4014, 4021, 4028, 4034, 4039, 4044, 4049, 4053, 4057, 4061, 4064, 4067, 4069, 4072, 4074,
    4076, 4078, 4079, 4081, 4082, 4083, 4084, 4085, 4086, 4087, 4088, 4089, 4089, 4090, 4091, 4091,
    4091, 4092, 4092, 4093, 4093, 4093, 4093, 4094, 4094, 4094, 4094, 4094, 4095, 4095, 4095, 4095,
    4095, 4095, 4095, 4095, 4095, 4095, 4095, 4095, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096,
    4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096,
    4096,
)

RWKV7_DECAY_LUT_Q15: Tuple[int, ...] = (
    32761, 32761, 32760, 32760, 32759, 32759, 32758, 32758, 32757, 32756, 32756, 32755, 32754, 32753, 32752, 32751,
    32750, 32749, 32747, 32746, 32745, 32743, 32742, 32740, 32738, 32736, 32734, 32732, 32730, 32727, 32725, 32722,
    32719, 32716, 32712, 32709, 32705, 32701, 32697, 32692, 32687, 32682, 32677, 32671, 32664, 32658, 32651, 32643,
    32635, 32627, 32618, 32608, 32598, 32587, 32576, 32563, 32550, 32537, 32522, 32506, 32490, 32472, 32453, 32434,
    32412, 32390, 32366, 32341, 32314, 32286, 32256, 32224, 32191, 32155, 32117, 32077, 32034, 31990, 31942, 31892,
    31839, 31783, 31724, 31661, 31595, 31526, 31453, 31376, 31294, 31209, 31120, 31025, 30927, 30823, 30715, 30601,
    30482, 30358, 30229, 30094, 29954, 29808, 29656, 29499, 29336, 29167, 28993, 28813, 28628, 28437, 28242, 28041,
    27836, 27626, 27413, 27195, 26974, 26749, 26522, 26293, 26062, 25829, 25595, 25360, 25126, 24892, 24658, 24426,
    24196, 23968, 23742, 23520, 23301, 23085, 22874, 22666, 22464, 22266, 22074, 21886, 21704, 21528, 21357, 21192,
    21032, 20878, 20730, 20587, 20450, 20319, 20193, 20072, 19957, 19846, 19741, 19641, 19545, 19454, 19367, 19284,
    19206, 19131, 19061, 18994, 18930, 18870, 18813, 18759, 18708, 18659, 18614, 18570, 18530, 18491, 18455, 18420,
    18388, 18357, 18328, 18301, 18275, 18251, 18229, 18207, 18187, 18168, 18150, 18133, 18117, 18102, 18088, 18075,
    18062, 18051, 18040, 18029, 18019, 18010, 18002, 17993, 17986, 17979, 17972, 17966, 17960, 17954, 17949, 17944,
    17939, 17935, 17931, 17927, 17923, 17920, 17916, 17913, 17911, 17908, 17905, 17903, 17901, 17899, 17897, 17895,
    17893, 17892, 17890, 17889, 17887, 17886, 17885, 17884, 17883, 17882, 17881, 17880, 17879, 17878, 17878, 17877,
    17876, 17876, 17875, 17875, 17874, 17874, 17873, 17873, 17872, 17872, 17872, 17871, 17871, 17871, 17871, 17870,
    17870,
)

EXP2_NEG_FRAC_LUT_Q20: Tuple[int, ...] = (
    1048576, 1045741, 1042913, 1040093, 1037281, 1034476, 1031679, 1028889, 1026107, 1023333,
    1020566, 1017806, 1015054, 1012309, 1009572, 1006842, 1004120, 1001405, 998697, 995997,
    993303, 990618, 987939, 985268, 982604, 979947, 977297, 974654, 972019, 969391,
    966770, 964155, 961548, 958948, 956356, 953770, 951191, 948619, 946054, 943496,
    940944, 938400, 935863, 933332, 930809, 928292, 925782, 923278, 920782, 918292,
    915809, 913333, 910863, 908400, 905944, 903494, 901051, 898615, 896185, 893762,
    891345, 888935, 886532, 884134, 881744, 879360, 876982, 874611, 872246, 869887,
    867535, 865189, 862850, 860517, 858190, 855869, 853555, 851247, 848946, 846650,
    844361, 842078, 839801, 837530, 835265, 833007, 830754, 828508, 826268, 824034,
    821806, 819583, 817367, 815157, 812953, 810755, 808563, 806376, 804196, 802021,
    799853, 797690, 795533, 793382, 791237, 789097, 786964, 784836, 782714, 780597,
    778487, 776382, 774282, 772189, 770101, 768018, 765942, 763871, 761805, 759745,
    757691, 755642, 753599, 751561, 749529, 747502, 745481, 743465, 741455, 739450,
    737451, 735457, 733468, 731485, 729507, 727535, 725567, 723605, 721649, 719698,
    717752, 715811, 713875, 711945, 710020, 708100, 706185, 704276, 702372, 700472,
    698578, 696689, 694806, 692927, 691053, 689185, 687321, 685463, 683609, 681761,
    679917, 678079, 676245, 674417, 672593, 670775, 668961, 667152, 665348, 663549,
    661755, 659966, 658181, 656401, 654627, 652856, 651091, 649331, 647575, 645824,
    644078, 642336, 640599, 638867, 637140, 635417, 633699, 631985, 630276, 628572,
    626872, 625177, 623487, 621801, 620120, 618443, 616771, 615103, 613440, 611781,
    610127, 608477, 606832, 605191, 603555, 601923, 600295, 598672, 597053, 595439,
    593829, 592223, 590622, 589025, 587432, 585844, 584260, 582680, 581104, 579533,
    577966, 576403, 574845, 573290, 571740, 570194, 568652, 567115, 565581, 564052,
    562527, 561006, 559489, 557976, 556467, 554963, 553462, 551966, 550473, 548985,
    547500, 546020, 544543, 543071, 541603, 540138, 538678, 537221, 535768, 534320,
    532875, 531434, 529997, 528564, 527135, 525709, 524288,
)

# ---------------------------------------------------------------------------
# Scalar Integer Primitives
# ---------------------------------------------------------------------------


def clamp(v: int, lo: int, hi: int) -> int:
    if v < lo:
        return lo
    if v > hi:
        return hi
    return v


def sat_add_i32(a: int, b: int) -> int:
    return clamp(a + b, I32_MIN, I32_MAX)


def sat_sub_i32(a: int, b: int) -> int:
    return clamp(a - b, I32_MIN, I32_MAX)


def int_sigmoid_q15(x_q12: int) -> int:
    clamped = clamp(x_q12, -32_768, 32_768)
    u = clamped + 32_768
    idx = u >> 8
    if idx >= 256:
        return SIGMOID_LUT_Q15[256]
    frac = u & 255
    a = SIGMOID_LUT_Q15[idx]
    b = SIGMOID_LUT_Q15[idx + 1]
    return (a * (256 - frac) + b * frac + 128) >> 8


def int_tanh_q12(x_q12: int) -> int:
    clamped = clamp(x_q12, -24_576, 24_576)
    u = clamped + 24_576
    idx = u // 192
    if idx >= 256:
        return TANH_LUT_Q12[256]
    frac = u - idx * 192
    a = TANH_LUT_Q12[idx]
    b = TANH_LUT_Q12[idx + 1]
    num = a * (192 - frac) + b * frac
    # Match Rust truncating division toward zero for negative numerators:
    if num >= 0:
        return (num + 96) // 192
    return -((-num + 96) // 192)


def int_rwkv7_decay_q15(z_q12: int) -> int:
    clamped = clamp(z_q12, -32_768, 32_768)
    u = clamped + 32_768
    idx = u >> 8
    if idx >= 256:
        return RWKV7_DECAY_LUT_Q15[256]
    frac = u & 255
    a = RWKV7_DECAY_LUT_Q15[idx]
    b = RWKV7_DECAY_LUT_Q15[idx + 1]
    return (a * (256 - frac) + b * frac + 128) >> 8


def int_exp_neg_q20(neg_x_q12: int) -> int:
    clamped = clamp(neg_x_q12, -81_920, 0)
    mag_log2_q12 = ((-clamped) * 94_548 + 32_768) >> 16
    int_part = mag_log2_q12 >> Q12_BITS
    if int_part >= 21:
        return 0
    frac_q12 = mag_log2_q12 & 4_095
    idx = frac_q12 >> 4
    sub = frac_q12 & 15
    a = EXP2_NEG_FRAC_LUT_Q20[idx]
    b = EXP2_NEG_FRAC_LUT_Q20[idx + 1]
    val = (a * (16 - sub) + b * sub + 8) >> 4
    return val >> int_part


def layer_norm_q12(
    x: Sequence[int], w_q12: Sequence[int], b_q12: Sequence[int], eps_q24: int
) -> List[int]:
    d = len(x)
    if d == 0:
        return []
    mean = (sum(x) + (d >> 1)) // d
    var_sum = 0
    for v in x:
        diff = v - mean
        var_sum += diff * diff
    var_q24 = (var_sum // d) + eps_q24
    std_q12 = max(math.isqrt(var_q24), 1)
    half = std_q12 >> 1
    out: List[int] = [0] * d
    for i in range(d):
        diff = x[i] - mean
        scaled = (diff * w_q12[i] + half) // std_q12
        out[i] = clamp(scaled + b_q12[i], -ACT_CLAMP_Q12, ACT_CLAMP_Q12)
    return out


def group_norm_q12(
    x: Sequence[int],
    groups: int,
    w_q12: Sequence[int],
    b_q12: Sequence[int],
    eps_q24: int,
) -> List[int]:
    d = len(x)
    group_size = d // groups
    out: List[int] = []
    for g in range(groups):
        lo = g * group_size
        hi = lo + group_size
        out.extend(layer_norm_q12(x[lo:hi], w_q12[lo:hi], b_q12[lo:hi], eps_q24))
    return out


def l2_norm_per_head_q15(
    k_times_kk_q12: Sequence[int], n_head: int, head_size: int
) -> List[int]:
    out = [0] * (n_head * head_size)
    for h in range(n_head):
        lo = h * head_size
        hi = lo + head_size
        sl = k_times_kk_q12[lo:hi]
        sum_sq = 0
        for v in sl:
            sum_sq += v * v
        if sum_sq == 0:
            continue
        norm_q15 = max(math.isqrt(sum_sq * 64), 1)
        half = norm_q15 >> 1
        for i in range(head_size):
            q15 = ((sl[i] << 18) + half) // norm_q15
            out[lo + i] = clamp(q15, -Q15_SCALE, Q15_SCALE)
    return out


def logits_to_cdf_24bit(logits_q12: Sequence[int]) -> List[int]:
    v = len(logits_q12)
    if v == 1:
        return [0, PROB_SCALE_24]
    max_logit = logits_q12[0]
    argmax = 0
    for i in range(1, v):
        l_val = logits_q12[i]
        if l_val > max_logit:
            max_logit = l_val
            argmax = i

    weights = [0] * v
    sum_w = 0
    for i, l_val in enumerate(logits_q12):
        diff = sat_sub_i32(l_val, max_logit)
        w = int_exp_neg_q20(diff)
        weights[i] = w
        sum_w += w

    free_mass = PROB_SCALE_24 - v
    denom = max(sum_w, 1)
    freqs = [0] * v
    used = v
    for i, w in enumerate(weights):
        extra = (w * free_mass) // denom
        freqs[i] = 1 + extra
        used += extra
    freqs[argmax] += PROB_SCALE_24 - used

    cdf = [0] * (v + 1)
    acc = 0
    for i, f in enumerate(freqs):
        acc += f
        cdf[i + 1] = acc
    assert cdf[v] == PROB_SCALE_24
    return cdf


# ---------------------------------------------------------------------------
# Flat float helpers (supports Python lists, NumPy arrays, or PyTorch tensors)
# ---------------------------------------------------------------------------


def _to_flat_floats(values: Any, expected_len: int) -> List[float]:
    if hasattr(values, "detach"):
        values = values.detach().to(dtype=_get_torch_float32()).cpu().tolist()
    elif np is not None and isinstance(values, np.ndarray):
        values = values.astype(np.float64, copy=False).reshape(-1).tolist()
    flat: List[float] = []

    def _collect(obj: Any) -> None:
        if isinstance(obj, (list, tuple)):
            for item in obj:
                _collect(item)
        else:
            flat.append(float(obj))

    _collect(values)
    if len(flat) != expected_len:
        raise ValueError(f"expected {expected_len} elements, got {len(flat)}")
    return flat


def _get_torch_float32() -> Any:
    import torch  # type: ignore

    return torch.float32


def _round_half_away_from_zero(val: float) -> int:
    """Match Rust `f64::round()` (ties away from zero, NOT Python banker's round!)."""
    if val >= 0.0:
        return math.floor(val + 0.5)
    return -math.floor(-val + 0.5)


def quantize_vec_q12(values: Any, expected_len: int) -> List[int]:
    flat = _to_flat_floats(values, expected_len)
    return [
        clamp(_round_half_away_from_zero(v * Q12_SCALE), I32_MIN, I32_MAX) for v in flat
    ]


# ---------------------------------------------------------------------------
# Quantized Matrices (PerRowInt8Matrix & Group64Int4Matrix)
# ---------------------------------------------------------------------------


class PerRowInt8Matrix:
    """Exact mirror of Rust `PerRowInt8Matrix` (`MatrixDtype::Int8Row = 0`)."""

    dtype_tag = MATRIX_DTYPE_INT8_ROW

    def __init__(
        self, rows: int, cols: int, scales_q12: List[int], weights: List[int]
    ) -> None:
        self.rows = rows
        self.cols = cols
        self.scales_q12 = scales_q12
        self.weights = weights
        self._np_w = None
        self._np_s = None
        if np is not None:
            self._np_w = np.asarray(weights, dtype=np.int64).reshape(rows, cols)
            self._np_s = np.asarray(scales_q12, dtype=np.int64)

    @classmethod
    def quantize_from_floats(cls, rows: int, cols: int, values: Any) -> "PerRowInt8Matrix":
        flat = _to_flat_floats(values, rows * cols)
        scales_q12: List[int] = []
        weights: List[int] = []
        for r in range(rows):
            row = flat[r * cols : (r + 1) * cols]
            max_abs = 0.0
            for v in row:
                av = abs(v)
                if av > max_abs:
                    max_abs = av
            if max_abs < 1e-8:
                scales_q12.append(0)
                weights.extend([0] * cols)
                continue
            scale_q12 = clamp(
                _round_half_away_from_zero(max_abs * 4096.0 * (128.0 / 127.0)),
                1,
                I32_MAX,
            )
            scales_q12.append(scale_q12)
            inv_step = (4096.0 * 128.0) / float(scale_q12)
            for v in row:
                weights.append(clamp(_round_half_away_from_zero(v * inv_step), -127, 127))
        return cls(rows, cols, scales_q12, weights)

    def row_q12(self, row_idx: int) -> List[int]:
        scale = self.scales_q12[row_idx]
        if scale == 0:
            return [0] * self.cols
        lo = row_idx * self.cols
        row = self.weights[lo : lo + self.cols]
        return [
            clamp((w * scale + 64) >> 7, -ACT_CLAMP_Q12, ACT_CLAMP_Q12) for w in row
        ]

    def matvec_q12(self, x_q12: Sequence[int]) -> List[int]:
        if self._np_w is not None and self._np_s is not None:
            xv = np.asarray(x_q12, dtype=np.int64)
            accs = self._np_w @ xv
            scaled = (accs * self._np_s + (1 << 18)) >> 19
            scaled = np.where(self._np_s == 0, 0, scaled)
            return np.clip(scaled, -ACT_CLAMP_Q12, ACT_CLAMP_Q12).tolist()
        out = [0] * self.rows
        cols = self.cols
        w_all = self.weights
        for r in range(self.rows):
            scale = self.scales_q12[r]
            if scale == 0:
                continue
            lo = r * cols
            acc = 0
            for j in range(cols):
                acc += w_all[lo + j] * x_q12[j]
            out[r] = clamp((acc * scale + (1 << 18)) >> 19, -ACT_CLAMP_Q12, ACT_CLAMP_Q12)
        return out

    def encode(self) -> bytes:
        header = struct.pack("<BII", MATRIX_DTYPE_INT8_ROW, self.rows, self.cols)
        scales_b = struct.pack(f"<{self.rows}i", *self.scales_q12)
        weights_b = struct.pack(f"<{len(self.weights)}b", *self.weights)
        return header + scales_b + weights_b

    @classmethod
    def decode_body(
        cls, buf: bytes, cursor: int, rows: int, cols: int
    ) -> Tuple["PerRowInt8Matrix", int]:
        scale_bytes = rows * 4
        weight_bytes = rows * cols
        if cursor + scale_bytes + weight_bytes > len(buf):
            raise ValueError("truncated PerRowInt8Matrix payload")
        scales = list(struct.unpack_from(f"<{rows}i", buf, cursor))
        cursor += scale_bytes
        weights = list(struct.unpack_from(f"<{weight_bytes}b", buf, cursor))
        cursor += weight_bytes
        return cls(rows, cols, scales, weights), cursor


class Group64Int4Matrix:
    """Exact mirror of Rust `Group64Int4Matrix` (`MatrixDtype::Int4Group64 = 1`)."""

    dtype_tag = MATRIX_DTYPE_INT4_GROUP64

    def __init__(
        self,
        rows: int,
        cols: int,
        scales_q12: List[int],
        packed_weights: bytes,
    ) -> None:
        self.rows = rows
        self.cols = cols
        self.groups_per_row = (cols + 63) // 64
        self.scales_q12 = scales_q12
        self.packed_weights = packed_weights
        self._unpacked_np = None
        self._scales_np = None
        if np is not None:
            raw_u8 = np.frombuffer(packed_weights, dtype=np.uint8).reshape(
                rows, self.groups_per_row, 32
            )
            lo = ((raw_u8 & 0x0F).astype(np.int8) << 4) >> 4
            hi = (raw_u8.astype(np.int8)) >> 4
            interleaved = np.empty(
                (rows, self.groups_per_row, 64), dtype=np.int64
            )
            interleaved[:, :, 0::2] = lo.astype(np.int64)
            interleaved[:, :, 1::2] = hi.astype(np.int64)
            self._unpacked_np = interleaved
            self._scales_np = np.asarray(scales_q12, dtype=np.int64).reshape(
                rows, self.groups_per_row
            )

    @classmethod
    def quantize_from_floats(
        cls, rows: int, cols: int, values: Any
    ) -> "Group64Int4Matrix":
        flat = _to_flat_floats(values, rows * cols)
        gpr = (cols + 63) // 64
        scales_q12: List[int] = []
        packed = bytearray(rows * gpr * 32)
        for r in range(rows):
            row = flat[r * cols : (r + 1) * cols]
            for g in range(gpr):
                c0 = g * 64
                c1 = min(c0 + 64, cols)
                sl = row[c0:c1]
                max_abs = 0.0
                for v in sl:
                    av = abs(v)
                    if av > max_abs:
                        max_abs = av
                if max_abs < 1e-8:
                    scales_q12.append(0)
                    continue
                scale_q12 = clamp(
                    _round_half_away_from_zero(max_abs * 4096.0 * (8.0 / 7.0)),
                    1,
                    32_767,
                )
                scales_q12.append(scale_q12)
                inv_step = (4096.0 * 8.0) / float(scale_q12)
                base_off = (r * gpr + g) * 32
                for pair in range(32):
                    j0 = pair * 2
                    j1 = j0 + 1
                    q0 = (
                        clamp(_round_half_away_from_zero(sl[j0] * inv_step), -7, 7)
                        if c0 + j0 < c1
                        else 0
                    )
                    q1 = (
                        clamp(_round_half_away_from_zero(sl[j1] * inv_step), -7, 7)
                        if c0 + j1 < c1
                        else 0
                    )
                    packed[base_off + pair] = (q0 & 0x0F) | ((q1 & 0x0F) << 4)
        return cls(rows, cols, scales_q12, bytes(packed))

    @staticmethod
    def _unpack_nibble(nibble: int) -> int:
        return nibble - 16 if nibble >= 8 else nibble

    def row_q12(self, row_idx: int) -> List[int]:
        out = [0] * self.cols
        gpr = self.groups_per_row
        for g in range(gpr):
            scale = self.scales_q12[row_idx * gpr + g]
            c0 = g * 64
            c1 = min(c0 + 64, self.cols)
            if scale == 0:
                continue
            base_off = (row_idx * gpr + g) * 32
            for pair in range(32):
                idx0 = c0 + pair * 2
                if idx0 >= c1:
                    break
                byte = self.packed_weights[base_off + pair]
                w0 = self._unpack_nibble(byte & 0x0F)
                out[idx0] = clamp((w0 * scale + 4) >> 3, -ACT_CLAMP_Q12, ACT_CLAMP_Q12)
                idx1 = idx0 + 1
                if idx1 < c1:
                    w1 = self._unpack_nibble((byte >> 4) & 0x0F)
                    out[idx1] = clamp((w1 * scale + 4) >> 3, -ACT_CLAMP_Q12, ACT_CLAMP_Q12)
        return out

    def matvec_q12(self, x_q12: Sequence[int]) -> List[int]:
        if self._unpacked_np is not None and self._scales_np is not None:
            padded_len = self.groups_per_row * 64
            xp = np.zeros(padded_len, dtype=np.int64)
            xp[: self.cols] = np.asarray(x_q12, dtype=np.int64)
            xg = xp.reshape(1, self.groups_per_row, 64)
            tile_accs = (self._unpacked_np * xg).sum(axis=2)
            row_accs = (tile_accs * self._scales_np).sum(axis=1)
            out = (row_accs + (1 << 14)) >> 15
            return np.clip(out, -ACT_CLAMP_Q12, ACT_CLAMP_Q12).tolist()

        out = [0] * self.rows
        gpr = self.groups_per_row
        cols = self.cols
        pw = self.packed_weights
        for r in range(self.rows):
            row_acc = 0
            for g in range(gpr):
                scale = self.scales_q12[r * gpr + g]
                if scale == 0:
                    continue
                c0 = g * 64
                c1 = min(c0 + 64, cols)
                base_off = (r * gpr + g) * 32
                tile_acc = 0
                for pair in range(32):
                    j0 = c0 + pair * 2
                    if j0 >= c1:
                        break
                    byte = pw[base_off + pair]
                    w0 = self._unpack_nibble(byte & 0x0F)
                    tile_acc += w0 * x_q12[j0]
                    j1 = j0 + 1
                    if j1 < c1:
                        w1 = self._unpack_nibble((byte >> 4) & 0x0F)
                        tile_acc += w1 * x_q12[j1]
                row_acc += tile_acc * scale
            out[r] = clamp((row_acc + (1 << 14)) >> 15, -ACT_CLAMP_Q12, ACT_CLAMP_Q12)
        return out

    def encode(self) -> bytes:
        header = struct.pack("<BII", MATRIX_DTYPE_INT4_GROUP64, self.rows, self.cols)
        scales_b = struct.pack(f"<{len(self.scales_q12)}h", *self.scales_q12)
        return header + scales_b + self.packed_weights

    @classmethod
    def decode_body(
        cls, buf: bytes, cursor: int, rows: int, cols: int
    ) -> Tuple["Group64Int4Matrix", int]:
        gpr = (cols + 63) // 64
        group_count = rows * gpr
        scale_bytes = group_count * 2
        packed_bytes = group_count * 32
        if cursor + scale_bytes + packed_bytes > len(buf):
            raise ValueError("truncated Group64Int4Matrix payload")
        scales = list(struct.unpack_from(f"<{group_count}h", buf, cursor))
        cursor += scale_bytes
        packed = buf[cursor : cursor + packed_bytes]
        cursor += packed_bytes
        return cls(rows, cols, scales, packed), cursor


Rnlm2Matrix = Union[PerRowInt8Matrix, Group64Int4Matrix]


def quantize_matrix(
    dtype_tag: int, rows: int, cols: int, values: Any
) -> Rnlm2Matrix:
    if dtype_tag == MATRIX_DTYPE_INT8_ROW:
        return PerRowInt8Matrix.quantize_from_floats(rows, cols, values)
    if dtype_tag == MATRIX_DTYPE_INT4_GROUP64:
        return Group64Int4Matrix.quantize_from_floats(rows, cols, values)
    raise ValueError(f"unsupported MatrixDtype tag {dtype_tag}")


def decode_matrix(
    buf: bytes, cursor: int, expected_rows: int, expected_cols: int
) -> Tuple[Rnlm2Matrix, int]:
    if cursor + 9 > len(buf):
        raise ValueError("truncated Rwkv7Matrix header")
    dtype_tag, rows, cols = struct.unpack_from("<BII", buf, cursor)
    cursor += 9
    if rows != expected_rows or cols != expected_cols:
        raise ValueError(
            f"matrix shape mismatch: expected {expected_rows}x{expected_cols}, got {rows}x{cols}"
        )
    if dtype_tag == MATRIX_DTYPE_INT8_ROW:
        return PerRowInt8Matrix.decode_body(buf, cursor, rows, cols)
    if dtype_tag == MATRIX_DTYPE_INT4_GROUP64:
        return Group64Int4Matrix.decode_body(buf, cursor, rows, cols)
    raise ValueError(f"unsupported RNLM2 MatrixDtype tag {dtype_tag}")


def _encode_i32_vec(vals: Sequence[int]) -> bytes:
    return struct.pack(f"<{len(vals)}i", *vals)


def _decode_i32_vec(buf: bytes, cursor: int, expected_len: int) -> Tuple[List[int], int]:
    nbytes = expected_len * 4
    if cursor + nbytes > len(buf):
        raise ValueError("truncated i32 vector in RNLM2")
    vals = list(struct.unpack_from(f"<{expected_len}i", buf, cursor))
    return vals, cursor + nbytes


# ---------------------------------------------------------------------------
# Chunk-Local Deterministic Token Cache Mixer (exact mirror of rwkv7.rs)
# ---------------------------------------------------------------------------

_TOKEN_CTX_BUCKETS = 16_384
_TOKEN_CTX_MASK = _TOKEN_CTX_BUCKETS - 1
_ORDER_WEIGHTS_Q12 = (2_400, 4_800, 7_600, 10_400)


class _TokenCtxBucket:
    __slots__ = ("tokens", "counts")

    def __init__(self) -> None:
        self.tokens = [0, 0, 0, 0]
        self.counts = [0, 0, 0, 0]

    def observe(self, tok: int) -> None:
        empty_slot = -1
        min_slot = 0
        min_count = 255
        for i in range(4):
            c = self.counts[i]
            if c > 0 and self.tokens[i] == tok:
                if c < 250:
                    self.counts[i] = c + 1
                else:
                    for j in range(4):
                        self.counts[j] = (self.counts[j] + 1) >> 1
                return
            if c == 0 and empty_slot < 0:
                empty_slot = i
            if c < min_count:
                min_count = c
                min_slot = i
        target = empty_slot if empty_slot >= 0 else min_slot
        self.tokens[target] = tok
        self.counts[target] = 1

    def accumulate_logits(
        self, weight_q12: int, mix_q10: int, out_logits_q12: List[int]
    ) -> None:
        total = self.counts[0] + self.counts[1] + self.counts[2] + self.counts[3]
        if total == 0:
            return
        denom = total + 1
        v_len = len(out_logits_q12)
        for i in range(4):
            c = self.counts[i]
            if c > 0:
                s = self.tokens[i]
                if s < v_len:
                    # Match Rust truncating signed division (positive denom == // for non-neg numerator)
                    base_boost = (weight_q12 * c) // denom
                    delta = (base_boost * mix_q10) >> 10
                    out_logits_q12[s] = clamp(
                        sat_add_i32(out_logits_q12[s], delta),
                        -ACT_CLAMP_Q12,
                        ACT_CLAMP_Q12,
                    )


class TokenCacheAdapter:
    """Exact mirror of Rust `TokenCacheAdapter` (FNV-1a order 1..=4)."""

    def __init__(self, max_order: int) -> None:
        self.max_order = min(max(int(max_order), 0), 4)
        self.history: List[int] = []
        self.tables: List[Dict[int, _TokenCtxBucket]] = [
            {} for _ in range(self.max_order)
        ]

    def reset(self) -> None:
        self.history.clear()
        for tbl in self.tables:
            tbl.clear()

    def _context_hash(self, order: int) -> int:
        n = len(self.history)
        h = (2_166_136_261 ^ ((order * 16_777_619) & 0xFFFFFFFF)) & 0xFFFFFFFF
        for tok in self.history[n - order : n]:
            lo = tok & 0xFF
            hi = (tok >> 8) & 0xFF
            h = ((h ^ lo) * 16_777_619) & 0xFFFFFFFF
            h = ((h ^ hi) * 16_777_619) & 0xFFFFFFFF
        return h & _TOKEN_CTX_MASK

    def apply_to_logits(self, mix_q10: int, logits_q12: List[int]) -> None:
        if self.max_order == 0 or mix_q10 == 0 or not self.history:
            return
        avail = min(len(self.history), self.max_order)
        for order in range(1, avail + 1):
            b = self._context_hash(order)
            bucket = self.tables[order - 1].get(b)
            if bucket is not None:
                bucket.accumulate_logits(
                    _ORDER_WEIGHTS_Q12[order - 1], mix_q10, logits_q12
                )

    def observe(self, tok: int) -> None:
        if self.max_order == 0 or tok == RWKV7_BOS_TOKEN:
            return
        avail = min(len(self.history), self.max_order)
        for order in range(1, avail + 1):
            b = self._context_hash(order)
            tbl = self.tables[order - 1]
            bucket = tbl.get(b)
            if bucket is None:
                bucket = _TokenCtxBucket()
                tbl[b] = bucket
            bucket.observe(tok)
        self.history.append(tok)


# ---------------------------------------------------------------------------
# RNLM2 Model Structs & Binary Codec
# ---------------------------------------------------------------------------


@dataclass
class Rnlm2Config:
    vocab_size: int
    n_layer: int
    n_embd: int
    n_head: int
    head_size: int
    d_ffn: int
    decay_lora: int
    iclr_lora: int
    val_lora: int
    gate_lora: int
    quant_mode: str = "q8"
    adaptive_ctx_order: int = 0
    adaptive_mix_q10: int = 0
    flags: int = 0

    def param_count(self) -> int:
        v = self.vocab_size
        c = self.n_embd
        f = self.d_ffn
        l_cnt = self.n_layer
        emb_and_head = (
            2 * v * c + 2 * c + (v if (self.flags & RNLM2_FLAG_HAS_HEAD_BIAS) else 0)
        )
        per_layer_1d = 18 * c
        per_layer_2d = (
            4 * c * c
            + 2 * f * c
            + 2 * self.decay_lora * c
            + 2 * self.iclr_lora * c
            + 2 * self.gate_lora * c
        )
        val_res_layers = max(l_cnt - 1, 0)
        val_res_total = val_res_layers * (c + 2 * self.val_lora * c)
        return emb_and_head + l_cnt * (per_layer_1d + per_layer_2d) + val_res_total

    def validate(self) -> None:
        if not (257 <= self.vocab_size <= MAX_RNLM2_VOCAB_SIZE):
            raise ValueError(f"invalid vocab_size {self.vocab_size}")
        if not (1 <= self.n_layer <= 64):
            raise ValueError(f"invalid n_layer {self.n_layer}")
        if not (1 <= self.n_embd <= 8192):
            raise ValueError(f"invalid n_embd {self.n_embd}")
        if self.n_head * self.head_size != self.n_embd:
            raise ValueError("n_head * head_size != n_embd")
        if self.quant_mode not in QUANT_MODE_TO_ID:
            raise ValueError(f"unsupported quant_mode '{self.quant_mode}'")
        if not (0 <= self.adaptive_ctx_order <= 4) or not (
            0 <= self.adaptive_mix_q10 <= 4_096
        ):
            raise ValueError("invalid adaptive cache parameters")


@dataclass
class Rnlm2ValueResidual:
    v0: List[int]
    v1: Rnlm2Matrix
    v2: Rnlm2Matrix


@dataclass
class Rnlm2Layer:
    ln1_w: List[int]
    ln1_b: List[int]
    x_r: List[int]
    x_w: List[int]
    x_k: List[int]
    x_v: List[int]
    x_a: List[int]
    x_g: List[int]
    w0: List[int]
    w1: Rnlm2Matrix
    w2: Rnlm2Matrix
    a0: List[int]
    a1: Rnlm2Matrix
    a2: Rnlm2Matrix
    value_residual: Optional[Rnlm2ValueResidual]
    g1: Rnlm2Matrix
    g2: Rnlm2Matrix
    k_k: List[int]
    k_a: List[int]
    r_k: List[int]
    receptance: Rnlm2Matrix
    key: Rnlm2Matrix
    value: Rnlm2Matrix
    output: Rnlm2Matrix
    ln_x_w: List[int]
    ln_x_b: List[int]
    ln2_w: List[int]
    ln2_b: List[int]
    ffn_x_k: List[int]
    ffn_key: Rnlm2Matrix
    ffn_value: Rnlm2Matrix


@dataclass
class Rnlm2Model:
    config: Rnlm2Config
    tokenizer: RwkvWorldTokenizer
    emb_w: Rnlm2Matrix
    layers: List[Rnlm2Layer]
    ln_out_w: List[int]
    ln_out_b: List[int]
    head_w: Rnlm2Matrix
    head_b: Optional[List[int]] = None

    def encode_bytes(self) -> bytes:
        self.config.validate()
        vocab_zstd = self.tokenizer.encode_vocab_zstd(level=9)
        header = struct.pack(
            RNLM_HEADER_FMT,
            RNLM_MAGIC,
            RNLM_VERSION_2,
            RNLM_ARCH_RWKV7_X070_V1,
            self.config.vocab_size,
            self.config.n_layer,
            self.config.n_embd,
            self.config.n_head,
            self.config.head_size,
            self.config.d_ffn,
            self.config.decay_lora,
            self.config.iclr_lora,
            self.config.val_lora,
            self.config.gate_lora,
            QUANT_MODE_TO_ID[self.config.quant_mode],
            self.config.adaptive_ctx_order,
            self.config.adaptive_mix_q10,
            self.config.flags,
            len(vocab_zstd),
            self.config.param_count(),
        )
        parts: List[bytes] = [header, vocab_zstd, self.emb_w.encode()]
        for l_idx, layer in enumerate(self.layers):
            parts.append(_encode_i32_vec(layer.ln1_w))
            parts.append(_encode_i32_vec(layer.ln1_b))
            parts.append(_encode_i32_vec(layer.x_r))
            parts.append(_encode_i32_vec(layer.x_w))
            parts.append(_encode_i32_vec(layer.x_k))
            parts.append(_encode_i32_vec(layer.x_v))
            parts.append(_encode_i32_vec(layer.x_a))
            parts.append(_encode_i32_vec(layer.x_g))
            parts.append(_encode_i32_vec(layer.w0))
            parts.append(layer.w1.encode())
            parts.append(layer.w2.encode())
            parts.append(_encode_i32_vec(layer.a0))
            parts.append(layer.a1.encode())
            parts.append(layer.a2.encode())
            if l_idx > 0:
                assert layer.value_residual is not None
                parts.append(_encode_i32_vec(layer.value_residual.v0))
                parts.append(layer.value_residual.v1.encode())
                parts.append(layer.value_residual.v2.encode())
            parts.append(layer.g1.encode())
            parts.append(layer.g2.encode())
            parts.append(_encode_i32_vec(layer.k_k))
            parts.append(_encode_i32_vec(layer.k_a))
            parts.append(_encode_i32_vec(layer.r_k))
            parts.append(layer.receptance.encode())
            parts.append(layer.key.encode())
            parts.append(layer.value.encode())
            parts.append(layer.output.encode())
            parts.append(_encode_i32_vec(layer.ln_x_w))
            parts.append(_encode_i32_vec(layer.ln_x_b))
            parts.append(_encode_i32_vec(layer.ln2_w))
            parts.append(_encode_i32_vec(layer.ln2_b))
            parts.append(_encode_i32_vec(layer.ffn_x_k))
            parts.append(layer.ffn_key.encode())
            parts.append(layer.ffn_value.encode())
        parts.append(_encode_i32_vec(self.ln_out_w))
        parts.append(_encode_i32_vec(self.ln_out_b))
        parts.append(self.head_w.encode())
        if self.head_b is not None:
            parts.append(_encode_i32_vec(self.head_b))
        return b"".join(parts)

    @classmethod
    def from_bytes(cls, data: bytes) -> "Rnlm2Model":
        if len(data) < RNLM_HEADER_LEN:
            raise ValueError(f"RNLM2 buffer too small ({len(data)} < {RNLM_HEADER_LEN})")
        (
            magic,
            version,
            arch,
            vocab_size,
            n_layer,
            n_embd,
            n_head,
            head_size,
            d_ffn,
            decay_lora,
            iclr_lora,
            val_lora,
            gate_lora,
            quant_id,
            adaptive_ctx_order,
            adaptive_mix_q10,
            flags,
            vocab_compressed_len,
            _param_count,
        ) = struct.unpack_from(RNLM_HEADER_FMT, data, 0)
        if magic != RNLM_MAGIC:
            raise ValueError("missing RNLM magic")
        if version != RNLM_VERSION_2:
            raise ValueError(f"expected RNLM version {RNLM_VERSION_2}, got {version}")
        if arch != RNLM_ARCH_RWKV7_X070_V1:
            raise ValueError(f"unsupported RNLM2 arch id {arch}")
        if quant_id not in QUANT_ID_TO_MODE:
            raise ValueError(f"unsupported RNLM2 quant_mode {quant_id}")

        cfg = Rnlm2Config(
            vocab_size=vocab_size,
            n_layer=n_layer,
            n_embd=n_embd,
            n_head=n_head,
            head_size=head_size,
            d_ffn=d_ffn,
            decay_lora=decay_lora,
            iclr_lora=iclr_lora,
            val_lora=val_lora,
            gate_lora=gate_lora,
            quant_mode=QUANT_ID_TO_MODE[quant_id],
            adaptive_ctx_order=adaptive_ctx_order,
            adaptive_mix_q10=adaptive_mix_q10,
            flags=flags,
        )
        cfg.validate()

        cursor = RNLM_HEADER_LEN
        if cursor + vocab_compressed_len > len(data):
            raise ValueError("truncated RNLM2 embedded vocab section")
        tokenizer = RwkvWorldTokenizer.decode_vocab_zstd(
            data[cursor : cursor + vocab_compressed_len], vocab_size
        )
        cursor += vocab_compressed_len

        v, c, f = vocab_size, n_embd, d_ffn
        emb_w, cursor = decode_matrix(data, cursor, v, c)
        layers: List[Rnlm2Layer] = []
        for l_idx in range(n_layer):
            ln1_w, cursor = _decode_i32_vec(data, cursor, c)
            ln1_b, cursor = _decode_i32_vec(data, cursor, c)
            x_r, cursor = _decode_i32_vec(data, cursor, c)
            x_w, cursor = _decode_i32_vec(data, cursor, c)
            x_k, cursor = _decode_i32_vec(data, cursor, c)
            x_v, cursor = _decode_i32_vec(data, cursor, c)
            x_a, cursor = _decode_i32_vec(data, cursor, c)
            x_g, cursor = _decode_i32_vec(data, cursor, c)
            w0, cursor = _decode_i32_vec(data, cursor, c)
            w1, cursor = decode_matrix(data, cursor, decay_lora, c)
            w2, cursor = decode_matrix(data, cursor, c, decay_lora)
            a0, cursor = _decode_i32_vec(data, cursor, c)
            a1, cursor = decode_matrix(data, cursor, iclr_lora, c)
            a2, cursor = decode_matrix(data, cursor, c, iclr_lora)
            vr: Optional[Rnlm2ValueResidual] = None
            if l_idx > 0:
                v0, cursor = _decode_i32_vec(data, cursor, c)
                v1, cursor = decode_matrix(data, cursor, val_lora, c)
                v2, cursor = decode_matrix(data, cursor, c, val_lora)
                vr = Rnlm2ValueResidual(v0=v0, v1=v1, v2=v2)
            g1, cursor = decode_matrix(data, cursor, gate_lora, c)
            g2, cursor = decode_matrix(data, cursor, c, gate_lora)
            k_k, cursor = _decode_i32_vec(data, cursor, c)
            k_a, cursor = _decode_i32_vec(data, cursor, c)
            r_k, cursor = _decode_i32_vec(data, cursor, c)
            receptance, cursor = decode_matrix(data, cursor, c, c)
            key, cursor = decode_matrix(data, cursor, c, c)
            value, cursor = decode_matrix(data, cursor, c, c)
            output, cursor = decode_matrix(data, cursor, c, c)
            ln_x_w, cursor = _decode_i32_vec(data, cursor, c)
            ln_x_b, cursor = _decode_i32_vec(data, cursor, c)
            ln2_w, cursor = _decode_i32_vec(data, cursor, c)
            ln2_b, cursor = _decode_i32_vec(data, cursor, c)
            ffn_x_k, cursor = _decode_i32_vec(data, cursor, c)
            ffn_key, cursor = decode_matrix(data, cursor, f, c)
            ffn_value, cursor = decode_matrix(data, cursor, c, f)
            layers.append(
                Rnlm2Layer(
                    ln1_w=ln1_w,
                    ln1_b=ln1_b,
                    x_r=x_r,
                    x_w=x_w,
                    x_k=x_k,
                    x_v=x_v,
                    x_a=x_a,
                    x_g=x_g,
                    w0=w0,
                    w1=w1,
                    w2=w2,
                    a0=a0,
                    a1=a1,
                    a2=a2,
                    value_residual=vr,
                    g1=g1,
                    g2=g2,
                    k_k=k_k,
                    k_a=k_a,
                    r_k=r_k,
                    receptance=receptance,
                    key=key,
                    value=value,
                    output=output,
                    ln_x_w=ln_x_w,
                    ln_x_b=ln_x_b,
                    ln2_w=ln2_w,
                    ln2_b=ln2_b,
                    ffn_x_k=ffn_x_k,
                    ffn_key=ffn_key,
                    ffn_value=ffn_value,
                )
            )
        ln_out_w, cursor = _decode_i32_vec(data, cursor, c)
        ln_out_b, cursor = _decode_i32_vec(data, cursor, c)
        head_w, cursor = decode_matrix(data, cursor, v, c)
        head_b: Optional[List[int]] = None
        if flags & RNLM2_FLAG_HAS_HEAD_BIAS:
            head_b, cursor = _decode_i32_vec(data, cursor, v)
        if cursor != len(data):
            raise ValueError(
                f"trailing {len(data) - cursor} unexpected bytes in RNLM2 file"
            )
        return cls(
            config=cfg,
            tokenizer=tokenizer,
            emb_w=emb_w,
            layers=layers,
            ln_out_w=ln_out_w,
            ln_out_b=ln_out_b,
            head_w=head_w,
            head_b=head_b,
        )


# ---------------------------------------------------------------------------
# Bit-Exact Single-Stream RWKV-7 x070 Forward Pass
# ---------------------------------------------------------------------------


def _shift_vec(
    xx: Sequence[int], prev: List[int], mix: Sequence[int]
) -> List[int]:
    c = len(xx)
    out = [0] * c
    for i in range(c):
        cur = xx[i]
        dx = prev[i] - cur
        out[i] = clamp(cur + ((dx * mix[i] + 2_048) >> 12), -ACT_CLAMP_Q12, ACT_CLAMP_Q12)
    return out


class Rnlm2State:
    """Bit-exact recurrent state mirroring Rust `Rwkv7State`."""

    def __init__(self, cfg: Rnlm2Config) -> None:
        c = cfg.n_embd
        l_cnt = cfg.n_layer
        kv_len = cfg.n_head * cfg.head_size * cfg.head_size
        self.prev_att_x: List[List[int]] = [[0] * c for _ in range(l_cnt)]
        self.prev_ffn_x: List[List[int]] = [[0] * c for _ in range(l_cnt)]
        self.att_kv: List[List[int]] = [[0] * kv_len for _ in range(l_cnt)]
        self.logits_q12: List[int] = [0] * cfg.vocab_size
        self.cache = TokenCacheAdapter(
            cfg.adaptive_ctx_order if cfg.adaptive_mix_q10 > 0 else 0
        )

    def step_token(self, model: Rnlm2Model, token_id: int) -> None:
        cfg = model.config
        c = cfg.n_embd
        h_count = cfg.n_head
        n = cfg.head_size

        x = model.emb_w.row_q12(token_id)
        v_first = [0] * c

        for l_idx, layer in enumerate(model.layers):
            xx = layer_norm_q12(x, layer.ln1_w, layer.ln1_b, EPS_LN_Q24)
            prev_att = self.prev_att_x[l_idx]
            xr = _shift_vec(xx, prev_att, layer.x_r)
            xw = _shift_vec(xx, prev_att, layer.x_w)
            xk = _shift_vec(xx, prev_att, layer.x_k)
            xv = _shift_vec(xx, prev_att, layer.x_v)
            xa = _shift_vec(xx, prev_att, layer.x_a)
            xg = _shift_vec(xx, prev_att, layer.x_g)
            self.prev_att_x[l_idx] = list(xx)

            r = layer.receptance.matvec_q12(xr)
            k = layer.key.matvec_q12(xk)
            v = layer.value.matvec_q12(xv)

            w_mid = [int_tanh_q12(val) for val in layer.w1.matvec_q12(xw)]
            w_z = layer.w2.matvec_q12(w_mid)
            w_q15 = [
                int_rwkv7_decay_q15(sat_add_i32(w_z[i], layer.w0[i])) for i in range(c)
            ]

            a_mid = layer.a1.matvec_q12(xa)
            a_z = layer.a2.matvec_q12(a_mid)
            a_q15 = [
                int_sigmoid_q15(sat_add_i32(a_z[i], layer.a0[i])) for i in range(c)
            ]

            if l_idx == 0:
                v_first = list(v)
            elif layer.value_residual is not None:
                vr = layer.value_residual
                v_mid = vr.v1.matvec_q12(xv)
                v_z = vr.v2.matvec_q12(v_mid)
                for i in range(c):
                    gate_q15 = int_sigmoid_q15(sat_add_i32(v_z[i], vr.v0[i]))
                    diff = v_first[i] - v[i]
                    v[i] = clamp(
                        v[i] + ((diff * gate_q15 + 16_384) >> 15),
                        -ACT_CLAMP_Q12,
                        ACT_CLAMP_Q12,
                    )

            g_mid = [(int_sigmoid_q15(val) + 4) >> 3 for val in layer.g1.matvec_q12(xg)]
            g = layer.g2.matvec_q12(g_mid)

            # Key normalization & ICLR scaling
            kk_raw = [
                clamp((k[i] * layer.k_k[i] + 2_048) >> 12, -ACT_CLAMP_Q12, ACT_CLAMP_Q12)
                for i in range(c)
            ]
            kk_q15 = l2_norm_per_head_q15(kk_raw, h_count, n)
            for i in range(c):
                a_minus_1_q15 = a_q15[i] - Q15_SCALE
                delta_q12 = (a_minus_1_q15 * layer.k_a[i] + 16_384) >> 15
                scale_q12 = Q12_SCALE + delta_q12
                k[i] = clamp(
                    (k[i] * scale_q12 + 2_048) >> 12, -ACT_CLAMP_Q12, ACT_CLAMP_Q12
                )

            # O(N^2) left-associated delta-rule WKV state update & readout
            state = self.att_kv[l_idx]
            y_raw = [0] * c
            for h in range(h_count):
                off = h * n
                kv_off = h * n * n
                r_h = r[off : off + n]
                k_h = k[off : off + n]
                v_h = v[off : off + n]
                w_h = w_q15[off : off + n]
                a_h = a_q15[off : off + n]
                kk_h = kk_q15[off : off + n]
                kk_a = [(kk_h[j] * a_h[j] + 16_384) >> 15 for j in range(n)]

                for i in range(n):
                    row_off = kv_off + i * n
                    sa_q30 = 0
                    for j in range(n):
                        sa_q30 += state[row_off + j] * kk_h[j]
                    sa_i = (sa_q30 + 16_384) >> 15

                    v_i = v_h[i]
                    y_q27 = 0
                    for j in range(n):
                        next_q30 = (
                            state[row_off + j] * w_h[j]
                            - sa_i * kk_a[j]
                            + ((v_i * k_h[j]) << 6)
                        )
                        next_s = clamp(
                            (next_q30 + 16_384) >> 15,
                            -STATE_CLAMP_Q15,
                            STATE_CLAMP_Q15,
                        )
                        state[row_off + j] = next_s
                        y_q27 += next_s * r_h[j]
                    y_raw[off + i] = clamp(
                        (y_q27 + 16_384) >> 15, -ACT_CLAMP_Q12, ACT_CLAMP_Q12
                    )

            y_gated = group_norm_q12(
                y_raw, h_count, layer.ln_x_w, layer.ln_x_b, EPS_GN_Q24
            )
            for h in range(h_count):
                off = h * n
                dot_q24 = 0
                for j in range(n):
                    rk_q12 = (r[off + j] * k[off + j] + 2_048) >> 12
                    dot_q24 += rk_q12 * layer.r_k[off + j]
                dot_q12 = clamp((dot_q24 + 2_048) >> 12, -ACT_CLAMP_Q12, ACT_CLAMP_Q12)
                for j in range(n):
                    idx = off + j
                    bonus = (dot_q12 * v[idx] + 2_048) >> 12
                    with_bonus = clamp(y_gated[idx] + bonus, -ACT_CLAMP_Q12, ACT_CLAMP_Q12)
                    y_gated[idx] = clamp(
                        (with_bonus * g[idx] + 2_048) >> 12,
                        -ACT_CLAMP_Q12,
                        ACT_CLAMP_Q12,
                    )

            o = layer.output.matvec_q12(y_gated)
            for i in range(c):
                x[i] = clamp(sat_add_i32(x[i], o[i]), -ACT_CLAMP_Q12, ACT_CLAMP_Q12)

            # Channel-Mixing (LayerNorm + token shift + Squared-ReLU FFN)
            xx2 = layer_norm_q12(x, layer.ln2_w, layer.ln2_b, EPS_LN_Q24)
            xk2 = _shift_vec(xx2, self.prev_ffn_x[l_idx], layer.ffn_x_k)
            self.prev_ffn_x[l_idx] = list(xx2)

            ffn_k = layer.ffn_key.matvec_q12(xk2)
            for i in range(len(ffn_k)):
                val = ffn_k[i]
                if val > 0:
                    cv = min(val, 46_340)
                    ffn_k[i] = min(((cv * cv) + 2_048) >> 12, ACT_CLAMP_Q12)
                else:
                    ffn_k[i] = 0
            o2 = layer.ffn_value.matvec_q12(ffn_k)
            for i in range(c):
                x[i] = clamp(sat_add_i32(x[i], o2[i]), -ACT_CLAMP_Q12, ACT_CLAMP_Q12)

        xx_out = layer_norm_q12(x, model.ln_out_w, model.ln_out_b, EPS_LN_Q24)
        logits = model.head_w.matvec_q12(xx_out)
        if model.head_b is not None:
            hb = model.head_b
            for i in range(len(logits)):
                logits[i] = clamp(
                    sat_add_i32(logits[i], hb[i]), -ACT_CLAMP_Q12, ACT_CLAMP_Q12
                )
        self.logits_q12 = logits
        self.cache.observe(token_id)

    def predict_cdf_24bit(self, model: Rnlm2Model) -> List[int]:
        if model.config.adaptive_mix_q10 > 0:
            combined = list(self.logits_q12)
            self.cache.apply_to_logits(model.config.adaptive_mix_q10, combined)
            return logits_to_cdf_24bit(combined)
        return logits_to_cdf_24bit(self.logits_q12)


def forward_int_exact(model: Rnlm2Model, tokens: Sequence[int]) -> Dict[str, Any]:
    """Run exact integer RWKV-7 forward pass matching `rnlm-verify --tokens` byte-for-byte."""
    seq = [RWKV7_BOS_TOKEN] if not tokens else list(tokens)
    state = Rnlm2State(model.config)
    combined_logits_h = hashlib.sha256()
    combined_cdf_h = hashlib.sha256()
    steps: List[Dict[str, Any]] = []

    for step_idx, tok in enumerate(seq):
        state.step_token(model, tok)
        logits = state.logits_q12
        logits_raw = struct.pack(f"<{len(logits)}i", *logits)
        step_logits_sha = hashlib.sha256(logits_raw).hexdigest()
        combined_logits_h.update(logits_raw)

        argmax = 0
        top_logit = logits[0]
        min_logit = logits[0]
        for idx in range(1, len(logits)):
            lv = logits[idx]
            if lv > top_logit:
                top_logit = lv
                argmax = idx
            if lv < min_logit:
                min_logit = lv

        cdf = state.predict_cdf_24bit(model)
        cdf_raw = struct.pack(f"<{len(cdf)}I", *cdf)
        step_cdf_sha = hashlib.sha256(cdf_raw).hexdigest()
        combined_cdf_h.update(cdf_raw)

        steps.append(
            {
                "step": step_idx,
                "input_token": tok,
                "argmax": argmax,
                "top_logit_q12": top_logit,
                "min_logit_q12": min_logit,
                "logits_sha256": step_logits_sha,
                "cdf_sha256": step_cdf_sha,
                "logits_q12_head16": logits[: min(16, len(logits))],
            }
        )

    return {
        "token_count": len(seq),
        "all_logits_sha256": combined_logits_h.hexdigest(),
        "all_cdf_sha256": combined_cdf_h.hexdigest(),
        "steps": steps,
    }


def matrix_dtype_for_layer(quant_mode: str, is_large: bool) -> int:
    """Resolve `MatrixDtype` tag matching `rwkv7.rs` `Rwkv7QuantMode`."""
    if quant_mode == "q8":
        return MATRIX_DTYPE_INT8_ROW
    if quant_mode == "q4_mixed":
        return MATRIX_DTYPE_INT4_GROUP64 if is_large else MATRIX_DTYPE_INT8_ROW
    if quant_mode == "q4_all":
        return MATRIX_DTYPE_INT4_GROUP64
    raise ValueError(f"unsupported quant_mode '{quant_mode}'")
