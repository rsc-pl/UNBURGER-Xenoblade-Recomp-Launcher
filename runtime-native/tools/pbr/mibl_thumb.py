#!/usr/bin/env python3
"""
XC2 Offline Mibl -> PNG Thumbnail Decoder (reads directly from local bf2.ard).

Decodes Tegra Block-Linear Mibl textures (BC1/DXT1, BC3/DXT5, BC4/RGTC1,
BC5/RGTC2, RGBA8/BGRA8, R8) straight from retail `bf2.arh` + `bf2.ard`
using NumPy, so the PBR Workbench can show thumbnails for every scene asset
without requiring in-game PNG dumps first.
"""
from __future__ import annotations

import re
import struct
import sys
import zlib
from pathlib import Path
import numpy as np
from PIL import Image

_PBR_DIR = Path(__file__).resolve().parent
if str(_PBR_DIR) not in sys.path:
    sys.path.insert(0, str(_PBR_DIR))
import arh_index  # noqa: E402

MIBL_MAGIC = 0x4D49424C  # 'LBIM'

# NVNformat -> (block_w, block_h, bytes_per_block, codec)
FMT_DECODE: dict[int, tuple[int, int, int, str]] = {
    0x01: (1, 1, 1, "r8"),
    0x25: (1, 1, 4, "rgba8"),
    0x37: (1, 1, 4, "rgba8"),
    0x38: (1, 1, 4, "rgba8"),
    0x6D: (1, 1, 4, "rgba8"),
    0x41: (4, 4, 8, "bc1"),
    0x42: (4, 4, 8, "bc1"),
    0x45: (4, 4, 8, "bc1"),
    0x46: (4, 4, 8, "bc1"),
    0x44: (4, 4, 16, "bc3"),
    0x48: (4, 4, 16, "bc3"),
    0x49: (4, 4, 8, "bc4"),
    0x4B: (4, 4, 16, "bc5"),
}


def deswizzle_tegra_2d(data: bytes, w: int, h: int, bw: int, bh: int, bpb: int) -> bytes:
    """
    Exact inverse of Tegra X1 Block-Linear 2D layout for mip 0.
    Produces linear row-major block data of shape (by, bx, bpb).
    """
    bx = (w + bw - 1) // bw
    by = (h + bh - 1) // bh

    g = 1
    while g < 16 and g * 8 < by:
        g <<= 1
    gob_h = g * 8
    gobs_x = (bx * bpb + 63) // 64
    gobs_y = (by + gob_h - 1) // gob_h
    total_bytes = gobs_x * gobs_y * g * 512
    if len(data) < total_bytes:
        data = data + b"\x00" * (total_bytes - len(data))

    # Vectorized address map for each linear (y, x_byte_off) inside the tiled surface:
    # Within a 64x8 GOB:
    #   offset = ((x & 0x3F) >> 5) * 256 + ((y & 7) >> 1) * 64 + ((x & 0x1F) >> 4) * 32
    #          + (y & 1) * 16 + (x & 0xF)
    ys = np.arange(by, dtype=np.int32)[:, None]       # (by, 1)
    xs = np.arange(bx, dtype=np.int32)[None, :] * bpb # (1, bx) in bytes

    # GOB tile indices
    gx = xs >> 6                        # x // 64
    gy_block = ys // gob_h              # super-block row
    gy_in_block = (ys % gob_h) >> 3     # GOB within super-block [0..g-1]
    gob_idx = (gy_block * gobs_x + gx) * g + gy_in_block
    gob_base = gob_idx * 512

    lx = xs & 63
    ly = ys & 7
    in_gob = (
        ((lx >> 5) << 8)
        + ((ly >> 1) << 6)
        + (((lx & 31) >> 4) << 5)
        + ((ly & 1) << 4)
        + (lx & 15)
    )
    src = np.frombuffer(data, dtype=np.uint8)
    if bpb <= 16 and (bpb & (bpb - 1)) == 0:
        # bpb (1, 2, 4, 8, 16) never crosses a 16-byte inner boundary since xs is multiple of bpb
        offs = (gob_base + in_gob)[:, :, None] + np.arange(bpb, dtype=np.int32)[None, None, :]
        out = src[offs]
        return out.tobytes()
    raise ValueError(f"Unsupported bpb={bpb}")


def _rgb565_to_rgb8(c: np.ndarray) -> np.ndarray:
    r = ((c >> 11) & 31).astype(np.uint16)
    g = ((c >> 5) & 63).astype(np.uint16)
    b = (c & 31).astype(np.uint16)
    r8 = ((r << 3) | (r >> 2)).astype(np.uint8)
    g8 = ((g << 2) | (g >> 4)).astype(np.uint8)
    b8 = ((b << 3) | (b >> 2)).astype(np.uint8)
    return np.stack([r8, g8, b8], axis=-1)


def decode_bc1(raw: bytes, w: int, h: int) -> np.ndarray:
    bx = (w + 3) // 4
    by = (h + 3) // 4
    blk = np.frombuffer(raw[: bx * by * 8], dtype=np.uint8).reshape(by, bx, 8)
    c0 = blk[:, :, 0].astype(np.uint16) | (blk[:, :, 1].astype(np.uint16) << 8)
    c1 = blk[:, :, 2].astype(np.uint16) | (blk[:, :, 3].astype(np.uint16) << 8)
    p0 = _rgb565_to_rgb8(c0).astype(np.uint16)
    p1 = _rgb565_to_rgb8(c1).astype(np.uint16)
    gt = (c0 > c1)[:, :, None]
    p2 = np.where(gt, (2 * p0 + p1 + 1) // 3, (p0 + p1) // 2)
    p3 = np.where(gt, (p0 + 2 * p1 + 1) // 3, 0)
    pal = np.stack([p0, p1, p2, p3], axis=2).astype(np.uint8)  # (by, bx, 4, 3)

    bits = (
        blk[:, :, 4].astype(np.uint32)
        | (blk[:, :, 5].astype(np.uint32) << 8)
        | (blk[:, :, 6].astype(np.uint32) << 16)
        | (blk[:, :, 7].astype(np.uint32) << 24)
    )
    shifts = np.arange(16, dtype=np.uint32) * 2
    idx = ((bits[:, :, None] >> shifts[None, None, :]) & 3).reshape(by, bx, 4, 4)

    yy = np.arange(by)[:, None, None, None]
    xx = np.arange(bx)[None, :, None, None]
    rgb = pal[yy, xx, idx]  # (by, bx, 4, 4, 3)
    rgb = rgb.transpose(0, 2, 1, 3, 4).reshape(by * 4, bx * 4, 3)[:h, :w]
    alpha = np.full((h, w, 1), 255, dtype=np.uint8)
    # 1-bit punchthrough alpha when c0 <= c1 and idx == 3
    a_mask = (~gt) & (idx.reshape(by, bx, 16) == 3)
    if np.any(a_mask):
        a4 = np.where(a_mask.reshape(by, bx, 4, 4), 0, 255).astype(np.uint8)
        alpha = a4.transpose(0, 2, 1, 3).reshape(by * 4, bx * 4, 1)[:h, :w]
    return np.concatenate([rgb, alpha], axis=-1)


def _decode_bc4_blocks(blk: np.ndarray, by: int, bx: int) -> np.ndarray:
    a0 = blk[:, :, 0].astype(np.uint16)
    a1 = blk[:, :, 1].astype(np.uint16)
    gt = a0 > a1
    pal = np.zeros((by, bx, 8), dtype=np.uint16)
    pal[:, :, 0] = a0
    pal[:, :, 1] = a1
    for i in range(6):
        pal[:, :, 2 + i] = np.where(
            gt,
            ((6 - i) * a0 + (1 + i) * a1 + 3) // 7,
            ((4 - i) * a0 + (1 + i) * a1 + 2) // 5 if i < 4 else (0 if i == 4 else 255),
        )
    bits = np.zeros((by, bx), dtype=np.uint64)
    for k in range(6):
        bits |= blk[:, :, 2 + k].astype(np.uint64) << (8 * k)
    shifts = np.arange(16, dtype=np.uint64) * 3
    idx = ((bits[:, :, None] >> shifts[None, None, :]) & 7).astype(np.int32).reshape(by, bx, 4, 4)
    yy = np.arange(by)[:, None, None, None]
    xx = np.arange(bx)[None, :, None, None]
    vals = pal[yy, xx, idx].astype(np.uint8)
    return vals.transpose(0, 2, 1, 3).reshape(by * 4, bx * 4)


def decode_bc3(raw: bytes, w: int, h: int) -> np.ndarray:
    bx = (w + 3) // 4
    by = (h + 3) // 4
    blk = np.frombuffer(raw[: bx * by * 16], dtype=np.uint8).reshape(by, bx, 16)
    alpha = _decode_bc4_blocks(blk[:, :, :8], by, bx)[:h, :w]
    rgba = decode_bc1(blk[:, :, 8:].tobytes(), w, h)
    rgba[:, :, 3] = alpha
    return rgba


def decode_bc4(raw: bytes, w: int, h: int) -> np.ndarray:
    bx = (w + 3) // 4
    by = (h + 3) // 4
    blk = np.frombuffer(raw[: bx * by * 8], dtype=np.uint8).reshape(by, bx, 8)
    ch = _decode_bc4_blocks(blk, by, bx)[:h, :w]
    out = np.empty((h, w, 4), dtype=np.uint8)
    out[:, :, 0] = ch
    out[:, :, 1] = ch
    out[:, :, 2] = ch
    out[:, :, 3] = 255
    return out


def decode_bc5(raw: bytes, w: int, h: int) -> np.ndarray:
    bx = (w + 3) // 4
    by = (h + 3) // 4
    blk = np.frombuffer(raw[: bx * by * 16], dtype=np.uint8).reshape(by, bx, 16)
    r = _decode_bc4_blocks(blk[:, :, :8], by, bx)[:h, :w]
    g = _decode_bc4_blocks(blk[:, :, 8:16], by, bx)[:h, :w]
    # Reconstruct normal-like Z for visual preview
    nx = (r.astype(np.float32) / 255.0) * 2.0 - 1.0
    ny = (g.astype(np.float32) / 255.0) * 2.0 - 1.0
    nz = np.sqrt(np.clip(1.0 - nx * nx - ny * ny, 0.0, 1.0))
    b = np.round((nz * 0.5 + 0.5) * 255.0).astype(np.uint8)
    out = np.empty((h, w, 4), dtype=np.uint8)
    out[:, :, 0] = r
    out[:, :, 1] = g
    out[:, :, 2] = b
    out[:, :, 3] = 255
    return out


def decode_mibl_to_rgba(mibl_blob: bytes) -> np.ndarray | None:
    """Decode mip 0 of a Mibl blob into an HxWx4 uint8 RGBA array (or None if unsupported)."""
    if len(mibl_blob) < 40:
        return None
    _img_sz, _align, w, h, depth, vdim, nvn_fmt, _mips, _ver, magic = struct.unpack_from(
        "<10I", mibl_blob, len(mibl_blob) - 40
    )
    if magic != MIBL_MAGIC or vdim != 1 or depth != 1 or w == 0 or h == 0 or w > 4096 or h > 4096:
        return None
    finfo = FMT_DECODE.get(nvn_fmt)
    if not finfo:
        return None
    bw, bh, bpb, codec = finfo
    lin = deswizzle_tegra_2d(mibl_blob[:-40], w, h, bw, bh, bpb)
    if codec == "bc1":
        return decode_bc1(lin, w, h)
    if codec == "bc3":
        return decode_bc3(lin, w, h)
    if codec == "bc4":
        return decode_bc4(lin, w, h)
    if codec == "bc5":
        return decode_bc5(lin, w, h)
    if codec == "rgba8":
        return np.frombuffer(lin[: w * h * 4], dtype=np.uint8).reshape(h, w, 4).copy()
    if codec == "r8":
        ch = np.frombuffer(lin[: w * h], dtype=np.uint8).reshape(h, w)
        out = np.empty((h, w, 4), dtype=np.uint8)
        out[:, :, 0] = ch
        out[:, :, 1] = ch
        out[:, :, 2] = ch
        out[:, :, 3] = 255
        return out
    return None


def _read_xbc1(fp, abs_offset: int) -> bytes:
    fp.seek(abs_offset)
    hdr = fp.read(0x30)
    if len(hdr) < 0x30 or hdr[:4] != b"xbc1":
        return b""
    _unc, comp = struct.unpack_from("<II", hdr, 8)
    return zlib.decompress(fp.read(comp))


SRC_HI_RE = re.compile(r"^([^.]+)\.wismda:hi\[(\d+)\]$")
SRC_LOW_RE = re.compile(r"^([^.]+)\.wismda:low\[p(\d+):(\d+)\]$")
SRC_PACK_RE = re.compile(r"^([^.]+)\.wismda:(foliage|env)\[(\d+)\]$")
SRC_WISMT_RE = re.compile(r"^(.+\.wismt):tex\[(\d+)\]$")


class ArdThumbnailExtractor:
    """Lazy, cached extractor that decodes original XC2 Mibl textures straight from local bf2.ard."""

    def __init__(self, romfs_dir: Path, thumb_cache_dir: Path) -> None:
        self.romfs_dir = romfs_dir
        self.thumb_cache_dir = thumb_cache_dir
        self.arh_path = romfs_dir / "bf2.arh"
        self.ard_path = romfs_dir / "bf2.ard"
        self._ents: dict[str, dict] | None = None
        self._ard_fp = None
        self._mhd_cache: dict[str, tuple[bytes, int]] = {}

    def available(self) -> bool:
        return self.arh_path.exists() and self.ard_path.exists()

    def _ensure_open(self) -> bool:
        if not self.available():
            return False
        if self._ents is None:
            self._ents = {e["path"]: e for e in arh_index.load_arh_entries(self.arh_path)}
        if self._ard_fp is None:
            self._ard_fp = self.ard_path.open("rb")
        return True

    def close(self) -> None:
        if self._ard_fp is not None:
            self._ard_fp.close()
            self._ard_fp = None

    def _get_mhd(self, map_res: str) -> tuple[bytes, int] | None:
        if map_res in self._mhd_cache:
            return self._mhd_cache[map_res]
        assert self._ents is not None and self._ard_fp is not None
        mhd_ent = self._ents.get(f"/map/{map_res}.wismhd")
        mda_ent = self._ents.get(f"/map/{map_res}.wismda")
        if not mhd_ent or not mda_ent:
            return None
        mhd_data = _read_xbc1(self._ard_fp, mhd_ent["offset"])
        if mhd_data[:4] != b"DMSM":
            return None
        val = (mhd_data, int(mda_ent["offset"]))
        self._mhd_cache[map_res] = val
        return val

    def _extract_mibl_by_source(self, source: str) -> bytes | None:
        if not self._ensure_open():
            return None
        assert self._ents is not None and self._ard_fp is not None

        m = SRC_HI_RE.match(source)
        if m:
            map_res, idx = m.group(1), int(m.group(2))
            info = self._get_mhd(map_res)
            if not info:
                return None
            mhd, mda_base = info
            tcnt, toff = struct.unpack_from("<II", mhd, 0x58)
            if idx >= tcnt:
                return None
            moff = struct.unpack_from("<I", mhd, toff + idx * 20)[0]
            return _read_xbc1(self._ard_fp, mda_base + moff)

        m = SRC_LOW_RE.match(source)
        if m:
            map_res, li, ti = m.group(1), int(m.group(2)), int(m.group(3))
            info = self._get_mhd(map_res)
            if not info:
                return None
            mhd, mda_base = info
            lcnt, loff = struct.unpack_from("<II", mhd, 0x90)
            if li >= lcnt:
                return None
            poff = struct.unpack_from("<I", mhd, loff + li * 8)[0]
            blob = _read_xbc1(self._ard_fp, mda_base + poff)
            if len(blob) < 8:
                return None
            pcnt, ptoff = struct.unpack_from("<II", blob, 0)
            if ti >= pcnt:
                return None
            _u0, tsz, to, _no = struct.unpack_from("<4I", blob, ptoff + ti * 16)
            return blob[to : to + tsz]

        m = SRC_PACK_RE.match(source)
        if m:
            map_res, tag, ti = m.group(1), m.group(2), int(m.group(3))
            info = self._get_mhd(map_res)
            if not info:
                return None
            mhd, mda_base = info
            hdr_off = 0x64 if tag == "foliage" else 0x30
            ecnt, eoff = struct.unpack_from("<II", mhd, hdr_off)
            for i in range(ecnt):
                wda_off = struct.unpack_from("<I", mhd, eoff + i * 0x3C + 0x34)[0]
                blob = _read_xbc1(self._ard_fp, mda_base + wda_off)
                if len(blob) < 0x20:
                    continue
                pt_off = struct.unpack_from("<I", blob, 0x10)[0]
                if pt_off == 0 or pt_off + 8 > len(blob):
                    continue
                tcnt, toff = struct.unpack_from("<II", blob, pt_off)
                if ti < tcnt and pt_off + toff + (ti + 1) * 16 <= len(blob):
                    _u0, tsz, to, _no = struct.unpack_from("<4I", blob, pt_off + toff + ti * 16)
                    cand = blob[pt_off + to : pt_off + to + tsz]
                    if len(cand) >= 40 and struct.unpack_from("<I", cand, len(cand) - 4)[0] == MIBL_MAGIC:
                        return cand
            return None

        m = SRC_WISMT_RE.match(source)
        if m:
            wpath, target_idx = m.group(1), int(m.group(2))
            ent = self._ents.get(wpath)
            if not ent:
                return None
            self._ard_fp.seek(ent["offset"])
            raw_hdr = self._ard_fp.read(min(ent["comp"], 0x10000) if ent["comp"] > 0 else 0x10000)
            if len(raw_hdr) < 0x50 or raw_hdr[:4] != b"DRSM":
                return None
            _mg, _ver, _do, main_off = struct.unpack_from("<4I", raw_hdr, 0)
            toc_cnt, toc_off, st_cnt, st_off = struct.unpack_from("<4I", raw_hdr, main_off + 0x08)
            _ti_cnt, tex_ids_cnt, tex_ids_off, _pt_off = struct.unpack_from("<4I", raw_hdr, main_off + 0x30)
            if st_cnt < 2:
                return None
            _csz1, _usz1, soff1 = struct.unpack_from("<3I", raw_hdr, main_off + st_off + 12)
            s1_data = _read_xbc1(self._ard_fp, ent["offset"] + soff1)
            tex_ids = (
                list(struct.unpack_from(f"<{tex_ids_cnt}H", raw_hdr, main_off + tex_ids_off))
                if tex_ids_cnt
                else []
            )
            k = 0
            for i in range(toc_cnt):
                toff, tsz, idx_type, _u3, _u4 = struct.unpack_from("<5I", raw_hdr, main_off + toc_off + i * 20)
                if (idx_type >> 16) == 3:
                    name_idx = tex_ids[k] if k < len(tex_ids) else k
                    if name_idx == target_idx and toff + tsz <= len(s1_data):
                        return s1_data[toff : toff + tsz]
                    k += 1
        return None

    def get_or_build_thumbnail(self, tex_hash: str, source: str, max_dim: int = 128) -> Path | None:
        """Return cached thumbnail PNG path, decoding directly from bf2.ard on first request."""
        cache_path = self.thumb_cache_dir / f"{tex_hash.lower()}.png"
        if cache_path.exists():
            return cache_path
        if not source or not self.available():
            return None
        try:
            mibl = self._extract_mibl_by_source(source)
            if not mibl:
                return None
            rgba = decode_mibl_to_rgba(mibl)
            if rgba is None:
                return None
            im = Image.fromarray(rgba, "RGBA")
            im.thumbnail((max_dim, max_dim), Image.LANCZOS)
            self.thumb_cache_dir.mkdir(parents=True, exist_ok=True)
            im.save(cache_path, format="PNG", optimize=True)
            return cache_path
        except Exception:
            return None
