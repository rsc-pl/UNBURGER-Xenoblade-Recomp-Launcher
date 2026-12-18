#!/usr/bin/env python3
"""
XC2 Module C - Offline Texture Content-Hash Dictionary Builder.

Recomputes the exact 64-bit FNV-1a content hash used by nvn_replay.cpp
(`compute_tex_content_hash_raw`) directly from retail Xenoblade 2
`bf2.arh` + `bf2.ard` archives (`.wismhd` / `.wismda` maps and `.wismt` models),
translating 16-char hex hashes into official asset names and material names.

Usage:
  python tools/pbr/build_hash_dict.py --all-maps --include-chars
  python tools/pbr/build_hash_dict.py --maps ma07a ma05a
  python tools/pbr/build_hash_dict.py --maps ma07a ma05a --include-chars --out work/scene_scan/hash_dict.json
  python tools/pbr/build_hash_dict.py --maps ma07a ma05a --check-scan work/scene_scan/ma07a_w12.json
  python tools/pbr/build_hash_dict.py --query 294c8916d7ed41ca
"""
from __future__ import annotations

import argparse
import json
import os
import struct
import sys
import time
import zlib
from pathlib import Path

_PBR_DIR = Path(__file__).resolve().parent
if str(_PBR_DIR) not in sys.path:
    sys.path.insert(0, str(_PBR_DIR))
import pbr_layout as layout  # noqa: E402
import arh_index  # noqa: E402

REPO_ROOT = layout.REPO_ROOT
IS_INSTALLED_LAYOUT = layout.IS_INSTALLED_LAYOUT
INSTALL_ROOT = layout.INSTALL_ROOT
DEFAULT_ROMFS = layout.DEFAULT_ROMFS
DEFAULT_OUT = layout.SCAN_DIR / "hash_dict.json"


def detect_default_romfs() -> Path:
    return layout.detect_default_romfs()

# NVNformat -> (block_w, block_h, bytes_per_block, name)
# Matches third_party/fefw-recomp/runtime/src/gfx/nvn/third_party/nvn/nvn.h
NVN_FMT_INFO: dict[int, tuple[int, int, int, str]] = {
    0x01: (1, 1, 1, "R8"),
    0x02: (1, 1, 1, "R8SN"),
    0x05: (1, 1, 2, "R16F"),
    0x06: (1, 1, 2, "R16"),
    0x0D: (1, 1, 2, "RG8"),
    0x0E: (1, 1, 2, "RG8SN"),
    0x11: (1, 1, 4, "RG16F"),
    0x19: (1, 1, 3, "RGB8"),
    0x25: (1, 1, 4, "RGBA8"),
    0x26: (1, 1, 4, "RGBA8SN"),
    0x29: (1, 1, 8, "RGBA16F"),
    0x37: (1, 1, 4, "RGBX8_SRGB"),
    0x38: (1, 1, 4, "RGBA8_SRGB"),
    0x3F: (1, 1, 4, "R11G11B10F"),
    0x41: (4, 4, 8, "RGB_DXT1"),
    0x42: (4, 4, 8, "RGBA_DXT1"),
    0x43: (4, 4, 16, "RGBA_DXT3"),
    0x44: (4, 4, 16, "RGBA_DXT5"),
    0x45: (4, 4, 8, "RGB_DXT1_SRGB"),
    0x46: (4, 4, 8, "RGBA_DXT1_SRGB"),
    0x47: (4, 4, 16, "RGBA_DXT3_SRGB"),
    0x48: (4, 4, 16, "RGBA_DXT5_SRGB"),
    0x49: (4, 4, 8, "RGTC1_UNORM"),
    0x4A: (4, 4, 8, "RGTC1_SNORM"),
    0x4B: (4, 4, 16, "RGTC2_UNORM"),
    0x4C: (4, 4, 16, "RGTC2_SNORM"),
    0x4D: (4, 4, 16, "BPTC_UNORM"),
    0x4E: (4, 4, 16, "BPTC_UNORM_SRGB"),
    0x4F: (4, 4, 16, "BPTC_SFLOAT"),
    0x50: (4, 4, 16, "BPTC_UFLOAT"),
    0x6D: (1, 1, 4, "RGBX8"),
}

MIBL_MAGIC = 0x4D49424C  # 'LBIM' little-endian
FNV_OFFSET = 14695981039346656037
FNV_PRIME = 1099511628211
MASK64 = (1 << 64) - 1


def tegra_tiled_size_2d(w: int, h: int, levels: int, nvn_fmt: int) -> int:
    """Exact port of tegra::compute_layout() for 2D textures in nvn_texture_layout.cpp."""
    bw, bh, bpb, _ = NVN_FMT_INFO.get(nvn_fmt, (4, 4, 8, "?"))
    blocks_y0 = (h + bh - 1) // bh
    g = 1
    while g < 16 and g * 8 < blocks_y0:
        g <<= 1
    mgy = g
    tiled = 0
    for lvl in range(max(1, levels)):
        lw = max(1, w >> lvl)
        lh = max(1, h >> lvl)
        bx = (lw + bw - 1) // bw
        by = (lh + bh - 1) // bh
        while by <= (mgy >> 1) * 8 and mgy != 1:
            mgy >>= 1
        gobs_x = (bx * bpb + 63) // 64
        rob = gobs_x * mgy * 512
        sl = ((by + 8 * mgy - 1) // (8 * mgy)) * rob
        tiled += sl
    return tiled


def compute_nvn_tex_hash(
    w: int,
    h: int,
    nvn_fmt: int,
    storage_size: int,
    head_bytes: bytes,
    tail_bytes: bytes,
) -> str:
    """Exact port of compute_tex_content_hash_raw() in nvn_replay.cpp."""
    hv = FNV_OFFSET
    for v in ((w << 32) | h, (nvn_fmt << 32) | storage_size):
        for i in range(8):
            hv ^= (v >> (i * 8)) & 0xFF
            hv = (hv * FNV_PRIME) & MASK64
    for b in head_bytes:
        hv ^= b
        hv = (hv * FNV_PRIME) & MASK64
    for b in tail_bytes:
        hv ^= b
        hv = (hv * FNV_PRIME) & MASK64
    return f"{hv:016x}"


def hash_mibl(
    mid_blob: bytes,
    base_blob: bytes | None = None,
) -> list[tuple[str, int, int, int, int]]:
    """Return list of (hash_hex, width, height, nvn_fmt, storage_size) for a Mibl (+ optional base mip)."""
    if len(mid_blob) < 40:
        return []
    img_sz, _align, w, h, depth, vdim, nvn_fmt, mips, _ver, magic = struct.unpack_from(
        "<10I", mid_blob, len(mid_blob) - 40
    )
    if magic != MIBL_MAGIC or vdim != 1 or depth != 1 or w == 0 or h == 0:
        return []
    out: list[tuple[str, int, int, int, int]] = []
    if base_blob:
        w2, h2, mips2 = w * 2, h * 2, mips + 1
        ssz = tegra_tiled_size_2d(w2, h2, mips2, nvn_fmt)
        tail_in_mid = ssz - len(base_blob)
        if 0 <= tail_in_mid <= len(mid_blob):
            head_b = base_blob[: min(ssz, 2048)]
            tail_b = b""
            if ssz > 2048:
                tlen = min(ssz - 2048, 2048)
                ts = tail_in_mid - tlen
                if ts >= 0:
                    tail_b = mid_blob[ts:tail_in_mid]
                else:
                    tail_b = base_blob[len(base_blob) + ts :] + mid_blob[:tail_in_mid]
            out.append((compute_nvn_tex_hash(w2, h2, nvn_fmt, ssz, head_b, tail_b), w2, h2, nvn_fmt, ssz))
    ssz_m = tegra_tiled_size_2d(w, h, mips, nvn_fmt)
    if 0 < ssz_m <= len(mid_blob):
        head_b = mid_blob[: min(ssz_m, 2048)]
        tail_b = mid_blob[ssz_m - min(ssz_m - 2048, 2048) : ssz_m] if ssz_m > 2048 else b""
        out.append((compute_nvn_tex_hash(w, h, nvn_fmt, ssz_m, head_b, tail_b), w, h, nvn_fmt, ssz_m))
    return out


def read_xbc1(fp, abs_offset: int) -> tuple[bytes, str]:
    """Read and decompress an xbc1 block at abs_offset, returning (data, xbc1_name)."""
    fp.seek(abs_offset)
    hdr = fp.read(0x30)
    if len(hdr) < 0x30 or hdr[:4] != b"xbc1":
        return b"", ""
    _unc, comp = struct.unpack_from("<II", hdr, 8)
    xname = hdr[0x14:0x30].split(b"\x00")[0].decode("utf-8", "replace")
    data = zlib.decompress(fp.read(comp))
    return data, xname


def clean_xbc1_name(xname: str) -> str:
    """Turn '/cache//texture/MA07_BODY_0' or '/seamwork/tecpac/smpac0000_' into a concise stem."""
    s = xname.strip()
    if not s:
        return ""
    # Drop trailing slash if truncated right at directory boundary
    if s.endswith("/"):
        return ""
    base = s.rsplit("/", 1)[-1]
    return base


def parse_mxmd_materials_to_tex_map(blob: bytes) -> tuple[dict[int, list[str]], dict[tuple[int, int], list[str]]]:
    """
    Parse a map_model or prop_model Mxmd block inside .wismda.
    Returns:
      hi_tex_to_mats: {global_hi_tex_idx: [material_names...]}
      low_tex_to_mats: {(low_pack_idx, low_tex_idx): [material_names...]}
    """
    hi_map: dict[int, list[str]] = {}
    low_map: dict[tuple[int, int], list[str]] = {}
    if len(blob) < 0x40:
        return hi_map, low_map
    mat_base = struct.unpack_from("<I", blob, 0x10)[0]
    tex_tbl_off = struct.unpack_from("<I", blob, 0x1C)[0]
    tex_tbl_cnt = struct.unpack_from("<I", blob, 0x20)[0]
    if mat_base == 0 or mat_base + 0x40 > len(blob):
        return hi_map, low_map

    m_off, m_cnt = struct.unpack_from("<II", blob, mat_base)
    if m_cnt == 0 or m_cnt > 10000 or mat_base + m_off + m_cnt * 0x74 > len(blob):
        return hi_map, low_map

    # Optional indirection table at tex_tbl_off: 8 bytes per local texture (u16 hi_idx, u16 low_pack, u16 low_idx, u16 flags)
    indir: list[tuple[int, int, int, int]] = []
    if tex_tbl_off and tex_tbl_cnt and tex_tbl_off + tex_tbl_cnt * 8 <= len(blob):
        for i in range(tex_tbl_cnt):
            indir.append(struct.unpack_from("<4H", blob, tex_tbl_off + i * 8))

    for i in range(m_cnt):
        mo = mat_base + m_off + i * 0x74
        name_off = struct.unpack_from("<I", blob, mo)[0]
        if mat_base + name_off >= len(blob):
            continue
        end = blob.find(b"\x00", mat_base + name_off)
        if end < 0:
            continue
        mname = blob[mat_base + name_off : end].decode("utf-8", "replace")
        tex_off, tex_cnt = struct.unpack_from("<II", blob, mo + 0x20)
        if tex_cnt > 32 or mat_base + tex_off + tex_cnt * 8 > len(blob):
            continue
        for k in range(tex_cnt):
            local_tid = struct.unpack_from("<H", blob, mat_base + tex_off + k * 8)[0]
            if indir and local_tid < len(indir):
                hi_idx, low_pack, low_idx, _flg = indir[local_tid]
                if hi_idx != 0xFFFF:
                    lst = hi_map.setdefault(hi_idx, [])
                    if mname not in lst and len(lst) < 8:
                        lst.append(mname)
                if low_pack != 0xFFFF and low_idx != 0xFFFF:
                    lst = low_map.setdefault((low_pack, low_idx), [])
                    if mname not in lst and len(lst) < 8:
                        lst.append(mname)
            else:
                lst = hi_map.setdefault(local_tid, [])
                if mname not in lst and len(lst) < 8:
                    lst.append(mname)
    return hi_map, low_map


def record_entry(
    out_hashes: dict[str, dict],
    h: str,
    name: str,
    xbc1_path: str,
    materials: list[str],
    source: str,
    w: int,
    h_px: int,
    nvn_fmt: int,
    owner_map: str = "",
    owner_model: str = "",
) -> None:
    fmt_name = NVN_FMT_INFO.get(nvn_fmt, (0, 0, 0, f"0x{nvn_fmt:02x}"))[3]
    existing = out_hashes.get(h)
    occ = {
        "map": owner_map,
        "model": owner_model,
        "source": source,
        "name": name,
    }
    if existing is None:
        out_hashes[h] = {
            "name": name,
            "xbc1_path": xbc1_path,
            "materials": list(materials),
            "source": source,
            "width": w,
            "height": h_px,
            "fmt": fmt_name,
            "maps": [owner_map] if owner_map else [],
            "models": [owner_model] if owner_model else [],
            "occurrences": [occ],
        }
    else:
        # Enrich existing entry if new info is more descriptive
        if (not existing["name"] or existing["name"].startswith("low_")) and name:
            existing["name"] = name
        if not existing["xbc1_path"] and xbc1_path:
            existing["xbc1_path"] = xbc1_path
        for m in materials:
            if m not in existing["materials"] and len(existing["materials"]) < 12:
                existing["materials"].append(m)
        maps_list = existing.setdefault("maps", [])
        if owner_map and owner_map not in maps_list:
            maps_list.append(owner_map)
        models_list = existing.setdefault("models", [])
        if owner_model and owner_model not in models_list and len(models_list) < 12:
            models_list.append(owner_model)
        occs = existing.setdefault("occurrences", [])
        if len(occs) < 24 and not any(
            o.get("source") == source and o.get("map") == owner_map and o.get("model") == owner_model
            for o in occs
        ):
            occs.append(occ)


def finalize_scopes(out_hashes: dict[str, dict]) -> None:
    """Sort map/model lists and classify each hash's cross-map impact scope."""
    for entry in out_hashes.values():
        maps = sorted(set(entry.get("maps", [])))
        models = sorted(set(entry.get("models", [])))
        entry["maps"] = maps
        entry["models"] = models
        name_u = (entry.get("name") or "").upper()
        xbc_l = (entry.get("xbc1_path") or "").lower()
        is_global_hint = (
            "MA00A_" in name_u
            or "/monolib/" in xbc_l
            or any(m.startswith("/monolib/") for m in models)
        )
        if is_global_hint or len(maps) >= 5 or (len(maps) >= 1 and len(models) >= 1):
            entry["scope"] = "global"
        elif len(maps) >= 2 or len(models) >= 2:
            entry["scope"] = "shared"
        else:
            entry["scope"] = "exclusive"


def index_map(
    map_res: str,
    ents: dict[str, dict],
    ard_fp,
    out_hashes: dict[str, dict],
) -> dict[str, int]:
    """Index all textures in /map/<map_res>.wismhd + .wismda (+ /map/<map_res>_*.wismt)."""
    mhd_path = f"/map/{map_res}.wismhd"
    mda_path = f"/map/{map_res}.wismda"
    if mhd_path not in ents or mda_path not in ents:
        raise FileNotFoundError(f"Map archive not found in bf2.arh: {mhd_path} / {mda_path}")

    mhd_ent = ents[mhd_path]
    mda_ent = ents[mda_path]
    mda_base = mda_ent["offset"]

    mhd_data, _ = read_xbc1(ard_fp, mhd_ent["offset"])
    if mhd_data[:4] != b"DMSM":
        raise ValueError(f"{mhd_path}: unexpected magic {mhd_data[:4]!r}")

    stats = {"hi": 0, "low": 0, "foliage": 0, "env": 0, "wismt": 0}

    # 1. Parse map_models (+0x18, stride 0x4c) and prop_models (+0x20, stride 0x40) for Material -> tex_idx
    hi_mats: dict[int, list[str]] = {}
    low_mats: dict[tuple[int, int], list[str]] = {}

    def merge_mats(hm: dict[int, list[str]], lm: dict[tuple[int, int], list[str]]) -> None:
        for k, vs in hm.items():
            dst = hi_mats.setdefault(k, [])
            for v in vs:
                if v not in dst and len(dst) < 8:
                    dst.append(v)
        for k, vs in lm.items():
            dst = low_mats.setdefault(k, [])
            for v in vs:
                if v not in dst and len(dst) < 8:
                    dst.append(v)

    for hdr_off, stride in ((0x18, 0x4C), (0x20, 0x40)):
        mcnt, moff = struct.unpack_from("<II", mhd_data, hdr_off)
        for i in range(mcnt):
            wda_off = struct.unpack_from("<I", mhd_data, moff + i * stride + 0x34)[0]
            blob, _ = read_xbc1(ard_fp, mda_base + wda_off)
            if blob:
                hm, lm = parse_mxmd_materials_to_tex_map(blob)
                merge_mats(hm, lm)

    # 2. Index foliage (+0x64, stride 0x3c) and env_models (+0x30, stride 0x3c) PackedExternalTextures
    for hdr_off, tag in ((0x64, "foliage"), (0x30, "env")):
        ecnt, eoff = struct.unpack_from("<II", mhd_data, hdr_off)
        for i in range(ecnt):
            wda_off = struct.unpack_from("<I", mhd_data, eoff + i * 0x3C + 0x34)[0]
            blob, _ = read_xbc1(ard_fp, mda_base + wda_off)
            if len(blob) < 0x20:
                continue
            pt_off = struct.unpack_from("<I", blob, 0x10)[0]
            if pt_off == 0 or pt_off + 8 > len(blob):
                continue
            tcnt, toff = struct.unpack_from("<II", blob, pt_off)
            if tcnt == 0 or tcnt > 1000 or pt_off + toff + tcnt * 16 > len(blob):
                continue
            for ti in range(tcnt):
                _u0, tsz, to, no = struct.unpack_from("<4I", blob, pt_off + toff + ti * 16)
                tname = ""
                if no != 0xFFFFFFFF and pt_off + no < len(blob):
                    end = blob.find(b"\x00", pt_off + no)
                    if end > pt_off + no:
                        tname = blob[pt_off + no : end].decode("utf-8", "replace")
                tblob = blob[pt_off + to : pt_off + to + tsz]
                for hh, tw, th, tf, _ssz in hash_mibl(tblob):
                    record_entry(
                        out_hashes,
                        hh,
                        tname or f"{map_res}_{tag}_{ti}",
                        "",
                        [f"{tag}:{tname}"] if tname else [],
                        f"{map_res}.wismda:{tag}[{ti}]",
                        tw,
                        th,
                        tf,
                        owner_map=map_res,
                    )
                    stats[tag] += 1

    # 3. Index +0x58 high/mid map textures
    tcnt, toff = struct.unpack_from("<II", mhd_data, 0x58)
    for idx in range(tcnt):
        moff, _msz, boff, bsz, _unk = struct.unpack_from("<5I", mhd_data, toff + idx * 20)
        mdata, xname = read_xbc1(ard_fp, mda_base + moff)
        if not mdata:
            continue
        bdata = None
        if bsz > 0:
            bdata, bxname = read_xbc1(ard_fp, mda_base + boff)
            if not xname and bxname:
                xname = bxname
        stem = clean_xbc1_name(xname)
        mats = hi_mats.get(idx, [])
        if stem and mats:
            disp_name = f"{stem} ({mats[0]})"
        elif stem:
            disp_name = stem
        elif mats:
            disp_name = mats[0]
        else:
            disp_name = f"{map_res}_tex_{idx:04d}"
        for hh, tw, th, tf, _ssz in hash_mibl(mdata, bdata):
            record_entry(
                out_hashes,
                hh,
                disp_name,
                xname,
                mats,
                f"{map_res}.wismda:hi[{idx}]",
                tw,
                th,
                tf,
                owner_map=map_res,
            )
            stats["hi"] += 1

    # 4. Index +0x90 low_textures packs (covers small/unstreamed textures)
    lcnt, loff = struct.unpack_from("<II", mhd_data, 0x90)
    for li in range(lcnt):
        poff, _psz = struct.unpack_from("<II", mhd_data, loff + li * 8)
        blob, _ = read_xbc1(ard_fp, mda_base + poff)
        if len(blob) < 8:
            continue
        pcnt, ptoff = struct.unpack_from("<II", blob, 0)
        if pcnt == 0 or pcnt > 2000 or ptoff + pcnt * 16 > len(blob):
            continue
        for ti in range(pcnt):
            _u0, tsz, to, no = struct.unpack_from("<4I", blob, ptoff + ti * 16)
            tname = ""
            if no != 0xFFFFFFFF and no < len(blob):
                end = blob.find(b"\x00", no)
                if end > no:
                    tname = blob[no:end].decode("utf-8", "replace")
            tblob = blob[to : to + tsz]
            mats = low_mats.get((li, ti), [])
            disp = tname or (mats[0] if mats else f"{map_res}_low_p{li}_{ti}")
            for hh, tw, th, tf, _ssz in hash_mibl(tblob):
                record_entry(
                    out_hashes,
                    hh,
                    disp,
                    "",
                    mats,
                    f"{map_res}.wismda:low[p{li}:{ti}]",
                    tw,
                    th,
                    tf,
                    owner_map=map_res,
                )
                stats["low"] += 1

    # 5. Also index any /map/<map_res>_*.wismt sidecar archives
    prefix = f"/map/{map_res}_"
    for p, ent in ents.items():
        if p.startswith(prefix) and p.endswith(".wismt"):
            stats["wismt"] += index_wismt(p, ent, ard_fp, out_hashes, owner_map=map_res)

    return stats


def index_wismt(
    path: str,
    ent: dict,
    ard_fp,
    out_hashes: dict[str, dict],
    owner_map: str = "",
) -> int:
    """Index textures inside a DRSM (.wismt) file (characters, blades, props, map objects)."""
    ard_fp.seek(ent["offset"])
    hdr_sz = min(ent["comp"], 0x10000) if ent["comp"] > 0 else 0x10000
    raw_hdr = ard_fp.read(hdr_sz)
    if len(raw_hdr) < 0x50 or raw_hdr[:4] != b"DRSM":
        return 0
    _magic, _ver, _data_off, main_off = struct.unpack_from("<4I", raw_hdr, 0)
    if main_off + 0x40 > len(raw_hdr):
        return 0

    toc_cnt, toc_off, st_cnt, st_off = struct.unpack_from("<4I", raw_hdr, main_off + 0x08)
    _ti_cnt, tex_ids_cnt, tex_ids_off, pt_off = struct.unpack_from("<4I", raw_hdr, main_off + 0x30)
    if st_cnt < 2 or st_cnt > 1024 or main_off + st_off + st_cnt * 12 > len(raw_hdr):
        return 0
    if toc_cnt == 0 or toc_cnt > 2048 or main_off + toc_off + toc_cnt * 20 > len(raw_hdr):
        return 0

    streams = [
        struct.unpack_from("<3I", raw_hdr, main_off + st_off + i * 12)
        for i in range(st_cnt)
    ]
    # PackedExternalTextures header at main_off + pt_off gives full untruncated texture names
    tex_names: list[str] = []
    pt_base = main_off + pt_off
    if pt_off and pt_base + 8 <= len(raw_hdr):
        ncnt, ntoff = struct.unpack_from("<II", raw_hdr, pt_base)
        if 0 < ncnt <= 1024 and pt_base + ntoff + ncnt * 16 <= len(raw_hdr):
            for i in range(ncnt):
                _u0, _sz, _to, no = struct.unpack_from("<4I", raw_hdr, pt_base + ntoff + i * 16)
                if no != 0xFFFFFFFF and pt_base + no < len(raw_hdr):
                    end = raw_hdr.find(b"\x00", pt_base + no)
                    if end > pt_base + no:
                        tex_names.append(raw_hdr[pt_base + no : end].decode("utf-8", "replace"))
                        continue
                tex_names.append(f"{Path(path).stem}_tex_{i}")

    tex_ids: list[int] = []
    if tex_ids_cnt and main_off + tex_ids_off + tex_ids_cnt * 2 <= len(raw_hdr):
        tex_ids = list(struct.unpack_from(f"<{tex_ids_cnt}H", raw_hdr, main_off + tex_ids_off))

    # Stream offsets are relative to ent["offset"] (start of .wismt file)
    _csz1, _usz1, soff1 = streams[1]
    s1_data, _ = read_xbc1(ard_fp, ent["offset"] + soff1)
    if not s1_data:
        return 0

    # Collect type==3 (Texture) TOC entries: (off_in_s1, size, low_idx)
    tex_toc = []
    for i in range(toc_cnt):
        toff, tsz, idx_type, _u3, _u4 = struct.unpack_from("<5I", raw_hdr, main_off + toc_off + i * 20)
        if (idx_type >> 16) == 3:
            tex_toc.append((toff, tsz, idx_type & 0xFFFF))

    count = 0
    stem = Path(path).stem
    for k, (toff, tsz, _low_idx) in enumerate(tex_toc):
        if toff + tsz > len(s1_data):
            continue
        name_idx = tex_ids[k] if k < len(tex_ids) else k
        tname = tex_names[name_idx] if name_idx < len(tex_names) else f"{stem}_tex_{name_idx}"
        mdata = s1_data[toff : toff + tsz]
        bdata = None
        if 2 + k < st_cnt:
            _cszb, _uszb, soffb = streams[2 + k]
            bdata, _ = read_xbc1(ard_fp, ent["offset"] + soffb)
        for hh, tw, th, tf, _ssz in hash_mibl(mdata, bdata):
            record_entry(
                out_hashes,
                hh,
                tname,
                path,
                [stem],
                f"{path}:tex[{name_idx}]",
                tw,
                th,
                tf,
                owner_map=owner_map,
                owner_model="" if owner_map else path,
            )
            count += 1
    return count


def check_scan_coverage(scan_path: Path, hashes: dict[str, dict]) -> None:
    data = json.loads(scan_path.read_text(encoding="utf-8"))
    uniq: dict[str, dict] = {}
    for g in data.get("groups", []):
        for t in g.get("textures", []):
            uniq[t["hash"]] = t
    matched = 0
    rt_like = 0
    unmatched = []
    for h, t in uniq.items():
        if h in hashes:
            matched += 1
        elif t.get("fmt", "").startswith("DEPTH") or t.get("fmt", "") in ("RGBA16F", "R11G11B10F", "R32F"):
            rt_like += 1
        else:
            unmatched.append((h, t))
    disk_total = len(uniq) - rt_like
    pct = (100.0 * matched / disk_total) if disk_total else 100.0
    print(
        f"[check] {scan_path.name}: matched {matched}/{disk_total} disk textures ({pct:.1f}%), "
        f"{rt_like} runtime RT/depth, {len(unmatched)} unmatched"
    )
    for h, t in unmatched[:15]:
        print(f"        unmatched: {h} ({t['width']}x{t['height']} {t['fmt']}, uses={t['frame_uses']})")


def extract_map_labels(ents: dict[str, dict], ard_fp) -> dict[str, str]:
    """
    Dynamically read official CN + EN map display names from the user's own local
    bf2.ard (`/bdat/common.bdat` + `/bdat/{cn,gb}/common_ms.bdat`).
    Zero game text is stored in the repository.
    """
    try:
        for _cand in (_PBR_DIR, REPO_ROOT / "tools" / "voice"):
            if str(_cand) not in sys.path:
                sys.path.insert(0, str(_cand))
        import extract_bdat_speakers as bds
    except Exception:
        return {}

    def read_entry(path: str) -> bytes:
        ent = ents.get(path)
        if not ent:
            return b""
        ard_fp.seek(ent["offset"])
        hdr = ard_fp.read(0x30)
        if len(hdr) >= 0x30 and hdr[:4] == b"xbc1":
            _unc, comp = struct.unpack_from("<II", hdr, 8)
            return zlib.decompress(ard_fp.read(comp))
        ard_fp.seek(ent["offset"])
        return ard_fp.read(ent["unc"])

    def load_ms_map(bdat_path: str, table_name: str) -> dict[int, str]:
        blob = read_entry(bdat_path)
        if not blob:
            return {}
        cont = bds.parse_bdat_container(blob)
        if table_name not in cont:
            return {}
        d, base = cont[table_name]
        top, cnt, cols, get_val = bds.read_table_rows(d, base)
        if "name" not in cols:
            return {}
        return {top + i: str(get_val(i, "name")).strip() for i in range(cnt)}

    try:
        common_blob = read_entry("/bdat/common.bdat")
        if not common_blob:
            return {}
        common = bds.parse_bdat_container(common_blob)
        if "FLD_maplist" not in common:
            return {}
        cn_names = load_ms_map("/bdat/cn/common_ms.bdat", "fld_mapinfo")
        gb_names = load_ms_map("/bdat/gb/common_ms.bdat", "fld_mapinfo")
        d, base = common["FLD_maplist"]
        top, cnt, cols, get_val = bds.read_table_rows(d, base)
        if "resource" not in cols or "nameID" not in cols:
            return {}
        labels: dict[str, str] = {}
        for i in range(cnt):
            res = str(get_val(i, "resource")).strip()
            nid = int(get_val(i, "nameID"))
            if not res or nid <= 0 or res in labels:
                continue
            cn = cn_names.get(nid, "")
            en = gb_names.get(nid, "")
            if cn and en and cn != en:
                labels[res] = f"{cn} ({en})"
            elif cn or en:
                labels[res] = cn or en
        return labels
    except Exception:
        return {}


def discover_all_maps(ents: dict[str, dict]) -> list[str]:
    """Return sorted map resource names (e.g. ma01a, ma05a) that have both .wismhd and .wismda."""
    out: list[str] = []
    for p in ents:
        if p.startswith("/map/") and p.endswith(".wismhd"):
            stem = p[len("/map/") : -len(".wismhd")]
            if f"/map/{stem}.wismda" in ents:
                out.append(stem)
    return sorted(out)


def print_query(dict_path: Path, queries: list[str]) -> int:
    if not dict_path.exists():
        print(f"ERROR: dictionary not found: {dict_path}", file=sys.stderr)
        return 1
    raw = json.loads(dict_path.read_text(encoding="utf-8"))
    hashes = raw.get("hashes", raw)
    for q in queries:
        ql = q.strip().lower()
        ent = hashes.get(ql)
        if not ent:
            print(f"[query] {ql}: NOT FOUND in {dict_path.name}")
            continue
        maps = ent.get("maps", [])
        models = ent.get("models", [])
        print(
            f"[query] {ql} | {ent.get('name', '?')} | {ent.get('width')}x{ent.get('height')} {ent.get('fmt')} "
            f"| scope={ent.get('scope', '?')}"
        )
        print(f"        maps ({len(maps)}): {', '.join(maps) if maps else '-'}")
        if models:
            print(f"        models ({len(models)}): {', '.join(models)}")
        if ent.get("materials"):
            print(f"        materials: {', '.join(ent['materials'][:8])}")
        for occ in ent.get("occurrences", [])[:12]:
            loc = occ.get("map") or occ.get("model") or "?"
            print(f"          - [{loc}] {occ.get('source')} -> {occ.get('name')}")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="Build offline XC2 texture hash -> official asset & cross-map impact dictionary")
    ap.add_argument("--maps", nargs="*", default=[], help="Map resource names, e.g. ma07a ma05a")
    ap.add_argument("--all-maps", action="store_true", help="Automatically index ALL /map/*.wismhd maps in bf2.arh")
    ap.add_argument("--romfs", default=str(DEFAULT_ROMFS), help="Path to romfs dir containing bf2.arh and bf2.ard")
    ap.add_argument("--out", default=str(DEFAULT_OUT), help="Output JSON dictionary path")
    ap.add_argument("--include-chars", action="store_true", help="Also index /model/pc/ and /model/bl/ .wismt")
    ap.add_argument("--wismt-prefixes", nargs="*", default=[], help="Extra .wismt path prefixes to index")
    ap.add_argument("--merge", action="store_true", help="Merge into existing output JSON instead of overwriting")
    ap.add_argument("--check-scan", nargs="*", default=[], help="Scene scan JSON(s) to check translation coverage")
    ap.add_argument("--query", nargs="*", default=[], help="Query one or more 16-hex hashes in existing --out dictionary")
    args = ap.parse_args()

    out_path = Path(args.out)
    if args.query:
        return print_query(out_path, args.query)

    romfs = Path(args.romfs)
    arh_path = romfs / "bf2.arh"
    ard_path = romfs / "bf2.ard"
    if not arh_path.exists() or not ard_path.exists():
        print(f"ERROR: bf2.arh / bf2.ard not found under {romfs}", file=sys.stderr)
        return 1

    t0 = time.perf_counter()
    ents = {e["path"]: e for e in arh_index.load_arh_entries(arh_path)}

    target_maps = list(args.maps)
    if args.all_maps or (not target_maps and not args.wismt_prefixes and not args.include_chars):
        target_maps = discover_all_maps(ents)
        print(f"[all-maps] discovered {len(target_maps)} maps in {arh_path}")

    hashes: dict[str, dict] = {}
    maps_indexed: list[str] = []
    if args.merge and out_path.exists():
        prev = json.loads(out_path.read_text(encoding="utf-8"))
        hashes.update(prev.get("hashes", {}))
        maps_indexed = list(prev.get("maps_indexed", []))

    map_labels: dict[str, str] = {}
    with ard_path.open("rb") as ard_fp:
        map_labels = extract_map_labels(ents, ard_fp)
        for m in target_maps:
            try:
                st = index_map(m, ents, ard_fp, hashes)
            except Exception as exc:
                print(f"[map] {m}: SKIP ({exc})", file=sys.stderr)
                continue
            if m not in maps_indexed:
                maps_indexed.append(m)
            print(
                f"[map] {m}: hi={st['hi']} low={st['low']} foliage={st['foliage']} "
                f"env={st['env']} sidecar_wismt={st['wismt']}"
            )

        prefixes = list(args.wismt_prefixes)
        if args.include_chars:
            prefixes.extend(["/model/pc/", "/model/bl/"])
        if prefixes:
            w_files = 0
            w_hashes = 0
            for p, ent in ents.items():
                if p.endswith(".wismt") and any(p.startswith(pref) for pref in prefixes):
                    w_files += 1
                    w_hashes += index_wismt(p, ent, ard_fp, hashes)
            print(f"[wismt] prefixes={prefixes}: {w_files} files -> {w_hashes} hashes")

    finalize_scopes(hashes)
    scope_counts = {"exclusive": 0, "shared": 0, "global": 0}
    for ent in hashes.values():
        sc = ent.get("scope", "exclusive")
        scope_counts[sc] = scope_counts.get(sc, 0) + 1

    out_path.parent.mkdir(parents=True, exist_ok=True)
    payload = {
        "version": 2,
        "maps_indexed": sorted(maps_indexed),
        "map_labels": map_labels,
        "total_hashes": len(hashes),
        "scope_counts": scope_counts,
        "hashes": hashes,
    }
    out_path.write_text(json.dumps(payload, indent=2, ensure_ascii=False), encoding="utf-8")
    dt = time.perf_counter() - t0
    print(
        f"[done] {len(hashes)} unique hashes "
        f"(exclusive={scope_counts['exclusive']}, shared={scope_counts['shared']}, global={scope_counts['global']}) "
        f"-> {out_path} ({dt:.2f}s)"
    )

    for sp in args.check_scan:
        check_scan_coverage(Path(sp), hashes)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
