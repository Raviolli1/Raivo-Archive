"""Self-contained RWKV World 65k byte-trie tokenizer matching `crates/neural-codec/src/tokenizer.rs`.

Guarantees:
- Token 0 is reserved for BOS/special (`b""`) and never emitted by `encode_bytes`.
- Every byte `0x00..=0xFF` has an explicit length-1 fallback token (`id > 0`).
  For canonical `rwkv_vocab_v20230424.txt` (65,529 entries covering `0x01..=0xFF`),
  `b"\\x00"` is deterministically assigned to the first empty slot >= 1 (`65530`),
  leaving pretrained token IDs `1..=65529` completely untouched.
- Exact greedy longest-match bijection on arbitrary binary buffers (including `.rbk` CBOR,
  NUL bytes, and invalid UTF-8).
- Zero hard dependency on `zstandard` wheel: falls back to `ctypes` `libzstd` or `zstd` CLI.
"""

from __future__ import annotations

import argparse
import ast
import ctypes
import ctypes.util
import hashlib
import os
import shutil
import struct
import subprocess
import sys
import urllib.request
from pathlib import Path
from typing import Dict, List, Optional, Sequence, Tuple

RWKV7_BOS_TOKEN = 0
MAX_RNLM2_VOCAB_SIZE = 65_536
MAX_TOKEN_BYTE_LEN = 512
MAX_VOCAB_RAW_BYTES = 16 * 1024 * 1024

RWKV_VOCAB_URLS: Tuple[str, ...] = (
    "https://raw.githubusercontent.com/BlinkDL/ChatRWKV/main/tokenizer/rwkv_vocab_v20230424.txt",
    "https://raw.githubusercontent.com/BlinkDL/RWKV-LM/main/RWKV-v5/tokenizer/rwkv_vocab_v20230424.txt",
)

# ---------------------------------------------------------------------------
# Zstd Compression / Decompression (wheel -> ctypes libzstd -> CLI fallback)
# ---------------------------------------------------------------------------

_LIBZSTD: Optional[ctypes.CDLL] = None
_LIBZSTD_PROBED = False


def _load_libzstd() -> Optional[ctypes.CDLL]:
    global _LIBZSTD, _LIBZSTD_PROBED
    if _LIBZSTD_PROBED:
        return _LIBZSTD
    _LIBZSTD_PROBED = True

    candidates: List[str] = []
    found = ctypes.util.find_library("zstd")
    if found:
        candidates.append(found)
    candidates.extend(
        [
            "libzstd.so.1",
            "libzstd.so",
            "libzstd.dylib",
            "libzstd.dll",
            "zstd.dll",
        ]
    )

    for name in candidates:
        try:
            lib = ctypes.CDLL(name)
            lib.ZSTD_compressBound.argtypes = [ctypes.c_size_t]
            lib.ZSTD_compressBound.restype = ctypes.c_size_t
            lib.ZSTD_compress.argtypes = [
                ctypes.c_void_p,
                ctypes.c_size_t,
                ctypes.c_void_p,
                ctypes.c_size_t,
                ctypes.c_int,
            ]
            lib.ZSTD_compress.restype = ctypes.c_size_t
            lib.ZSTD_decompress.argtypes = [
                ctypes.c_void_p,
                ctypes.c_size_t,
                ctypes.c_void_p,
                ctypes.c_size_t,
            ]
            lib.ZSTD_decompress.restype = ctypes.c_size_t
            lib.ZSTD_getFrameContentSize.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
            lib.ZSTD_getFrameContentSize.restype = ctypes.c_ulonglong
            lib.ZSTD_isError.argtypes = [ctypes.c_size_t]
            lib.ZSTD_isError.restype = ctypes.c_uint
            lib.ZSTD_getErrorName.argtypes = [ctypes.c_size_t]
            lib.ZSTD_getErrorName.restype = ctypes.c_char_p
            _LIBZSTD = lib
            return lib
        except OSError:
            continue
    return None


def zstd_compress(data: bytes, level: int = 9) -> bytes:
    """Compress raw bytes with zstd using `zstandard`, `ctypes libzstd`, or `zstd` CLI."""
    lvl = max(1, min(19, int(level)))
    try:
        import zstandard  # type: ignore

        return zstandard.ZstdCompressor(level=lvl).compress(data)
    except ImportError:
        pass

    lib = _load_libzstd()
    if lib is not None:
        bound = int(lib.ZSTD_compressBound(len(data)))
        dst = ctypes.create_string_buffer(bound)
        src = ctypes.create_string_buffer(data, len(data)) if data else None
        res = int(lib.ZSTD_compress(dst, bound, src, len(data), lvl))
        if lib.ZSTD_isError(res):
            msg = lib.ZSTD_getErrorName(res)
            raise RuntimeError(f"libzstd ZSTD_compress failed: {msg!r}")
        return dst.raw[:res]

    zstd_bin = shutil.which("zstd")
    if zstd_bin:
        proc = subprocess.run(
            [zstd_bin, f"-{lvl}", "-q", "-c"],
            input=data,
            capture_output=True,
            check=True,
        )
        return proc.stdout

    raise RuntimeError(
        "No zstd backend found. Install 'zstandard' (pip install zstandard) or libzstd."
    )


def zstd_decompress(data: bytes, max_size: int = MAX_VOCAB_RAW_BYTES) -> bytes:
    """Decompress zstd bytes with an upper output cap."""
    try:
        import zstandard  # type: ignore

        return zstandard.ZstdDecompressor().decompress(data, max_output_size=max_size)
    except ImportError:
        pass

    lib = _load_libzstd()
    if lib is not None:
        src = ctypes.create_string_buffer(data, len(data))
        content_size = int(lib.ZSTD_getFrameContentSize(src, len(data)))
        # ZSTD_CONTENTSIZE_UNKNOWN = -1 (2^64-1), ZSTD_CONTENTSIZE_ERROR = -2 (2^64-2)
        if content_size == (1 << 64) - 2:
            raise ValueError("invalid zstd frame header")
        if content_size == (1 << 64) - 1:
            cap = max_size
        else:
            if content_size > max_size:
                raise ValueError(
                    f"zstd frame declares {content_size} bytes > max_size {max_size}"
                )
            cap = content_size
        dst = ctypes.create_string_buffer(max(cap, 1))
        res = int(lib.ZSTD_decompress(dst, cap, src, len(data)))
        if lib.ZSTD_isError(res):
            msg = lib.ZSTD_getErrorName(res)
            raise ValueError(f"libzstd ZSTD_decompress failed: {msg!r}")
        return dst.raw[:res]

    zstd_bin = shutil.which("zstd")
    if zstd_bin:
        proc = subprocess.run(
            [zstd_bin, "-d", "-q", "-c"],
            input=data,
            capture_output=True,
            check=True,
        )
        if len(proc.stdout) > max_size:
            raise ValueError(
                f"decompressed size {len(proc.stdout)} exceeds max_size {max_size}"
            )
        return proc.stdout

    raise RuntimeError(
        "No zstd backend found. Install 'zstandard' (pip install zstandard) or libzstd."
    )


# ---------------------------------------------------------------------------
# Canonical RWKV World Vocabulary Download & Parser
# ---------------------------------------------------------------------------


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def parse_rwkv_vocab_txt(
    path: Path, vocab_size: int = MAX_RNLM2_VOCAB_SIZE
) -> List[bytes]:
    """Parse BlinkDL `rwkv_vocab_v20230424.txt` into a `0..vocab_size` token table.

    Leaves slot `0` as `b""` (BOS) and deterministically inserts any missing single-byte
    fallback (notably `0x00` -> slot `65530` for the canonical 65,529-line file).
    """
    if not (257 <= vocab_size <= MAX_RNLM2_VOCAB_SIZE):
        raise ValueError(
            f"vocab_size must be in 257..={MAX_RNLM2_VOCAB_SIZE}, got {vocab_size}"
        )

    table: List[bytes] = [b""] * vocab_size
    seen_active: Dict[bytes, int] = {}

    with path.open("r", encoding="utf-8") as f:
        for line_no, raw_line in enumerate(f, start=1):
            line = raw_line.rstrip("\r\n")
            if not line:
                continue
            first_space = line.index(" ")
            last_space = line.rindex(" ")
            idx = int(line[:first_space])
            if idx <= 0 or idx >= vocab_size:
                raise ValueError(
                    f"{path}:{line_no}: token idx {idx} out of range 1..{vocab_size - 1}"
                )
            literal_str = line[first_space + 1 : last_space]
            declared_len = int(line[last_space + 1 :])
            val = ast.literal_eval(literal_str)
            if isinstance(val, str):
                tok_bytes = val.encode("utf-8")
            elif isinstance(val, (bytes, bytearray)):
                tok_bytes = bytes(val)
            else:
                raise ValueError(
                    f"{path}:{line_no}: unexpected token literal type {type(val).__name__}"
                )
            if len(tok_bytes) != declared_len:
                raise ValueError(
                    f"{path}:{line_no}: declared len {declared_len} != actual {len(tok_bytes)}"
                )
            if table[idx]:
                raise ValueError(f"{path}:{line_no}: duplicate token id {idx}")
            if tok_bytes in seen_active:
                raise ValueError(
                    f"{path}:{line_no}: duplicate token bytes for ids {seen_active[tok_bytes]} and {idx}"
                )
            table[idx] = tok_bytes
            seen_active[tok_bytes] = idx

    # Deterministically assign any missing single-byte fallback (0x00 -> slot 65530 in standard vocab).
    present_single = {b[0] for b in table[1:] if len(b) == 1}
    next_empty = 1
    for byte_val in range(256):
        if byte_val in present_single:
            continue
        while next_empty < vocab_size and table[next_empty]:
            next_empty += 1
        if next_empty >= vocab_size:
            raise ValueError(
                f"no empty slot left in vocab_size={vocab_size} for fallback byte 0x{byte_val:02x}"
            )
        b = bytes([byte_val])
        table[next_empty] = b
        seen_active[b] = next_empty
        present_single.add(byte_val)
        next_empty += 1

    return table


def download_rwkv_vocab(
    dest_path: Path, expected_sha256: Optional[str] = None
) -> Path:
    """Download and structurally verify canonical `rwkv_vocab_v20230424.txt`."""
    dest_path = Path(dest_path)
    if dest_path.is_file():
        if expected_sha256:
            actual = sha256_file(dest_path)
            if actual.lower() != expected_sha256.lower():
                raise ValueError(
                    f"existing vocab SHA-256 mismatch: expected {expected_sha256}, got {actual}"
                )
        parse_rwkv_vocab_txt(dest_path)
        return dest_path

    dest_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = dest_path.with_suffix(dest_path.suffix + ".tmp")
    last_err: Optional[Exception] = None
    for url in RWKV_VOCAB_URLS:
        try:
            req = urllib.request.Request(
                url, headers={"User-Agent": "raivo-train-neural-codec/0.1"}
            )
            with urllib.request.urlopen(req, timeout=60) as resp:
                data = resp.read()
            tmp_path.write_bytes(data)
            if expected_sha256:
                actual = sha256_file(tmp_path)
                if actual.lower() != expected_sha256.lower():
                    tmp_path.unlink(missing_ok=True)
                    raise ValueError(
                        f"downloaded vocab SHA-256 mismatch from {url}: expected {expected_sha256}, got {actual}"
                    )
            # Validate structure before committing file.
            parse_rwkv_vocab_txt(tmp_path)
            os.replace(tmp_path, dest_path)
            return dest_path
        except Exception as err:  # noqa: BLE001
            tmp_path.unlink(missing_ok=True)
            last_err = err
    raise RuntimeError(
        f"Failed downloading rwkv_vocab_v20230424.txt from all mirrors: {last_err}"
    )


# ---------------------------------------------------------------------------
# Pure-Python Byte-Trie Tokenizer (matches Rust `RwkvWorldTokenizer`)
# ---------------------------------------------------------------------------


class _TrieNode:
    __slots__ = ("children", "token_id")

    def __init__(self) -> None:
        self.children: Dict[int, _TrieNode] = {}
        self.token_id: int = 0


class RwkvWorldTokenizer:
    """Linear-time greedy longest-match byte-trie tokenizer matching Rust `RwkvWorldTokenizer`."""

    def __init__(self, tokens: List[bytes]) -> None:
        vocab_size = len(tokens)
        if not (257 <= vocab_size <= MAX_RNLM2_VOCAB_SIZE):
            raise ValueError(
                f"vocab_size must be in 257..={MAX_RNLM2_VOCAB_SIZE}, got {vocab_size}"
            )
        if tokens[0] != b"":
            raise ValueError("token 0 (BOS) must have empty byte representation")

        root = _TrieNode()
        seen_single = [False] * 256
        for tid, b in enumerate(tokens):
            if len(b) > MAX_TOKEN_BYTE_LEN:
                raise ValueError(
                    f"token {tid} length {len(b)} exceeds max {MAX_TOKEN_BYTE_LEN}"
                )
            if tid == 0 or not b:
                continue
            if len(b) == 1:
                seen_single[b[0]] = True
            cur = root
            for byte_val in b:
                nxt = cur.children.get(byte_val)
                if nxt is None:
                    nxt = _TrieNode()
                    cur.children[byte_val] = nxt
                cur = nxt
            if cur.token_id != 0:
                raise ValueError(
                    f"duplicate byte sequence for tokens {cur.token_id} and {tid}"
                )
            cur.token_id = tid

        for byte_val, present in enumerate(seen_single):
            if not present:
                raise ValueError(
                    f"vocabulary missing single-byte fallback token for byte 0x{byte_val:02x}"
                )

        self.tokens: List[bytes] = tokens
        self.vocab_size: int = vocab_size
        self._root = root
        self._root_children: List[Optional[_TrieNode]] = [
            root.children.get(b) for b in range(256)
        ]

    @classmethod
    def from_vocab_txt(
        cls, path: Path, vocab_size: int = MAX_RNLM2_VOCAB_SIZE
    ) -> "RwkvWorldTokenizer":
        return cls(parse_rwkv_vocab_txt(Path(path), vocab_size=vocab_size))

    @classmethod
    def byte_level_with_extras(
        cls, extra_tokens: Sequence[bytes] = ()
    ) -> "RwkvWorldTokenizer":
        """Exact counterpart of Rust `RwkvWorldTokenizer::byte_level_with_extras`."""
        table: List[bytes] = [b""]
        for b in range(1, 256):
            table.append(bytes([b]))
        table.append(b"\x00")  # id 256
        existing = set(table[1:])
        for tok in extra_tokens:
            tb = bytes(tok)
            if len(tb) >= 2 and tb not in existing:
                table.append(tb)
                existing.add(tb)
        return cls(table)

    def token_bytes(self, token_id: int) -> bytes:
        if token_id < 0 or token_id >= self.vocab_size:
            raise ValueError(
                f"token ID {token_id} out of range for vocab_size {self.vocab_size}"
            )
        return self.tokens[token_id]

    def encode_bytes(self, data: bytes) -> List[int]:
        """Greedy longest-match encoding matching Rust `RwkvWorldTokenizer::encode_bytes`."""
        if not data:
            return []
        out: List[int] = []
        root_children = self._root_children
        n = len(data)
        i = 0
        while i < n:
            node = root_children[data[i]]
            assert node is not None, "every byte 0..=255 must exist in trie root"
            best_tok = node.token_id
            best_end = i + 1
            j = i + 1
            while j < n:
                nxt = node.children.get(data[j])
                if nxt is None:
                    break
                node = nxt
                j += 1
                if node.token_id != 0:
                    best_tok = node.token_id
                    best_end = j
            out.append(best_tok)
            i = best_end
        return out

    def decode_tokens(self, token_ids: Sequence[int]) -> bytes:
        """Exact inverse of `encode_bytes`; rejects BOS `0`, empty reserved slots, and OOB IDs."""
        chunks: List[bytes] = []
        tokens = self.tokens
        v = self.vocab_size
        for tid in token_ids:
            if tid < 0 or tid >= v:
                raise ValueError(f"token ID {tid} out of range for vocab_size {v}")
            b = tokens[tid]
            if not b:
                raise ValueError(
                    f"unexpected BOS or empty reserved token ID {tid} in decoded stream"
                )
            chunks.append(b)
        return b"".join(chunks)

    def encode_vocab_table_raw(self) -> bytes:
        """Encode canonical table: `[vocab_size: u32 LE] ([len: u16 LE][bytes]) * vocab_size`."""
        parts = [struct.pack("<I", self.vocab_size)]
        for b in self.tokens:
            parts.append(struct.pack("<H", len(b)))
            parts.append(b)
        return b"".join(parts)

    @classmethod
    def decode_vocab_table_raw(cls, raw: bytes) -> "RwkvWorldTokenizer":
        if len(raw) < 4:
            raise ValueError("truncated vocab table header")
        (vocab_size,) = struct.unpack_from("<I", raw, 0)
        if not (257 <= vocab_size <= MAX_RNLM2_VOCAB_SIZE):
            raise ValueError(
                f"vocab_size {vocab_size} outside valid range 257..={MAX_RNLM2_VOCAB_SIZE}"
            )
        cursor = 4
        tokens: List[bytes] = []
        for tid in range(vocab_size):
            if cursor + 2 > len(raw):
                raise ValueError(f"truncated token length for id {tid}")
            (tlen,) = struct.unpack_from("<H", raw, cursor)
            cursor += 2
            if tlen > MAX_TOKEN_BYTE_LEN or cursor + tlen > len(raw):
                raise ValueError(
                    f"truncated or oversized token payload for id {tid} (len={tlen})"
                )
            tokens.append(raw[cursor : cursor + tlen])
            cursor += tlen
        if cursor != len(raw):
            raise ValueError(
                f"trailing {len(raw) - cursor} unexpected bytes in vocab table"
            )
        return cls(tokens)

    def encode_vocab_zstd(self, level: int = 9) -> bytes:
        return zstd_compress(self.encode_vocab_table_raw(), level=level)

    @classmethod
    def decode_vocab_zstd(
        cls, compressed: bytes, expected_vocab_size: int
    ) -> "RwkvWorldTokenizer":
        raw = zstd_decompress(compressed, max_size=MAX_VOCAB_RAW_BYTES)
        tok = cls.decode_vocab_table_raw(raw)
        if tok.vocab_size != expected_vocab_size:
            raise ValueError(
                f"vocab_size mismatch: header declares {expected_vocab_size}, table has {tok.vocab_size}"
            )
        return tok


def _main() -> int:
    parser = argparse.ArgumentParser(description="RWKV World 65k vocab helper")
    parser.add_argument("--download", type=Path, help="Download rwkv_vocab_v20230424.txt to path")
    parser.add_argument("--verify", type=Path, help="Parse and verify an existing vocab txt file")
    parser.add_argument("--expected-sha256", type=str, default=None)
    args = parser.parse_args()

    if args.download:
        p = download_rwkv_vocab(args.download, expected_sha256=args.expected_sha256)
        tok = RwkvWorldTokenizer.from_vocab_txt(p)
        print(f"Downloaded & verified {p} (sha256={sha256_file(p)}, vocab_size={tok.vocab_size})")
        return 0
    if args.verify:
        tok = RwkvWorldTokenizer.from_vocab_txt(args.verify)
        sample = b"[lang=en][year=2026]\x00\xff\xfeHello \xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e!"
        ids = tok.encode_bytes(sample)
        assert tok.decode_tokens(ids) == sample
        print(f"Verified {args.verify} (sha256={sha256_file(args.verify)}, vocab_size={tok.vocab_size})")
        return 0
    parser.print_help()
    return 1


if __name__ == "__main__":
    sys.exit(_main())
