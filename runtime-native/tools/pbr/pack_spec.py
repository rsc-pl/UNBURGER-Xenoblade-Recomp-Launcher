#!/usr/bin/env python3
"""
XC2 PBR Texture Pack Spec Validator (6-check audit) & Vanilla Reference Kit Exporter.

Used both as a standalone CLI (`python tools/pbr/pack_spec.py validate|export-ref ...`),
via `decode_scene_scan.py validate|export-ref`, and inside the PBR Live Workbench UI.
"""
from __future__ import annotations

import argparse
import json
import math
import re
import struct
import sys
import time
from dataclasses import dataclass
from pathlib import Path

import numpy as np
from PIL import Image

PBR_DIR = Path(__file__).resolve().parent
if str(PBR_DIR) not in sys.path:
    sys.path.insert(0, str(PBR_DIR))

import pbr_layout as layout  # noqa: E402
import build_hash_dict  # noqa: E402
import dds_codec  # noqa: E402
import mibl_thumb  # noqa: E402

HEX16_RE = re.compile(r"^([0-9a-fA-F]{16})(?:$|[_.-])")

# Supported DXGI formats matching third_party/fefw-recomp/src/nvn/nvn_dds.h
# dxgi_id -> (name, block_dim, block_bytes, is_srgb, channels)
SUPPORTED_DXGI: dict[int, tuple[str, int, int, bool, int]] = {
    28: ("rgba8_unorm", 1, 4, False, 4),
    29: ("rgba8_srgb", 1, 4, True, 4),
    87: ("bgra8_unorm", 1, 4, False, 4),
    91: ("bgra8_srgb", 1, 4, True, 4),
    70: ("bc1_typeless", 4, 8, False, 3),
    71: ("bc1_unorm", 4, 8, False, 3),
    72: ("bc1_srgb", 4, 8, True, 3),
    73: ("bc2_typeless", 4, 16, False, 4),
    74: ("bc2_unorm", 4, 16, False, 4),
    75: ("bc2_srgb", 4, 16, True, 4),
    76: ("bc3_typeless", 4, 16, False, 4),
    77: ("bc3_unorm", 4, 16, False, 4),
    78: ("bc3_srgb", 4, 16, True, 4),
    79: ("bc4_typeless", 4, 8, False, 1),
    80: ("bc4_unorm", 4, 8, False, 1),
    82: ("bc5_typeless", 4, 16, False, 2),
    83: ("bc5_unorm", 4, 16, False, 2),
    97: ("bc7_typeless", 4, 16, False, 4),
    98: ("bc7_unorm", 4, 16, False, 4),
    99: ("bc7_srgb", 4, 16, True, 4),
}

# Legacy DX9 FourCC formats supported by nvn_dds.h
SUPPORTED_FOURCC: dict[int, tuple[str, int, int, bool, int]] = {
    0x31545844: ("bc1_unorm", 4, 8, False, 3),   # 'DXT1'
    0x33545844: ("bc2_unorm", 4, 16, False, 4),  # 'DXT3'
    0x35545844: ("bc3_unorm", 4, 16, False, 4),  # 'DXT5'
    0x31495441: ("bc4_unorm", 4, 8, False, 1),   # 'ATI1'
    0x55344342: ("bc4_unorm", 4, 8, False, 1),   # 'BC4U'
    0x32495441: ("bc5_unorm", 4, 16, False, 2),  # 'ATI2'
    0x55354342: ("bc5_unorm", 4, 16, False, 2),  # 'BC5U'
}


@dataclass
class ParsedDds:
    width: int
    height: int
    mip_count: int
    fmt_name: str
    block_dim: int
    block_bytes: int
    is_srgb: bool
    channels: int
    header_bytes: int
    payload_bytes: int
    expected_payload_bytes: int
    supported: bool
    error: str = ""


def _expected_mip_chain_bytes(w: int, h: int, mip_count: int, block_dim: int, block_bytes: int) -> int:
    total = 0
    cw, ch = w, h
    for _ in range(max(1, mip_count)):
        total += dds_codec.mip_byte_size(cw, ch, block_dim, block_bytes)
        cw = max(1, cw >> 1)
        ch = max(1, ch >> 1)
    return total


def parse_dds_detailed(path: Path) -> ParsedDds:
    """Parse DX10 or legacy DX9 DDS header and verify runtime format support & payload size."""
    try:
        data = path.read_bytes()
    except OSError as exc:
        return ParsedDds(0, 0, 0, "unreadable", 1, 0, False, 0, 0, 0, 0, False, str(exc))

    if len(data) < 128 or data[:4] != b"DDS ":
        return ParsedDds(0, 0, 0, "invalid", 1, 0, False, 0, 0, len(data), 0, False, "Missing 'DDS ' magic or <128 B")

    dw_size, flags, h, w = struct.unpack_from("<IIII", data, 4)
    if dw_size != 124 or w == 0 or h == 0:
        return ParsedDds(w, h, 0, "invalid", 1, 0, False, 0, 128, len(data) - 128, 0, False, "Invalid DDS header size or 0 dimension")

    mip_count = struct.unpack_from("<I", data, 28)[0] if (flags & 0x20000) else 1
    mip_count = max(1, mip_count)
    pf_flags, fourcc, rgb_bits = struct.unpack_from("<III", data, 80)

    hdr_bytes = 128
    fmt_name = "unknown"
    block_dim = 1
    block_bytes = 0
    is_srgb = False
    channels = 4
    supported = False

    if (pf_flags & 0x4) and fourcc == 0x30315844:  # 'DX10'
        if len(data) < 148:
            return ParsedDds(w, h, mip_count, "dx10_truncated", 1, 0, False, 0, 148, 0, 0, False, "Truncated DX10 header (<148 B)")
        hdr_bytes = 148
        dxgi_id, res_dim, _misc, array_size = struct.unpack_from("<IIII", data, 128)
        if res_dim != 3:
            return ParsedDds(w, h, mip_count, f"dxgi_{dxgi_id}", 1, 0, False, 0, hdr_bytes, len(data) - hdr_bytes, 0, False, f"Non-2D DDS resourceDimension={res_dim}")
        if array_size > 1:
            return ParsedDds(w, h, mip_count, f"dxgi_{dxgi_id}", 1, 0, False, 0, hdr_bytes, len(data) - hdr_bytes, 0, False, f"Texture array (arraySize={array_size}) not supported by T3")
        info = SUPPORTED_DXGI.get(dxgi_id)
        if info:
            fmt_name, block_dim, block_bytes, is_srgb, channels = info
            supported = True
        else:
            fmt_name = f"dxgi_{dxgi_id}"
            supported = False
    elif pf_flags & 0x4:
        info = SUPPORTED_FOURCC.get(fourcc)
        if info:
            fmt_name, block_dim, block_bytes, is_srgb, channels = info
            supported = True
        else:
            fmt_name = f"fourcc_0x{fourcc:08x}"
            supported = False
    elif (pf_flags & 0x40) and rgb_bits == 32:
        fmt_name, block_dim, block_bytes, is_srgb, channels = ("rgba8_unorm", 1, 4, False, 4)
        supported = True
    else:
        fmt_name = f"uncompressed_{rgb_bits}b"
        supported = False

    payload_bytes = len(data) - hdr_bytes
    expected = _expected_mip_chain_bytes(w, h, mip_count, block_dim, block_bytes) if supported else 0
    return ParsedDds(
        width=w,
        height=h,
        mip_count=mip_count,
        fmt_name=fmt_name,
        block_dim=block_dim,
        block_bytes=block_bytes,
        is_srgb=is_srgb,
        channels=channels,
        header_bytes=hdr_bytes,
        payload_bytes=payload_bytes,
        expected_payload_bytes=expected,
        supported=supported,
    )


def _decode_dds_mip0_rgba(path: Path, parsed: ParsedDds) -> np.ndarray | None:
    """Decode mip 0 of common DDS formats (BC1/BC3/BC4/BC5/RGBA8) for lightweight pixel sanity checks."""
    if not parsed.supported or parsed.payload_bytes < dds_codec.mip_byte_size(
        parsed.width, parsed.height, parsed.block_dim, parsed.block_bytes
    ):
        return None
    base = parsed.fmt_name.split("_")[0]
    if base not in ("bc1", "bc3", "bc4", "bc5", "rgba8", "bgra8"):
        return None
    mip0_sz = dds_codec.mip_byte_size(parsed.width, parsed.height, parsed.block_dim, parsed.block_bytes)
    with path.open("rb") as fp:
        fp.seek(parsed.header_bytes)
        raw = fp.read(mip0_sz)
    if len(raw) < mip0_sz:
        return None
    if base == "bc1":
        return mibl_thumb.decode_bc1(raw, parsed.width, parsed.height)
    if base == "bc3":
        return mibl_thumb.decode_bc3(raw, parsed.width, parsed.height)
    if base == "bc4":
        return mibl_thumb.decode_bc4(raw, parsed.width, parsed.height)
    if base == "bc5":
        return mibl_thumb.decode_bc5(raw, parsed.width, parsed.height)
    arr = np.frombuffer(raw[: parsed.width * parsed.height * 4], dtype=np.uint8).reshape(parsed.height, parsed.width, 4).copy()
    if base == "bgra8":
        arr = arr[:, :, [2, 1, 0, 3]]
    return arr


def _infer_channel_kind(name: str, orig_fmt: str = "") -> str:
    """Return canonical channel kind: normal | alpha_mask | linear_data | albedo | unknown."""
    up = name.upper()
    fup = orig_fmt.upper()
    if any(k in up for k in ("_NRM", "_NORM", "NORMAL")) or fup.startswith("RGTC2"):
        return "normal"
    if fup.startswith("RGTC1"):
        return "alpha_mask"
    if any(k in up for k in ("_ALP", "_ALPHA", "OPACITY", "CUTOUT")):
        # If dictionary confirms vanilla is multi-channel (e.g. RGBA_DXT1 cloud maps),
        # do NOT advise single-channel BC4_UNORM (sampling .g/.b would return 0).
        if fup and not fup.startswith(("RGTC1", "R8", "BC4")):
            return "linear_data"
        return "alpha_mask"
    if any(k in up for k in ("_GLS", "_GLOSS", "_RGH", "_ROUGH", "_MTL", "_MET", "_METAL", "_AO", "_OCC", "_MSK", "_MASK", "_PRM", "_GLO_MSK")):
        return "linear_data"
    if re.fullmatch(r"TEMP\d+", up):
        return "linear_data"
    if any(k in up for k in ("_COL", "ALBEDO", "DIFF", "BASECOLOR", "_GLO_COL")):
        return "albedo"
    return "unknown"


def _is_pow2(v: int) -> bool:
    return v > 0 and (v & (v - 1)) == 0


def _status_from_issues(issues: list[dict]) -> str:
    if any(x["level"] == "fail" for x in issues):
        return "fail"
    if any(x["level"] == "warn" for x in issues):
        return "warn"
    return "pass"


def _load_hash_dict(dict_path: Path | None) -> dict[str, dict]:
    if not dict_path or not dict_path.exists():
        return {}
    try:
        raw = json.loads(dict_path.read_text(encoding="utf-8"))
        return raw.get("hashes", raw) if isinstance(raw, dict) else {}
    except Exception:
        return {}


def validate_pack(
    pack_dir: Path,
    *,
    hash_dict: dict[str, dict] | None = None,
    dict_path: Path | None = None,
    is_root_loose: bool = False,
) -> dict:
    """
    Run the 6-item XC2 PBR Texture Pack Spec audit on a pack folder.
    Returns a structured JSON-serializable report with bilingual titles, summaries & per-file issues.
    """
    pack_dir = Path(pack_dir)
    if not pack_dir.exists() or not pack_dir.is_dir():
        return {
            "ok": False,
            "error": f"Pack directory not found: {pack_dir}",
            "pack_dir": str(pack_dir),
            "checks": [],
        }

    if hash_dict is None:
        hash_dict = _load_hash_dict(dict_path)

    # Collect texture files (for root loose mode, do not recurse into pack subfolders)
    if is_root_loose:
        tex_files = sorted(p for p in pack_dir.iterdir() if p.is_file() and p.suffix.lower() in (".dds", ".png"))
    else:
        tex_files = sorted(p for p in pack_dir.rglob("*") if p.is_file() and p.suffix.lower() in (".dds", ".png"))

    pack_name = "(root loose)" if is_root_loose else pack_dir.name
    pjson = pack_dir / "pack.json"

    c1_issues: list[dict] = []
    c2_issues: list[dict] = []
    c3_issues: list[dict] = []
    c4_issues: list[dict] = []
    c5_issues: list[dict] = []
    c6_issues: list[dict] = []

    # --- Check 1: pack.json & 16-hex naming ---
    if not is_root_loose:
        if not pjson.exists():
            c1_issues.append({
                "level": "warn",
                "file": "pack.json",
                "msg_en": "Missing pack.json (optional, but recommended for name/version/author metadata in Launcher).",
                "msg_zh": "缺少 pack.json（可选，但建议补充 name/version/author 以便在启动器中正常显示信息）。",
            })
        else:
            try:
                meta = json.loads(pjson.read_text(encoding="utf-8"))
                if not isinstance(meta, dict):
                    raise ValueError("pack.json root must be a JSON object")
                if meta.get("name"):
                    pack_name = str(meta["name"])
                else:
                    c1_issues.append({
                        "level": "warn",
                        "file": "pack.json",
                        "msg_en": "pack.json is missing a 'name' field.",
                        "msg_zh": "pack.json 缺少 'name' 字段。",
                    })
            except Exception as exc:
                c1_issues.append({
                    "level": "fail",
                    "file": "pack.json",
                    "msg_en": f"Invalid JSON in pack.json: {exc}",
                    "msg_zh": f"pack.json JSON 语法错误：{exc}",
                })

    if not tex_files:
        c1_issues.append({
            "level": "warn",
            "file": ".",
            "msg_en": "No .dds or .png texture files found in this folder.",
            "msg_zh": "目录下未找到任何 .dds 或 .png 贴图文件。",
        })

    hash_to_files: dict[str, list[str]] = {}
    dds_count = 0
    png_count = 0
    est_vram_bytes = 0
    checked_pixel_count = 0
    present_hashes: set[str] = set()

    for fp in tex_files:
        rel = fp.name if is_root_loose else str(fp.relative_to(pack_dir)).replace("\\", "/")
        ext = fp.suffix.lower()
        m = HEX16_RE.match(fp.stem)
        tex_hash = m.group(1).lower() if m else ""
        if not tex_hash:
            c1_issues.append({
                "level": "warn",
                "file": rel,
                "msg_en": "Filename does not start with 16 hex chars (runtime T3 loader will ignore this file).",
                "msg_zh": "文件名未以 16 位十六进制哈希开头（运行时 T3 加载器将忽略此文件）。",
            })
        else:
            present_hashes.add(tex_hash)
            hash_to_files.setdefault(tex_hash, []).append(rel)

        dinfo = hash_dict.get(tex_hash, {}) if (tex_hash and hash_dict) else {}
        asset_name = str(dinfo.get("name", ""))
        orig_fmt = str(dinfo.get("fmt", ""))
        kind = _infer_channel_kind(asset_name or fp.stem, orig_fmt)

        if ext == ".png":
            png_count += 1
            try:
                with Image.open(fp) as im:
                    w, h = im.size
                    rgba = np.array(im.convert("RGBA"), dtype=np.uint8)
            except Exception as exc:
                c2_issues.append({
                    "level": "fail",
                    "file": rel,
                    "msg_en": f"Corrupt or unreadable PNG: {exc}",
                    "msg_zh": f"PNG 文件损坏或无法读取：{exc}",
                })
                continue

            est_vram_bytes += int(w * h * 4 * 4 // 3)
            c2_issues.append({
                "level": "warn",
                "file": rel,
                "msg_en": f"Uncompressed PNG ({w}x{h}) uses ~4x VRAM & CPU decode; convert to pre-mipped DDS for release.",
                "msg_zh": f"未压缩 PNG（{w}×{h}）需 CPU 解码且占约 4 倍显存，正式发布建议转为带 Mipmap 的 DDS。",
            })
            if not _is_pow2(w) or not _is_pow2(h):
                c3_issues.append({
                    "level": "warn",
                    "file": rel,
                    "msg_en": f"Non-power-of-two dimensions ({w}x{h}); prefer power-of-two (e.g. 1024x1024, 2048x2048).",
                    "msg_zh": f"尺寸非 2 的幂次（{w}×{h}），建议使用 2 的幂次（如 1024×1024、2048×2048）。",
                })
            if max(w, h) > 4096:
                c3_issues.append({
                    "level": "warn",
                    "file": rel,
                    "msg_en": f"Resolution {w}x{h} exceeds 4096; may cause heavy VRAM pressure.",
                    "msg_zh": f"分辨率 {w}×{h} 超过 4096，可能导致较高显存压力。",
                })

            checked_pixel_count += 1
            _audit_pixels(rel, rgba, kind, c5_issues)
            continue

        # --- .dds file ---
        dds_count += 1
        p = parse_dds_detailed(fp)
        if not p.supported:
            c2_issues.append({
                "level": "fail",
                "file": rel,
                "msg_en": f"Unsupported or invalid DDS ({p.fmt_name}): {p.error or 'format not supported by T3 runtime'}",
                "msg_zh": f"不支持或损坏的 DDS（{p.fmt_name}）：{p.error or 'T3 运行时不支持该格式'}",
            })
            continue

        est_vram_bytes += p.payload_bytes
        if p.payload_bytes < p.expected_payload_bytes:
            c2_issues.append({
                "level": "fail",
                "file": rel,
                "msg_en": f"Truncated DDS payload: got {p.payload_bytes} B, expected {p.expected_payload_bytes} B for {p.width}x{p.height} {p.fmt_name} ({p.mip_count} mips).",
                "msg_zh": f"DDS 载荷被截断：实际 {p.payload_bytes} B，期望 {p.expected_payload_bytes} B（{p.width}×{p.height} {p.fmt_name}，{p.mip_count} 层 mip）。",
            })

        # --- Check 3: dimensions, 4x4 alignment, mipmaps ---
        if p.block_dim > 1 and ((p.width % p.block_dim) != 0 or (p.height % p.block_dim) != 0):
            c3_issues.append({
                "level": "fail",
                "file": rel,
                "msg_en": f"Block-compressed {p.fmt_name} dimensions ({p.width}x{p.height}) are not multiples of 4.",
                "msg_zh": f"块压缩格式 {p.fmt_name} 的尺寸（{p.width}×{p.height}）不是 4 的倍数。",
            })
        elif not _is_pow2(p.width) or not _is_pow2(p.height):
            c3_issues.append({
                "level": "warn",
                "file": rel,
                "msg_en": f"Non-power-of-two dimensions ({p.width}x{p.height}).",
                "msg_zh": f"尺寸非 2 的幂次（{p.width}×{p.height}）。",
            })
        if max(p.width, p.height) > 4096:
            c3_issues.append({
                "level": "warn",
                "file": rel,
                "msg_en": f"Resolution {p.width}x{p.height} exceeds 4096; may cause VRAM pressure.",
                "msg_zh": f"分辨率 {p.width}×{p.height} 超过 4096，可能造成显存压力。",
            })

        full_mips = int(math.floor(math.log2(max(p.width, p.height)))) + 1
        if max(p.width, p.height) >= 256 and p.mip_count <= 1:
            c3_issues.append({
                "level": "fail",
                "file": rel,
                "msg_en": f"Missing mipmap chain (mip_count=1 for {p.width}x{p.height}); will cause severe shimmering in-game.",
                "msg_zh": f"缺少 Mipmap 链（{p.width}×{p.height} 仅 1 层），游戏远处会产生严重闪烁与摩尔纹。",
            })
        elif max(p.width, p.height) >= 256 and p.mip_count < full_mips - 1:
            c3_issues.append({
                "level": "warn",
                "file": rel,
                "msg_en": f"Partial mipmap chain ({p.mip_count}/{full_mips} mips for {p.width}x{p.height}).",
                "msg_zh": f"Mipmap 链不完整（当前 {p.mip_count}/{full_mips} 层，尺寸 {p.width}×{p.height}）。",
            })

        # --- Check 4: format & color space match ---
        base_fmt = p.fmt_name.split("_")[0]
        orig_up = orig_fmt.upper()
        if kind == "normal":
            if base_fmt == "bc5" and orig_up and not orig_up.startswith("RGTC2"):
                c4_issues.append({
                    "level": "fail",
                    "file": rel,
                    "msg_en": f"BC5_UNORM used for RGB normal ({orig_fmt}); shader may sample .xyz directly -> use BC7_UNORM or BC1_UNORM.",
                    "msg_zh": f"原版法线为 RGB 格式（{orig_fmt}），但替换包使用了 2 通道 BC5_UNORM（若 Shader 直接读 .xyz 会异常发蓝/发黑），请改用 BC7_UNORM。",
                })
            if p.is_srgb:
                c4_issues.append({
                    "level": "warn",
                    "file": rel,
                    "msg_en": f"Normal map tagged sRGB ({p.fmt_name}); should be linear UNORM.",
                    "msg_zh": f"法线贴图被标记为 sRGB（{p.fmt_name}），应使用线性 UNORM。",
                })
        elif kind == "alpha_mask":
            if base_fmt not in ("bc4",):
                c4_issues.append({
                    "level": "warn",
                    "file": rel,
                    "msg_en": f"Single-channel cutout/Early-Z mask uses {p.fmt_name}; BC4_UNORM saves 50-75% VRAM.",
                    "msg_zh": f"单通道镂空/Early-Z 蒙版使用了 {p.fmt_name}，改用 BC4_UNORM 可节省 50%-75% 显存。",
                })
            if p.is_srgb:
                c4_issues.append({
                    "level": "warn",
                    "file": rel,
                    "msg_en": f"Mask texture tagged sRGB ({p.fmt_name}); should be linear UNORM.",
                    "msg_zh": f"蒙版贴图被标记为 sRGB（{p.fmt_name}），应使用线性 UNORM。",
                })
        elif kind == "linear_data":
            if p.is_srgb:
                c4_issues.append({
                    "level": "warn",
                    "file": rel,
                    "msg_en": f"Linear data map (Gloss/AO/Metallic/Mask) tagged sRGB ({p.fmt_name}); should be UNORM.",
                    "msg_zh": f"线性参数贴图（光泽/AO/金属度/蒙版）被标记为 sRGB（{p.fmt_name}），应使用 UNORM。",
                })
        elif kind == "albedo":
            if not p.is_srgb and not p.fmt_name.endswith("_typeless"):
                c4_issues.append({
                    "level": "warn",
                    "file": rel,
                    "msg_en": f"Albedo tagged {p.fmt_name} (UNORM); runtime inherits sRGB from XC2, but BC7_SRGB is cleaner.",
                    "msg_zh": f"颜色贴图标记为 {p.fmt_name}（UNORM）；运行时虽会自动继承原版 sRGB，但建议规范导出为 BC7_SRGB。",
                })

        # --- Check 5: lightweight pixel audit for decodable DDS ---
        if kind in ("normal", "alpha_mask", "albedo"):
            rgba = _decode_dds_mip0_rgba(fp, p)
            if rgba is not None:
                checked_pixel_count += 1
                _audit_pixels(rel, rgba, kind, c5_issues)

    # Duplicate hashes inside same pack
    for h, flist in sorted(hash_to_files.items()):
        if len(flist) > 1:
            c1_issues.append({
                "level": "warn",
                "file": ", ".join(flist),
                "msg_en": f"Duplicate hash {h} appears {len(flist)} times in the same pack.",
                "msg_zh": f"同一材质包内存在重复哈希 {h}（共 {len(flist)} 个文件）。",
            })

    # --- Check 6: dictionary existence, cross-map impact & Early-Z pairing ---
    if hash_dict:
        # Build quick lookup from asset_name -> hash for Early-Z pairing check
        name_to_hash: dict[str, str] = {}
        for h, info in hash_dict.items():
            nm = str(info.get("name", "")).upper()
            if nm:
                name_to_hash[nm] = h

        unknown_cnt = 0
        shared_cnt = 0
        for h in sorted(present_hashes):
            info = hash_dict.get(h)
            if not info:
                unknown_cnt += 1
                c6_issues.append({
                    "level": "warn",
                    "file": hash_to_files[h][0],
                    "msg_en": f"Hash {h} not found in local XC2 all-map hash_dict.json (typo, wrong game, or unindexed DLC).",
                    "msg_zh": f"哈希 {h} 未在本机 XC2 全图字典中命中（可能拼写错误、非 XC2 资产或未索引资源）。",
                })
                continue
            maps = info.get("maps", [])
            if len(maps) >= 4:
                shared_cnt += 1
                c6_issues.append({
                    "level": "info",
                    "file": hash_to_files[h][0],
                    "msg_en": f"Global shared texture ({info.get('name', '?')}) affects {len(maps)} maps.",
                    "msg_zh": f"全局共享贴图（{info.get('name', '?')}），将同时影响 {len(maps)} 张地图。",
                })
            nm_up = str(info.get("name", "")).upper()
            if nm_up.endswith("_COL"):
                alp_cand = nm_up[:-4] + "_ALP"
                alp_hash = name_to_hash.get(alp_cand)
                if alp_hash and alp_hash not in present_hashes:
                    alp_fmt = str(hash_dict.get(alp_hash, {}).get("fmt", "")).upper()
                    if alp_fmt.startswith("RGTC1"):
                        c6_issues.append({
                            "level": "warn",
                            "file": hash_to_files[h][0],
                            "msg_en": f"Replaced {info.get('name')} without its paired Early-Z cutout mask {alp_cand} ({alp_hash}); foliage silhouettes may mismatch.",
                            "msg_zh": f"替换了 {info.get('name')} 但未成套包含其 Early-Z 镂空蒙版 {alp_cand}（{alp_hash}），植被剪影可能错位。",
                        })
                    else:
                        c6_issues.append({
                            "level": "warn",
                            "file": hash_to_files[h][0],
                            "msg_en": f"Replaced {info.get('name')} without its paired alpha texture {alp_cand} ({alp_hash}); verify transparency alignment in-game.",
                            "msg_zh": f"替换了 {info.get('name')} 但未成套包含配对透明贴图 {alp_cand}（{alp_hash}），请在游戏内确认透明边缘是否对齐。",
                        })
        c6_summary_en = (
            f"Checked {len(present_hashes)} hash(es) against XC2 index ({unknown_cnt} unknown, {shared_cnt} global-shared)."
        )
        c6_summary_zh = (
            f"已对照 XC2 全图字典校验 {len(present_hashes)} 个哈希（{unknown_cnt} 个未命中，{shared_cnt} 个全局共享）。"
        )
    else:
        c6_summary_en = "Local hash_dict.json not loaded: skipped dictionary & Early-Z pairing audit (pass --dict to enable)."
        c6_summary_zh = "未加载本机 hash_dict.json，已跳过字典命中与 Early-Z 成套校验（可传 --dict 或先建索引启用）。"

    checks = [
        {
            "id": "naming_manifest",
            "title_en": "1. 16-Hex Naming & pack.json",
            "title_zh": "1. 16 位哈希命名与 pack.json",
            "status": _status_from_issues(c1_issues),
            "summary_en": f"{len(present_hashes)} valid 16-hex hash(es) across {len(tex_files)} texture file(s).",
            "summary_zh": f"共扫描 {len(tex_files)} 个贴图文件，识别出 {len(present_hashes)} 个有效 16 位哈希。",
            "issues": c1_issues,
        },
        {
            "id": "dds_integrity",
            "title_en": "2. DDS Header, Format & Payload Integrity",
            "title_zh": "2. DDS 头部、格式与载荷完整性",
            "status": _status_from_issues(c2_issues),
            "summary_en": f"{dds_count} DDS + {png_count} PNG file(s), estimated VRAM {est_vram_bytes / (1024 * 1024):.1f} MB.",
            "summary_zh": f"共 {dds_count} 张 DDS、{png_count} 张 PNG，估算显存占用 {est_vram_bytes / (1024 * 1024):.1f} MB。",
            "issues": c2_issues,
        },
        {
            "id": "dimensions_mipmaps",
            "title_en": "3. Dimensions, 4x4 Alignment & Mipmaps",
            "title_zh": "3. 分辨率、4×4 块对齐与 Mipmap 链",
            "status": _status_from_issues(c3_issues),
            "summary_en": "All DDS dimensions, block alignments, and mipmap chains look healthy." if not c3_issues else f"{len(c3_issues)} dimension/mipmap issue(s) found.",
            "summary_zh": "所有贴图尺寸、4×4 对齐与 Mipmap 链均正常。" if not c3_issues else f"发现 {len(c3_issues)} 项尺寸或 Mipmap 问题。",
            "issues": c3_issues,
        },
        {
            "id": "format_colorspace",
            "title_en": "4. Channel Format & sRGB / UNORM Match",
            "title_zh": "4. 通道压缩格式与 sRGB/UNORM 匹配",
            "status": _status_from_issues(c4_issues),
            "summary_en": "Channel formats and color spaces match XC2 conventions." if not c4_issues else f"{len(c4_issues)} format/colorspace advisory(ies).",
            "summary_zh": "通道压缩格式与色彩空间均符合 XC2 约定。" if not c4_issues else f"发现 {len(c4_issues)} 项格式/色彩空间建议或错误。",
            "issues": c4_issues,
        },
        {
            "id": "channel_semantics",
            "title_en": "5. Normal Orientation & Mask Pixel Sanity",
            "title_zh": "5. 法线朝向与蒙版像素健康抽检",
            "status": _status_from_issues(c5_issues),
            "summary_en": f"Pixel-audited {checked_pixel_count} decodable texture(s) (BC7 opaque skipped offline)." if not c5_issues else f"Audited {checked_pixel_count} texture(s), {len(c5_issues)} pixel anomaly(ies).",
            "summary_zh": f"已抽检 {checked_pixel_count} 张可离线解码贴图（BC7 跳过离线像素解包）。" if not c5_issues else f"抽检 {checked_pixel_count} 张贴图，发现 {len(c5_issues)} 项像素异常。",
            "issues": c5_issues,
        },
        {
            "id": "dict_pairing",
            "title_en": "6. XC2 Hash Dictionary & Early-Z Pairing",
            "title_zh": "6. XC2 全图字典命中与 Early-Z 成套校验",
            "status": _status_from_issues(c6_issues),
            "summary_en": c6_summary_en,
            "summary_zh": c6_summary_zh,
            "issues": c6_issues,
        },
    ]

    pass_cnt = sum(1 for c in checks if c["status"] == "pass")
    warn_cnt = sum(1 for c in checks if c["status"] == "warn")
    fail_cnt = sum(1 for c in checks if c["status"] == "fail")

    return {
        "ok": True,
        "pack_dir": str(pack_dir),
        "pack_name": pack_name,
        "summary": {
            "files": len(tex_files),
            "dds": dds_count,
            "png": png_count,
            "hashes": len(present_hashes),
            "est_vram_mb": round(est_vram_bytes / (1024 * 1024), 2),
            "pass": pass_cnt,
            "warn": warn_cnt,
            "fail": fail_cnt,
        },
        "checks": checks,
    }


def _audit_pixels(rel: str, rgba: np.ndarray, kind: str, issues: list[dict]) -> None:
    """Lightweight pixel sanity checks on mip 0 RGBA uint8 array."""
    # Subsample large images for instant audit (<5 ms)
    h, w, _ = rgba.shape
    step = max(1, min(h, w) // 256)
    sub = rgba[::step, ::step, :].astype(np.float32)

    if kind == "normal":
        b_mean = float(sub[:, :, 2].mean())
        if b_mean < 140.0:
            issues.append({
                "level": "fail",
                "file": rel,
                "msg_en": f"Normal map blue (Z) channel mean is {b_mean:.0f}/255 (<140); expected tangent-space Z pointing +Z (~220-255).",
                "msg_zh": f"法线贴图蓝（Z）通道均值仅 {b_mean:.0f}/255（<140）；切线空间法线 Z 通道应朝向 +Z（约 220-255）。",
            })
        elif b_mean < 185.0:
            issues.append({
                "level": "warn",
                "file": rel,
                "msg_en": f"Normal map blue (Z) channel mean is low ({b_mean:.0f}/255); double-check it is tangent-space OpenGL (+Y).",
                "msg_zh": f"法线贴图蓝（Z）通道均值偏低（{b_mean:.0f}/255），请确认是切线空间 OpenGL (+Y) 法线。",
            })
    elif kind == "alpha_mask":
        r = sub[:, :, 0]
        if float(r.max()) < 8.0:
            issues.append({
                "level": "fail",
                "file": rel,
                "msg_en": "Cutout/Early-Z mask is completely black (max<8); mesh will become completely invisible in-game!",
                "msg_zh": "镂空/Early-Z 蒙版全黑（max<8），会导致模型在游戏中完全隐身！",
            })
        elif float(r.min()) > 248.0:
            issues.append({
                "level": "warn",
                "file": rel,
                "msg_en": "Cutout/Early-Z mask is solid white (min>248); no cutout transparency will occur.",
                "msg_zh": "镂空/Early-Z 蒙版全白（min>248），不会产生任何镂空透明效果。",
            })
    elif kind == "albedo":
        lum = float((0.2126 * sub[:, :, 0] + 0.7152 * sub[:, :, 1] + 0.0722 * sub[:, :, 2]).mean()) / 255.0
        if lum < 0.03:
            issues.append({
                "level": "warn",
                "file": rel,
                "msg_en": f"Albedo is nearly pitch black (mean luma {lum:.3f}); check export gamma/masking.",
                "msg_zh": f"颜色贴图几乎全黑（平均亮度 {lum:.3f}），请检查导出色彩空间或通道遮罩。",
            })
        elif lum > 0.96:
            issues.append({
                "level": "warn",
                "file": rel,
                "msg_en": f"Albedo is nearly blown-out white (mean luma {lum:.3f}); physically plausible albedo stays below ~0.85.",
                "msg_zh": f"颜色贴图几乎过曝全白（平均亮度 {lum:.3f}），PBR 物理合理反照率通常应低于 ~0.85。",
            })


def _safe_slug(text: str, fallback: str = "asset") -> str:
    s = re.sub(r"[^A-Za-z0-9._-]+", "_", text or "").strip("_.-")
    return s[:48] if s else fallback


def export_reference_kit(
    textures: list[dict],
    out_dir: Path,
    *,
    ard_extractor: mibl_thumb.ArdThumbnailExtractor | None = None,
    hash_dict: dict[str, dict] | None = None,
    export_dir: Path | None = None,
    kit_title: str = "XC2 Reference Kit",
    map_res: str = "",
) -> dict:
    """
    Export full-resolution vanilla PNG reference textures (decoded directly from local bf2.ard,
    falling back to work/tex_export/ if present) plus `manifest.json`, `README.txt`, and a
    ready-to-use `pack_template/pack.json` for Substance Painter / Blender / Photoshop authors.
    """
    out_dir = Path(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    hash_dict = hash_dict or {}

    exported: list[dict] = []
    skipped: list[dict] = []

    for idx, t in enumerate(textures):
        th = str(t.get("hash", "")).lower().strip()
        if not re.fullmatch(r"[0-9a-f]{16}", th):
            continue
        dinfo = hash_dict.get(th, {})
        asset_name = str(t.get("asset_name") or dinfo.get("name") or f"tex_{idx}")
        if asset_name == "?":
            asset_name = f"tex_{idx}"
        slot = str(t.get("slot") or f"s{idx}")
        orig_fmt = str(t.get("orig_fmt") or dinfo.get("fmt") or "?")
        role = str(t.get("role") or _infer_channel_kind(asset_name, orig_fmt))
        rec_fmt = str(t.get("rec_fmt") or ("BC4_UNORM" if _infer_channel_kind(asset_name, orig_fmt) == "alpha_mask" else ("BC5_UNORM" if orig_fmt.upper().startswith("RGTC2") else ("BC7_SRGB" if _infer_channel_kind(asset_name, orig_fmt) == "albedo" else "BC7_UNORM"))))
        source = str(t.get("source") or dinfo.get("source") or "")

        rgba: np.ndarray | None = None
        src_used = ""
        if ard_extractor and source and ard_extractor.available():
            try:
                mibl = ard_extractor._extract_mibl_by_source(source)
                if mibl:
                    rgba = mibl_thumb.decode_mibl_to_rgba(mibl)
                    if rgba is not None:
                        src_used = f"bf2.ard ({source})"
            except Exception:
                rgba = None

        if rgba is None and export_dir and Path(export_dir).exists():
            cands = sorted(Path(export_dir).glob(f"{th}_*.png"))
            if cands:
                try:
                    with Image.open(cands[-1]) as im:
                        rgba = np.array(im.convert("RGBA"), dtype=np.uint8)
                        src_used = f"tex_export ({cands[-1].name})"
                except Exception:
                    rgba = None

        slug_name = _safe_slug(asset_name, f"tex_{idx}")
        slug_role = _safe_slug(role.lower().replace(" ", "_"), "ch")
        target_dds = f"{th}_{slug_name}.dds"

        if rgba is None:
            skipped.append({
                "hash": th,
                "asset_name": asset_name,
                "reason": "Unable to decode from bf2.ard (missing romfs/source or unsupported Mibl format)",
            })
            continue

        h, w, _ = rgba.shape
        out_png_name = f"{slot}_{th}_{slug_name}_{slug_role}.png"
        out_png = out_dir / out_png_name
        Image.fromarray(rgba, "RGBA").save(out_png, format="PNG")

        exported.append({
            "slot": slot,
            "hash": th,
            "asset_name": asset_name,
            "width": w,
            "height": h,
            "orig_fmt": orig_fmt,
            "role": role,
            "recommended_dds_fmt": rec_fmt,
            "is_srgb": rec_fmt.upper().endswith("SRGB"),
            "normal_convention": "OpenGL (+Y up)" if "normal" in role.lower() else "",
            "reference_png": out_png_name,
            "target_override_dds": target_dds,
            "decoded_from": src_used,
            "maps": list(t.get("maps") or dinfo.get("maps") or []),
            "models": list(t.get("models") or dinfo.get("models") or []),
        })

    manifest = {
        "schema": "xc2_pbr_reference_kit_v1",
        "title": kit_title,
        "map_res": map_res,
        "generated_at": time.strftime("%Y-%m-%d %H:%M:%S"),
        "exported_count": len(exported),
        "skipped_count": len(skipped),
        "textures": exported,
        "skipped": skipped,
    }
    (out_dir / "manifest.json").write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

    pack_tpl_dir = out_dir / "pack_template"
    pack_tpl_dir.mkdir(exist_ok=True)
    pack_tpl = {
        "name": f"{kit_title} 2K Override",
        "version": "1.0.0",
        "author": "YourName",
        "enabled": True,
        "priority": 10,
        "map_res": map_res,
        "description": "Custom PBR texture pack authored from XC2 vanilla reference kit.",
    }
    (pack_tpl_dir / "pack.json").write_text(json.dumps(pack_tpl, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

    # Bilingual README.txt for Substance / Blender / Photoshop creators
    lines = [
        f"XC2 Vanilla Reference Kit: {kit_title}",
        "=" * 72,
        "",
        "[EN] How to use this kit:",
        "  1. Open the exported vanilla PNGs below in Substance 3D Painter, Blender, or Photoshop.",
        "  2. Author your replacement maps keeping XC2 conventions:",
        "     - Normal Maps: OpenGL (+Y up). If exporting from Substance/Skyrim DX (-Y), flip the Green channel!",
        "     - Albedo: sRGB -> encode as BC7_SRGB (with full mipmap chain).",
        "     - Gloss / Roughness / AO / Metallic / Mask: Linear -> encode as BC7_UNORM (or BC4_UNORM for single-channel masks).",
        "     - Early-Z Cutout Mask (_ALP / RGTC1): BC4_UNORM, must match Albedo silhouette!",
        "  3. Name each finished DDS using the exact `target_override_dds` below and place them into:",
        "     tex_override/<your_pack_name>/  (copy pack_template/pack.json alongside them).",
        "  4. Run Spec validation before sharing:",
        "     python tools/pbr/pack_spec.py validate tex_override/<your_pack_name>",
        "",
        "[中文] 本参考套件使用说明：",
        "  1. 直接将下方导出的原版全分辨率 PNG 导入 Substance 3D Painter、Blender 或 Photoshop 作为参照底图。",
        "  2. 制作替换贴图时请遵守 XC2 引擎约定：",
        "     - 法线贴图：OpenGL (+Y 朝上)。若从 Substance DirectX 或老滚5 迁移，务必翻转绿 (G) 通道！",
        "     - 颜色贴图 (Albedo)：sRGB -> 导出为带完整 Mipmap 链的 BC7_SRGB。",
        "     - 光泽度 / 粗糙度 / AO / 金属度 / 蒙版：线性空间 -> 导出为 BC7_UNORM（单通道蒙版用 BC4_UNORM）。",
        "     - Early-Z 镂空蒙版 (_ALP / RGTC1)：BC4_UNORM，必须与颜色贴图轮廓成套替换！",
        "  3. 将成品 DDS 按下方 `target_override_dds` 精确命名，放入 `tex_override/<你的包名>/`（可复制 pack_template/pack.json）。",
        "  4. 发布前运行 6 项 Spec 自动体检：",
        "     python tools/pbr/pack_spec.py validate tex_override/<你的包名>",
        "",
        "Exported Textures / 已导出贴图清单:",
        "-" * 72,
    ]
    for e in exported:
        lines.append(
            f"  [{e['slot']}] {e['reference_png']}  ({e['width']}x{e['height']}, orig={e['orig_fmt']})\n"
            f"       Role: {e['role']}  |  Target: {e['target_override_dds']}  |  Rec DDS: {e['recommended_dds_fmt']}"
        )
    if skipped:
        lines.append("")
        lines.append("Skipped / 未能解码:")
        for s in skipped:
            lines.append(f"  - {s['hash']} ({s['asset_name']}): {s['reason']}")
    (out_dir / "README.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")

    return {
        "ok": len(exported) > 0,
        "out_dir": str(out_dir),
        "exported_count": len(exported),
        "skipped_count": len(skipped),
        "exported": exported,
        "skipped": skipped,
    }


def _print_validate_report(rep: dict) -> None:
    if not rep.get("ok"):
        print(f"ERROR: {rep.get('error', 'validation failed')}")
        return
    s = rep["summary"]
    print(f"XC2 PBR Spec Audit: {rep['pack_name']} ({rep['pack_dir']})")
    print(
        f"Files: {s['files']} ({s['dds']} DDS, {s['png']} PNG) | Hashes: {s['hashes']} | "
        f"Est. VRAM: {s['est_vram_mb']:.2f} MB | PASS={s['pass']} WARN={s['warn']} FAIL={s['fail']}"
    )
    print("-" * 76)
    tag = {"pass": "[PASS]", "warn": "[WARN]", "fail": "[FAIL]"}
    for c in rep["checks"]:
        print(f"{tag.get(c['status'], '[????]')} {c['title_en']}")
        print(f"       {c['summary_en']}")
        for iss in c["issues"][:20]:
            print(f"         - ({iss['level'].upper()}) {iss['file']}: {iss['msg_en']}")
        if len(c["issues"]) > 20:
            print(f"         ... and {len(c['issues']) - 20} more issue(s)")


def main() -> int:
    ap = argparse.ArgumentParser(description="XC2 PBR Texture Pack Spec Validator & Vanilla Reference Kit Exporter")
    sub = ap.add_subparsers(dest="cmd", required=True)

    p_val = sub.add_parser("validate", help="Run the 6-item XC2 PBR Spec audit on a texture pack directory")
    p_val.add_argument("pack_dir", help="Path to a texture pack folder inside tex_override/")
    p_val.add_argument("--dict", dest="dict_path", default="", help="Optional hash_dict.json path for hash & Early-Z checks")
    p_val.add_argument("--json", action="store_true", help="Output machine-readable JSON")

    p_exp = sub.add_parser("export-ref", help="Export full-res vanilla PNG reference kit for one or more 16-hex hashes")
    p_exp.add_argument("hashes", nargs="+", help="One or more 16-hex texture hashes")
    p_exp.add_argument("-o", "--out-dir", required=True, help="Destination directory for the reference kit")
    p_exp.add_argument("--dict", dest="dict_path", default="", help="Path to hash_dict.json")
    p_exp.add_argument("--romfs", default="", help="Path to romfs directory containing bf2.arh + bf2.ard")
    p_exp.add_argument("--title", default="XC2 Reference Kit", help="Kit title for manifest/README")

    args = ap.parse_args()
    default_dict = layout.SCAN_DIR / "hash_dict.json"

    if args.cmd == "validate":
        dp = Path(args.dict_path) if args.dict_path else (default_dict if default_dict.exists() else None)
        rep = validate_pack(Path(args.pack_dir), dict_path=dp)
        if args.json:
            print(json.dumps(rep, indent=2, ensure_ascii=False))
        else:
            _print_validate_report(rep)
        if not rep.get("ok") or rep.get("summary", {}).get("fail", 0) > 0:
            return 1
        return 0

    if args.cmd == "export-ref":
        dp = Path(args.dict_path) if args.dict_path else default_dict
        hdict = _load_hash_dict(dp)
        romfs = Path(args.romfs) if args.romfs else build_hash_dict.detect_default_romfs()
        ard = mibl_thumb.ArdThumbnailExtractor(romfs, layout.SCAN_DIR / "thumbs")
        texs = [{"hash": h.lower(), "slot": f"t{i}"} for i, h in enumerate(args.hashes)]
        try:
            res = export_reference_kit(
                texs,
                Path(args.out_dir),
                ard_extractor=ard,
                hash_dict=hdict,
                export_dir=layout.EXPORT_DIR,
                kit_title=args.title,
            )
        finally:
            ard.close()
        print(json.dumps(res, indent=2, ensure_ascii=False))
        return 0 if res.get("ok") else 1

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
