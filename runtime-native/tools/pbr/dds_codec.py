#!/usr/bin/env python3
"""
DDS (DX10) encoder, mipmap generator, and inspector for XC2 T3 texture packs.

Features:
  - Proper sRGB-aware mipmap generation for color maps and unit-length re-normalized
    mipmaps for tangent-space normal maps (OpenGL +Y up).
  - External high-quality BC7/BCn encoder auto-detection (`texconv.exe` / `bc7enc.exe`).
  - Zero-dependency vectorized NumPy encoders for BC5_UNORM, BC4_UNORM, BC1_UNORM/SRGB,
    and RGBA8_UNORM/SRGB with full mip chains.
  - Self-contained DX10 DDS writer & header/payload validator.
"""
from __future__ import annotations

import os
import shutil
import struct
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

import numpy as np
from PIL import Image

# DXGI_FORMAT values matching runtime/src/gfx/nvn/nvn_dds.h
DXGI_FORMATS: dict[str, tuple[int, int, int, bool]] = {
    # name: (dxgi_id, block_dim, block_bytes, is_srgb)
    "rgba8_unorm": (28, 1, 4, False),
    "rgba8_srgb": (29, 1, 4, True),
    "bc1_unorm": (71, 4, 8, False),
    "bc1_srgb": (72, 4, 8, True),
    "bc3_unorm": (77, 4, 16, False),
    "bc3_srgb": (78, 4, 16, True),
    "bc4_unorm": (80, 4, 8, False),
    "bc5_unorm": (83, 4, 16, False),
    "bc7_unorm": (98, 4, 16, False),
    "bc7_srgb": (99, 4, 16, True),
}

DXGI_ID_TO_NAME: dict[int, str] = {v[0]: k for k, v in DXGI_FORMATS.items()}

TEXCONV_FMT_NAMES: dict[str, str] = {
    "rgba8_unorm": "R8G8B8A8_UNORM",
    "rgba8_srgb": "R8G8B8A8_UNORM_SRGB",
    "bc1_unorm": "BC1_UNORM",
    "bc1_srgb": "BC1_UNORM_SRGB",
    "bc3_unorm": "BC3_UNORM",
    "bc3_srgb": "BC3_UNORM_SRGB",
    "bc4_unorm": "BC4_UNORM",
    "bc5_unorm": "BC5_UNORM",
    "bc7_unorm": "BC7_UNORM",
    "bc7_srgb": "BC7_UNORM_SRGB",
}

# Precomputed sRGB <-> Linear LUTs for accurate mipmap downsampling
_SRGB_TO_LIN = np.empty(256, dtype=np.float32)
for _i in range(256):
    _x = _i / 255.0
    _SRGB_TO_LIN[_i] = _x / 12.92 if _x <= 0.04045 else ((_x + 0.055) / 1.055) ** 2.4


def _lin_to_srgb_u8(lin: np.ndarray) -> np.ndarray:
    lin = np.clip(lin, 0.0, 1.0)
    srgb = np.where(lin <= 0.0031308, lin * 12.92, 1.055 * np.power(lin, 1.0 / 2.4) - 0.055)
    return np.clip(np.round(srgb * 255.0), 0, 255).astype(np.uint8)


def find_texconv() -> str | None:
    env = os.environ.get("XC2_TEXCONV", "")
    if env and Path(env).is_file():
        return env
    return shutil.which("texconv") or shutil.which("texconv.exe")


def find_xc2_bc7enc() -> str | None:
    env = os.environ.get("XC2_BC7ENC", "")
    if env and Path(env).is_file():
        return env
    script_dir = Path(__file__).resolve().parent
    if str(script_dir) not in sys.path:
        sys.path.insert(0, str(script_dir))
    try:
        import pbr_layout as layout
        repo_root = layout.REPO_ROOT
    except Exception:
        repo_root = script_dir.parents[1]
    for cand in (repo_root / "xc2" / "build" / "tools" / "xc2_bc7enc.exe",
                 repo_root / "xc2" / "build" / "release" / "tools" / "xc2_bc7enc.exe"):
        if cand.is_file():
            return str(cand)
    return shutil.which("xc2_bc7enc") or shutil.which("xc2_bc7enc.exe")


def mip_byte_size(w: int, h: int, block_dim: int, block_bytes: int) -> int:
    if block_dim > 1:
        return ((w + block_dim - 1) // block_dim) * ((h + block_dim - 1) // block_dim) * block_bytes
    return w * h * block_bytes


def generate_mipmaps(rgba: np.ndarray, *, srgb: bool = False, is_normal: bool = False) -> list[np.ndarray]:
    """Build full RGBA8 mipmap chain with sRGB-correct or normal-renormalized filtering."""
    assert rgba.ndim == 3 and rgba.shape[2] == 4 and rgba.dtype == np.uint8
    mips = [rgba]
    cur = rgba
    while cur.shape[0] > 1 or cur.shape[1] > 1:
        h, w, _ = cur.shape
        nh = max(1, h >> 1)
        nw = max(1, w >> 1)
        # Pad odd dimensions by replicating the last row/column
        src = cur
        if h > 1 and (h & 1):
            src = np.concatenate([src, src[-1:, :, :]], axis=0)
        if w > 1 and (w & 1):
            src = np.concatenate([src, src[:, -1:, :]], axis=1)
        sh, sw = src.shape[0], src.shape[1]
        ry = 2 if sh >= 2 else 1
        rx = 2 if sw >= 2 else 1

        if is_normal:
            f = src.astype(np.float32)
            v = f[:, :, :3] * (2.0 / 255.0) - 1.0
            a = f[:, :, 3:4]
            v = v.reshape(nh, ry, nw, rx, 3).mean(axis=(1, 3))
            nlen = np.maximum(np.sqrt(np.sum(v * v, axis=-1, keepdims=True)), 1e-6)
            v /= nlen
            rgb_u8 = np.clip(np.round((v * 0.5 + 0.5) * 255.0), 0, 255).astype(np.uint8)
            a_u8 = np.clip(np.round(a.reshape(nh, ry, nw, rx, 1).mean(axis=(1, 3))), 0, 255).astype(np.uint8)
            nxt = np.concatenate([rgb_u8, a_u8], axis=-1)
        elif srgb:
            rgb_lin = _SRGB_TO_LIN[src[:, :, :3]].reshape(nh, ry, nw, rx, 3).mean(axis=(1, 3))
            a_lin = src[:, :, 3:4].astype(np.float32).reshape(nh, ry, nw, rx, 1).mean(axis=(1, 3))
            nxt = np.empty((nh, nw, 4), dtype=np.uint8)
            nxt[:, :, :3] = _lin_to_srgb_u8(rgb_lin)
            nxt[:, :, 3] = np.clip(np.round(a_lin[:, :, 0]), 0, 255).astype(np.uint8)
        else:
            f = src.astype(np.float32).reshape(nh, ry, nw, rx, 4).mean(axis=(1, 3))
            nxt = np.clip(np.round(f), 0, 255).astype(np.uint8)
        mips.append(nxt)
        cur = nxt
    return mips


def _pad_to_4x4(arr: np.ndarray) -> np.ndarray:
    h, w = arr.shape[:2]
    ph = (4 - (h % 4)) % 4
    pw = (4 - (w % 4)) % 4
    if ph == 0 and pw == 0:
        return arr
    pad_spec = [(0, ph), (0, pw)] + [(0, 0)] * (arr.ndim - 2)
    return np.pad(arr, pad_spec, mode="edge")


def _encode_bc4_channel(ch_u8: np.ndarray) -> np.ndarray:
    """Vectorized BC4 (8-byte per 4x4 block) encoder for a single uint8 channel."""
    padded = _pad_to_4x4(ch_u8)
    h, w = padded.shape
    bh, bw = h // 4, w // 4
    # Shape: (N, 16) in row-major texel order inside each 4x4 block
    blocks = padded.reshape(bh, 4, bw, 4).transpose(0, 2, 1, 3).reshape(-1, 16)
    n = blocks.shape[0]

    # Always use 8-level interpolation mode (ep0 > ep1) for smooth gradients
    ep0 = blocks.max(axis=1).astype(np.uint8)
    ep1 = blocks.min(axis=1).astype(np.uint8)
    same = ep0 == ep1
    # If constant block, ep0 == ep1 still works (index 0 -> ep0), no special branch needed
    # When ep0 > ep1: palette = [ep0, ep1, (6*ep0+1*ep1)/7, (5*ep0+2*ep1)/7, ..., (1*ep0+6*ep1)/7]
    # Direct linear quantization in [ep1, ep0] to 7 steps: k in {0..7}, where k=0 -> ep0, k=7 -> ep1
    span = np.maximum(ep0.astype(np.float32) - ep1.astype(np.float32), 1.0)[:, None]
    t = (ep0.astype(np.float32)[:, None] - blocks.astype(np.float32)) / span
    step = np.clip(np.round(t * 7.0), 0, 7).astype(np.uint8)
    # Map step 0..7 to BC4 index: 0->0 (ep0), 7->1 (ep1), 1..6 -> 2..7
    lut = np.array([0, 2, 3, 4, 5, 6, 7, 1], dtype=np.uint64)
    idx = lut[step]
    idx[same] = 0

    # Pack 16 x 3-bit indices into bits [16..63] of a uint64 alongside ep0 (bits 0..7) and ep1 (bits 8..15)
    shifts = (16 + np.arange(16, dtype=np.uint64) * 3)[None, :]
    packed = ep0.astype(np.uint64) | (ep1.astype(np.uint64) << np.uint64(8))
    packed |= np.bitwise_or.reduce(idx << shifts, axis=1)
    return packed.astype("<u8")


def encode_bc4_mip(rgba: np.ndarray) -> bytes:
    return _encode_bc4_channel(rgba[:, :, 0]).tobytes()


def encode_bc5_mip(rgba: np.ndarray) -> bytes:
    r_blk = _encode_bc4_channel(rgba[:, :, 0])
    g_blk = _encode_bc4_channel(rgba[:, :, 1])
    interleaved = np.empty((r_blk.shape[0], 2), dtype="<u8")
    interleaved[:, 0] = r_blk
    interleaved[:, 1] = g_blk
    return interleaved.tobytes()


def encode_bc1_mip(rgba: np.ndarray) -> bytes:
    """Vectorized BC1/DXT1 (8-byte per 4x4 block) opaque RGB encoder."""
    padded = _pad_to_4x4(rgba[:, :, :3])
    h, w, _ = padded.shape
    bh, bw = h // 4, w // 4
    blocks = padded.reshape(bh, 4, bw, 4, 3).transpose(0, 2, 1, 3, 4).reshape(-1, 16, 3)

    # Bounding-box endpoints with mild 1/16 inset to reduce outlier distortion
    cmin = blocks.min(axis=1).astype(np.int32)
    cmax = blocks.max(axis=1).astype(np.int32)
    inset = (cmax - cmin) >> 4
    c0_rgb = np.clip(cmax - inset, 0, 255)
    c1_rgb = np.clip(cmin + inset, 0, 255)

    def to_565(rgb: np.ndarray) -> np.ndarray:
        r = (rgb[:, 0] >> 3) & 31
        g = (rgb[:, 1] >> 2) & 63
        b = (rgb[:, 2] >> 3) & 31
        return ((r << 11) | (g << 5) | b).astype(np.uint16)

    def from_565(c: np.ndarray) -> np.ndarray:
        r = ((c >> 11) & 31).astype(np.int32)
        g = ((c >> 5) & 63).astype(np.int32)
        b = (c & 31).astype(np.int32)
        return np.stack([(r << 3) | (r >> 2), (g << 2) | (g >> 4), (b << 3) | (b >> 2)], axis=-1).astype(np.float32)

    q0 = to_565(c0_rgb)
    q1 = to_565(c1_rgb)
    # Ensure q0 > q1 for 4-color opaque mode (if q0 < q1, swap; if equal, all indices 0)
    swap = q0 < q1
    q0_s = np.where(swap, q1, q0)
    q1_s = np.where(swap, q0, q1)
    q0, q1 = q0_s, q1_s

    p0 = from_565(q0)
    p1 = from_565(q1)
    p2 = (2.0 * p0 + p1) / 3.0
    p3 = (p0 + 2.0 * p1) / 3.0
    # Palette shape: (N, 4, 3) -> BC1 indices: 0=p0, 1=p1, 2=p2, 3=p3
    pal = np.stack([p0, p1, p2, p3], axis=1)
    # Distance squared: (N, 16, 4)
    diff = blocks.astype(np.float32)[:, :, None, :] - pal[:, None, :, :]
    dist2 = np.sum(diff * diff, axis=-1)
    best = np.argmin(dist2, axis=-1).astype(np.uint32)
    best[q0 == q1] = 0

    shifts = (np.arange(16, dtype=np.uint32) * 2)[None, :]
    idx_bits = np.bitwise_or.reduce(best << shifts, axis=1)

    out = np.empty(blocks.shape[0], dtype=np.dtype([("c0", "<u2"), ("c1", "<u2"), ("idx", "<u4")]))
    out["c0"] = q0
    out["c1"] = q1
    out["idx"] = idx_bits
    return out.tobytes()


def build_dx10_dds_header(fmt_name: str, width: int, height: int, mip_count: int) -> bytes:
    dxgi_id, block_dim, block_bytes, _ = DXGI_FORMATS[fmt_name]
    mip0_size = mip_byte_size(width, height, block_dim, block_bytes)
    # DDSD_CAPS | DDSD_HEIGHT | DDSD_WIDTH | DDSD_PIXELFORMAT | DDSD_MIPMAPCOUNT | (LINEARSIZE or PITCH)
    flags = 0x1 | 0x2 | 0x4 | 0x1000 | 0x20000 | (0x80000 if block_dim > 1 else 0x8)
    pitch_or_linear = mip0_size if block_dim > 1 else width * block_bytes
    caps = 0x1000 | (0x400008 if mip_count > 1 else 0)  # DDSCAPS_TEXTURE | (COMPLEX | MIPMAP)

    hdr = bytearray(148)
    struct.pack_into("<I", hdr, 0, 0x20534444)  # 'DDS '
    struct.pack_into("<I", hdr, 4, 124)         # dwSize
    struct.pack_into("<I", hdr, 8, flags)
    struct.pack_into("<I", hdr, 12, height)
    struct.pack_into("<I", hdr, 16, width)
    struct.pack_into("<I", hdr, 20, pitch_or_linear)
    struct.pack_into("<I", hdr, 28, mip_count)
    struct.pack_into("<I", hdr, 76, 32)         # ddspf.dwSize
    struct.pack_into("<I", hdr, 80, 0x4)        # DDPF_FOURCC
    struct.pack_into("<I", hdr, 84, 0x30315844) # 'DX10'
    struct.pack_into("<I", hdr, 108, caps)
    # DDS_HEADER_DXT10
    struct.pack_into("<I", hdr, 128, dxgi_id)
    struct.pack_into("<I", hdr, 132, 3)         # D3D10_RESOURCE_DIMENSION_TEXTURE2D
    struct.pack_into("<I", hdr, 136, 0)         # miscFlag
    struct.pack_into("<I", hdr, 140, 1)         # arraySize
    struct.pack_into("<I", hdr, 144, 0)         # miscFlags2
    return bytes(hdr)


def encode_rgba_to_dds(
    rgba: np.ndarray,
    out_path: Path,
    fmt_name: str,
    *,
    is_normal: bool = False,
    allow_fallback: bool = True,
) -> tuple[str, int, int]:
    """
    Encode RGBA8 numpy array (H, W, 4) to DX10 DDS with full mipmap chain.
    Returns (actual_fmt_name, mip_count, payload_bytes).
    """
    fmt = fmt_name.lower()
    if fmt not in DXGI_FORMATS:
        raise ValueError(f"Unsupported DDS format: {fmt_name}")

    h, w, _ = rgba.shape
    _, _, _, is_srgb = DXGI_FORMATS[fmt]

    # Prefer native xc2_bc7enc (ISPC/AVX2 BC7 with our sRGB/normal-aware mipmaps) or external texconv
    if fmt in ("bc7_unorm", "bc7_srgb"):
        bc7_exe = find_xc2_bc7enc()
        if bc7_exe:
            mips = generate_mipmaps(rgba, srgb=is_srgb, is_normal=is_normal)
            chunks: list[bytes] = []
            with tempfile.TemporaryDirectory(prefix="xc2_bc7_") as td:
                td_p = Path(td)
                in_raw = td_p / "mip.rgba"
                out_bc7 = td_p / "mip.bc7"
                for m in mips:
                    mh, mw, _ = m.shape
                    in_raw.write_bytes(np.ascontiguousarray(m).tobytes())
                    proc = subprocess.run(
                        [bc7_exe, str(in_raw), str(out_bc7), str(mw), str(mh), "3"],
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    if proc.returncode != 0 or not out_bc7.is_file():
                        raise RuntimeError(f"xc2_bc7enc failed on {mw}x{mh}: {proc.stderr.strip()}")
                    chunks.append(out_bc7.read_bytes())
            hdr = build_dx10_dds_header(fmt, w, h, len(mips))
            payload_bytes = sum(len(c) for c in chunks)
            out_path.parent.mkdir(parents=True, exist_ok=True)
            with out_path.open("wb") as f:
                f.write(hdr)
                for c in chunks:
                    f.write(c)
            return fmt, len(mips), payload_bytes

    if fmt in ("bc7_unorm", "bc7_srgb", "bc3_unorm", "bc3_srgb"):
        texconv = find_texconv()
        if texconv:
            with tempfile.TemporaryDirectory(prefix="xc2_dds_") as td:
                tmp_png = Path(td) / "src.png"
                Image.fromarray(rgba, "RGBA").save(tmp_png)
                cmd = [
                    texconv,
                    "-f", TEXCONV_FMT_NAMES[fmt],
                    "-m", "0",
                    "-dx10",
                    "-y",
                    "-nologo",
                    "-o", td,
                    str(tmp_png),
                ]
                if is_srgb:
                    cmd.insert(1, "-srgb")
                proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
                out_dds = Path(td) / "src.dds"
                if proc.returncode == 0 and out_dds.is_file():
                    out_path.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(out_dds, out_path)
                    info = inspect_dds(out_path)
                    return info.fmt_name, info.mip_count, info.payload_bytes
        if not allow_fallback:
            raise RuntimeError(f"Format '{fmt}' requires xc2_bc7enc or texconv.exe")
        # Graceful built-in fallback: opaque -> BC1 (87.5% VRAM savings), transparent -> RGBA8 pre-mipped DDS
        has_alpha = bool(np.any(rgba[:, :, 3] < 252))
        if has_alpha:
            fmt = "rgba8_srgb" if is_srgb else "rgba8_unorm"
        else:
            fmt = "bc1_srgb" if is_srgb else "bc1_unorm"

    mips = generate_mipmaps(rgba, srgb=is_srgb, is_normal=is_normal)
    chunks: list[bytes] = []
    for m in mips:
        if fmt == "bc5_unorm":
            chunks.append(encode_bc5_mip(m))
        elif fmt == "bc4_unorm":
            chunks.append(encode_bc4_mip(m))
        elif fmt in ("bc1_unorm", "bc1_srgb"):
            chunks.append(encode_bc1_mip(m))
        elif fmt in ("rgba8_unorm", "rgba8_srgb"):
            chunks.append(np.ascontiguousarray(m).tobytes())
        else:
            raise ValueError(f"No built-in encoder for {fmt}")

    hdr = build_dx10_dds_header(fmt, w, h, len(mips))
    payload_bytes = sum(len(c) for c in chunks)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("wb") as f:
        f.write(hdr)
        for c in chunks:
            f.write(c)
    return fmt, len(mips), payload_bytes


@dataclass
class DdsInfo:
    width: int
    height: int
    mip_count: int
    fmt_name: str
    header_bytes: int
    payload_bytes: int
    file_bytes: int


def inspect_dds(path: Path) -> DdsInfo:
    data = path.read_bytes()
    if len(data) < 128 or data[:4] != b"DDS ":
        raise ValueError(f"Not a DDS file: {path}")
    flags, h, w = struct.unpack_from("<III", data, 8)
    mip_count = struct.unpack_from("<I", data, 28)[0] if (flags & 0x20000) else 1
    pf_flags, fourcc = struct.unpack_from("<II", data, 80)
    hdr_bytes = 128
    if (pf_flags & 4) and fourcc == 0x30315844:
        if len(data) < 148:
            raise ValueError("Truncated DX10 header")
        dxgi_id = struct.unpack_from("<I", data, 128)[0]
        fmt_name = DXGI_ID_TO_NAME.get(dxgi_id, f"dxgi_{dxgi_id}")
        hdr_bytes = 148
    else:
        fmt_name = f"fourcc_{fourcc:08x}"
    return DdsInfo(
        width=w,
        height=h,
        mip_count=max(1, mip_count),
        fmt_name=fmt_name,
        header_bytes=hdr_bytes,
        payload_bytes=len(data) - hdr_bytes,
        file_bytes=len(data),
    )
