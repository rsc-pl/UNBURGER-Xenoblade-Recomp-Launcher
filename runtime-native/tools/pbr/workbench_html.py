#!/usr/bin/env python3
"""
XC2 PBR Asset Workbench - Self-contained Interactive HTML Report Generator.

Consumes a decoded scene scan blueprint, the v2 all-map hash dictionary,
local tex_override/ packs, and optional tex_export/ thumbnails to generate a
single-file, zero-CDN interactive HTML asset table for creators & testers.
"""
from __future__ import annotations

import base64
import glob
import io
import json
import re
from pathlib import Path

HEX16_RE = re.compile(r"^([0-9a-fA-F]{16})(?:$|[_.-])")


def scan_tex_overrides(override_dir: Path) -> dict[str, list[dict]]:
    """
    Scan tex_override/ (root loose files + pack subdirectories) and return:
      { hash_hex: [ {pack, file, ext, enabled, priority, is_root}, ... ] }
    Sorted so index 0 is the winning active override (if any enabled exists).
    """
    result: dict[str, list[dict]] = {}
    if not override_dir or not override_dir.exists():
        return result

    def add_entry(h: str, info: dict) -> None:
        result.setdefault(h.lower(), []).append(info)

    # 1. Root loose files (highest priority)
    for p in sorted(override_dir.iterdir()):
        if not p.is_file():
            continue
        ext = p.suffix.lower()
        if ext not in (".dds", ".png"):
            continue
        m = HEX16_RE.match(p.stem)
        if not m:
            continue
        add_entry(
            m.group(1),
            {
                "pack": "(root loose)",
                "pack_dir": ".",
                "file": p.name,
                "ext": ext,
                "enabled": True,
                "priority": 10**9,
                "is_root": True,
            },
        )

    # 2. Pack subdirectories
    for d in sorted(override_dir.iterdir()):
        if not d.is_dir():
            continue
        name = d.name
        disabled_by_name = name.startswith(".") or name.endswith("_disabled") or name.endswith(".disabled")
        pack_name = name
        enabled = not disabled_by_name
        priority = 0
        pjson = d / "pack.json"
        if pjson.exists():
            try:
                meta = json.loads(pjson.read_text(encoding="utf-8"))
                if meta.get("name"):
                    pack_name = str(meta["name"])
                if "enabled" in meta:
                    enabled = enabled and bool(meta["enabled"])
                if "priority" in meta:
                    priority = int(meta["priority"])
            except Exception:
                pass

        for fp in sorted(d.rglob("*")):
            if not fp.is_file():
                continue
            ext = fp.suffix.lower()
            if ext not in (".dds", ".png"):
                continue
            m = HEX16_RE.match(fp.stem)
            if not m:
                continue
            add_entry(
                m.group(1),
                {
                    "pack": pack_name,
                    "pack_dir": name,
                    "file": str(fp.relative_to(d)).replace("\\", "/"),
                    "ext": ext,
                    "enabled": enabled,
                    "priority": priority,
                    "is_root": False,
                },
            )

    # Sort each hash's candidates: enabled first, higher priority first, pack_dir desc, .dds before .png
    for h, lst in result.items():
        lst.sort(
            key=lambda x: (
                1 if x["enabled"] else 0,
                x["priority"],
                x["pack_dir"],
                1 if x["ext"] == ".dds" else 0,
            ),
            reverse=True,
        )
    return result


def make_thumbnail_data_uri(
    tex_hash: str,
    export_dir: Path,
    *,
    ard_extractor=None,
    asset_source: str = "",
    max_dim: int = 128,
) -> str:
    """Encode a PNG thumbnail as a data URI (prefers tex_export/, falls back to direct bf2.ard Mibl decode)."""
    src_path: Path | None = None
    if export_dir and export_dir.exists():
        files = sorted(glob.glob(str(export_dir / f"{tex_hash}_*.png")))
        if files:
            src_path = Path(files[-1])
    if src_path is None and ard_extractor is not None and asset_source:
        src_path = ard_extractor.get_or_build_thumbnail(tex_hash, asset_source, max_dim=max_dim)
    if src_path is None or not src_path.exists():
        return ""
    try:
        from PIL import Image

        im = Image.open(src_path)
        im.thumbnail((max_dim, max_dim), Image.LANCZOS)
        buf = io.BytesIO()
        im.save(buf, format="PNG", optimize=True)
        b64 = base64.b64encode(buf.getvalue()).decode("ascii")
        return f"data:image/png;base64,{b64}"
    except Exception:
        return ""


def recommend_dds_format(role: str, orig_fmt: str, asset_name: str) -> tuple[str, str]:
    """Return (recommended_dds_format, short_tip) for an asset."""
    role_l = (role or "").lower()
    fmt_u = (orig_fmt or "").upper()
    name_u = (asset_name or "").upper()

    if "alp" in name_u or fmt_u.startswith("RGTC1"):
        return "BC4_UNORM", "单通道蒙版 / Early-Z 镂空（线性）"
    if "normal" in role_l or "_nrm" in name_u or "_norm" in name_u:
        if fmt_u.startswith("RGTC2"):
            return "BC5_UNORM", "2通道法线 OpenGL +Y（Shader 重建 Z）"
        return "BC7_UNORM", "RGB 法线 OpenGL +Y（线性）"
    if "ao" in role_l or "gloss" in role_l or "scalar" in role_l or "mask" in role_l:
        if fmt_u.startswith("RGTC1"):
            return "BC4_UNORM", "单通道标量（线性）"
        if fmt_u.startswith("RGTC2"):
            return "BC5_UNORM", "双通道标量（线性）"
        return "BC7_UNORM", "线性材质数据（UNORM）"
    if "packed" in role_l:
        return "BC7_UNORM", "多通道打包数据（线性 UNORM）"
    if "albedo" in role_l or "_col" in name_u:
        return "BC7_SRGB", "颜色贴图（sRGB，运行时自动继承）"
    if "SRGB" in fmt_u:
        return "BC7_SRGB", "sRGB 颜色贴图"
    return "BC7_UNORM", "通用高质量压缩（按原图色彩空间）"


def sanitize_stem(name: str, fallback: str = "tex") -> str:
    s = re.sub(r"[^0-9a-zA-Z]+", "_", (name or "").split("(", 1)[0]).strip("_").lower()
    return (s[:32] if s else fallback)


def build_workbench_payload(
    blueprint: dict,
    hash_dict_raw: dict,
    export_dir: Path,
    override_dir: Path,
    map_labels: dict[str, str] | None = None,
    romfs_dir: Path | None = None,
    thumb_cache_dir: Path | None = None,
) -> dict:
    """Assemble the JSON payload embedded into the standalone HTML workbench."""
    hashes_dict = hash_dict_raw.get("hashes", hash_dict_raw) if isinstance(hash_dict_raw, dict) else {}
    maps_indexed = hash_dict_raw.get("maps_indexed", []) if isinstance(hash_dict_raw, dict) else []
    overrides = scan_tex_overrides(override_dir)
    cur_map = str(blueprint.get("map_res", "") or "")
    labels = dict(hash_dict_raw.get("map_labels", {}) if isinstance(hash_dict_raw, dict) else {})
    if map_labels:
        labels.update(map_labels)
    if cur_map and blueprint.get("map_name") and cur_map not in labels:
        labels[cur_map] = str(blueprint["map_name"])

    ard_extractor = None
    try:
        import sys
        pbr_dir = Path(__file__).resolve().parent
        if str(pbr_dir) not in sys.path:
            sys.path.insert(0, str(pbr_dir))
        import build_hash_dict
        import mibl_thumb

        rdir = romfs_dir or build_hash_dict.detect_default_romfs()
        cdir = thumb_cache_dir or (export_dir.parent / "scene_scan" / "thumbs")
        cand = mibl_thumb.ArdThumbnailExtractor(rdir, cdir)
        if cand.available():
            ard_extractor = cand
    except Exception:
        ard_extractor = None

    unique_assets: dict[str, dict] = {}
    groups_out: list[dict] = []

    for g in blueprint.get("groups", []):
        g_tex_list = []
        has_albedo = False
        has_bc4_alpha = False

        for t in g.get("textures", []):
            th = t["hash"].lower()
            dinfo = hashes_dict.get(th, {})
            asset_name = t.get("asset_name") or dinfo.get("name") or "?"
            orig_fmt = t.get("fmt") or dinfo.get("fmt") or "?"
            role = t.get("role") or "Unknown"
            rec_fmt, rec_tip = recommend_dds_format(role, orig_fmt, asset_name)

            maps_list = list(dinfo.get("maps", []))
            if cur_map and cur_map not in maps_list and asset_name != "[Runtime RT/LUT]":
                # If dictionary was partial or missed cur_map, still show cur_map
                if dinfo:
                    maps_list = sorted(set(maps_list + [cur_map]))
            other_maps = [m for m in maps_list if m != cur_map]
            models_list = list(dinfo.get("models", []))
            scope = dinfo.get("scope", "")
            if not scope:
                if asset_name == "[Runtime RT/LUT]":
                    scope = "runtime"
                elif len(other_maps) >= 4 or models_list:
                    scope = "global"
                elif len(other_maps) >= 1:
                    scope = "shared"
                else:
                    scope = "exclusive"

            ov_list = overrides.get(th, [])
            active_ov = next((x for x in ov_list if x["enabled"]), None)
            stem_hint = sanitize_stem(asset_name, "asset")
            role_suffix = (
                "alp"
                if rec_fmt == "BC4_UNORM"
                else ("nrm" if "normal" in role.lower() else ("col" if "SRGB" in rec_fmt else "data"))
            )
            suggested_filename = f"{th}_{stem_hint}_{role_suffix}_2k.dds"

            if "albedo" in role.lower() or "_col" in asset_name.upper():
                has_albedo = True
            if rec_fmt == "BC4_UNORM" or "_alp" in asset_name.lower():
                has_bc4_alpha = True

            if th not in unique_assets:
                thumb = make_thumbnail_data_uri(
                    th,
                    export_dir,
                    ard_extractor=ard_extractor,
                    asset_source=str(t.get("asset_source") or dinfo.get("source") or ""),
                )
                unique_assets[th] = {
                    "hash": th,
                    "asset_name": asset_name,
                    "materials": list(t.get("materials") or dinfo.get("materials") or [])[:8],
                    "width": int(t.get("width", dinfo.get("width", 0))),
                    "height": int(t.get("height", dinfo.get("height", 0))),
                    "orig_fmt": orig_fmt,
                    "role": role,
                    "swizzles": list(t.get("swizzles", [])),
                    "rec_fmt": rec_fmt,
                    "rec_tip": rec_tip,
                    "suggested_filename": suggested_filename,
                    "frame_uses": int(t.get("frame_uses", 0)),
                    "scope": scope,
                    "maps": maps_list,
                    "other_maps": other_maps,
                    "models": models_list[:8],
                    "occurrences": list(dinfo.get("occurrences", []))[:16],
                    "thumb": thumb,
                    "mean_rgb": t.get("mean_rgb"),
                    "override": active_ov,
                    "override_count": len(ov_list),
                    "group_ranks": [g["rank"]],
                }
            else:
                ua = unique_assets[th]
                if g["rank"] not in ua["group_ranks"]:
                    ua["group_ranks"].append(g["rank"])
                ua["frame_uses"] = max(ua["frame_uses"], int(t.get("frame_uses", 0)))

            g_tex_list.append(
                {
                    "slot": t.get("slot", ""),
                    "hash": th,
                    "swizzles": list(t.get("swizzles", [])),
                    "role": role,
                }
            )

        warnings = []
        if has_albedo and has_bc4_alpha:
            warnings.append("同组含独立 Early-Z BC4 镂空蒙版，替换颜色贴图时请成套替换蒙版")

        groups_out.append(
            {
                "rank": g["rank"],
                "fs_hash": g.get("fs_hash", ""),
                "draw_count": int(g.get("draw_count", 0)),
                "score": int(g.get("score", 0)),
                "camera_hits": int(g.get("camera_hits", 1)),
                "warnings": warnings,
                "textures": g_tex_list,
            }
        )

    if ard_extractor is not None:
        ard_extractor.close()

    assets_list = sorted(
        [a for a in unique_assets.values() if a["scope"] != "runtime"],
        key=lambda a: (a["frame_uses"], a["width"] * a["height"]),
        reverse=True,
    )

    stats = {
        "total_unique": len(assets_list),
        "overridden": sum(1 for a in assets_list if a["override"]),
        "exclusive": sum(1 for a in assets_list if a["scope"] == "exclusive"),
        "shared": sum(1 for a in assets_list if a["scope"] == "shared"),
        "global": sum(1 for a in assets_list if a["scope"] == "global"),
        "with_thumb": sum(1 for a in assets_list if a["thumb"]),
    }

    return {
        "map_res": cur_map,
        "map_name": blueprint.get("map_name", cur_map),
        "weather_id": blueprint.get("weather_id"),
        "total_draws": blueprint.get("total_draws", 0),
        "total_groups": blueprint.get("total_groups", len(groups_out)),
        "shown_groups": len(groups_out),
        "camera_count": blueprint.get("camera_count", 1),
        "maps_indexed_count": len(maps_indexed),
        "map_labels": labels,
        "stats": stats,
        "assets": assets_list,
        "groups": groups_out,
    }


HTML_TEMPLATE = r"""<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>XC2 PBR 资产工作台 - __TITLE__</title>
<style>
  :root {
    color-scheme: light;
    --bg: #bfe3f7;
    --panel: #d9eefb;
    --panel2: #eef8fe;
    --sunken: #a5d3ec;
    --border: #8ec4e2;
    --border-strong: #6aa6c9;
    --text: #0c2b40;
    --muted: #3d6480;
    --accent: #d0244c;
    --accent-strong: #b01b3f;
    --on-accent: #fff5f7;
    --focus: #1667c4;
    --green: #1a7f6b;
    --yellow: #a35c06;
    --red: #c0273c;
    --purple: #6d28d9;
    --shadow-card: 0 1px 2px rgba(12, 43, 64, 0.10), 0 8px 24px rgba(12, 43, 64, 0.08);
    --shadow-pop: 0 12px 40px rgba(12, 43, 64, 0.18);
    --mono: "Cascadia Mono", Consolas, "Microsoft YaHei UI", ui-monospace, monospace;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    background: var(--bg);
    color: var(--text);
    font-family: "Segoe UI Variable Text", "Segoe UI", "Microsoft YaHei UI", "Microsoft YaHei", system-ui, -apple-system, sans-serif;
    font-size: 13px;
    line-height: 1.5;
  }
  header {
    padding: 16px 24px;
    background: var(--panel);
    border-bottom: 1px solid var(--border);
    box-shadow: 0 1px 2px rgba(12, 43, 64, 0.06);
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    align-items: center;
    gap: 12px;
  }
  h1 { margin: 0; font-size: 18px; font-weight: 650; color: var(--text); }
  .subtitle { color: var(--muted); font-size: 12px; margin-top: 3px; }
  .container { max-width: 1520px; margin: 0 auto; padding: 16px 24px 48px; }
  .stats-grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(150px, 1fr));
    gap: 10px;
    margin-bottom: 16px;
  }
  .stat-card {
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 10px;
    box-shadow: var(--shadow-card);
    padding: 10px 14px;
  }
  .stat-val { font-size: 20px; font-weight: 700; color: var(--text); }
  .stat-lbl { color: var(--muted); font-size: 11px; margin-top: 2px; }
  .toolbar {
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 10px;
    box-shadow: var(--shadow-card);
    padding: 12px 14px;
    margin-bottom: 16px;
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    align-items: center;
  }
  input[type="search"], select {
    background: var(--panel2);
    color: var(--text);
    border: 1px solid var(--border-strong);
    border-radius: 6px;
    padding: 6px 10px;
    font-size: 13px;
    font-family: inherit;
  }
  input[type="search"] { min-width: 240px; flex: 1; }
  .btn {
    background: var(--panel2);
    color: var(--text);
    border: 1px solid var(--border-strong);
    border-radius: 6px;
    padding: 6px 12px;
    cursor: pointer;
    font-size: 12px;
    font-weight: 500;
    font-family: inherit;
    transition: border-color 140ms ease, background 140ms ease;
  }
  .btn:hover { border-color: var(--accent); background: #ffffff; }
  .btn.primary { background: var(--accent); border-color: var(--accent); color: var(--on-accent); font-weight: 600; }
  .btn.primary:hover { background: var(--accent-strong); border-color: var(--accent-strong); }
  .btn.active { background: var(--accent); color: var(--on-accent); border-color: var(--accent); font-weight: 600; }
  .btn.xs { padding: 3px 7px; font-size: 11px; }
  .tabs { display: flex; gap: 6px; }
  table {
    width: 100%;
    border-collapse: collapse;
    background: var(--panel2);
    border: 1px solid var(--border);
    border-radius: 10px;
    box-shadow: var(--shadow-card);
    overflow: hidden;
  }
  th, td {
    padding: 9px 10px;
    border-bottom: 1px solid var(--border);
    text-align: left;
    vertical-align: top;
  }
  th {
    background: var(--panel);
    color: var(--muted);
    font-size: 11px;
    font-weight: 650;
    text-transform: uppercase;
    letter-spacing: .04em;
    position: sticky;
    top: 0;
    z-index: 2;
  }
  tr:hover td { background: rgba(22, 103, 196, 0.05); }
  .mono { font-family: var(--mono); font-size: 12px; }
  .hash-cell { display: flex; flex-direction: column; gap: 4px; }
  .hash-row { display: flex; align-items: center; gap: 6px; }
  .thumb-box {
    width: 56px; height: 56px;
    border-radius: 6px;
    border: 1px solid var(--border-strong);
    background: var(--sunken);
    display: flex; align-items: center; justify-content: center;
    overflow: hidden;
    flex-shrink: 0;
    position: relative;
  }
  .thumb-box img { width: 100%; height: 100%; object-fit: cover; cursor: zoom-in; }
  .thumb-ph { color: var(--muted); font-size: 10px; text-align: center; padding: 2px; }
  .badge {
    display: inline-block;
    padding: 2px 8px;
    border-radius: 999px;
    font-size: 11px;
    font-weight: 600;
    margin: 1px 3px 1px 0;
    white-space: nowrap;
  }
  .b-green { background: rgba(26,127,107,.13); color: var(--green); border: 1px solid rgba(26,127,107,.35); }
  .b-yellow { background: rgba(163,92,6,.13); color: var(--yellow); border: 1px solid rgba(163,92,6,.35); }
  .b-red { background: rgba(192,39,60,.12); color: var(--red); border: 1px solid rgba(192,39,60,.35); }
  .b-blue { background: rgba(22,103,196,.12); color: var(--focus); border: 1px solid rgba(22,103,196,.32); }
  .b-purple { background: rgba(109,40,217,.12); color: var(--purple); border: 1px solid rgba(109,40,217,.32); }
  .b-gray { background: rgba(61,100,128,.10); color: var(--muted); border: 1px solid rgba(61,100,128,.25); }
  .map-list { margin-top: 4px; display: flex; flex-wrap: wrap; gap: 3px; }
  .muted { color: var(--muted); font-size: 11px; }
  .group-card {
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 10px;
    box-shadow: var(--shadow-card);
    margin-bottom: 14px;
    overflow: hidden;
  }
  .group-hdr {
    padding: 10px 14px;
    background: var(--panel2);
    border-bottom: 1px solid var(--border);
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    align-items: center;
    gap: 8px;
  }
  .warn-banner {
    background: rgba(163,92,6,.10);
    border-bottom: 1px solid rgba(163,92,6,.30);
    color: #784204;
    padding: 7px 14px;
    font-size: 12px;
  }
  .toast {
    position: fixed;
    right: 20px;
    bottom: 20px;
    background: var(--text);
    border: 1px solid var(--accent);
    color: #ffffff;
    padding: 8px 14px;
    border-radius: 10px;
    box-shadow: var(--shadow-pop);
    opacity: 0;
    pointer-events: none;
    transition: opacity .2s;
    z-index: 99;
  }
  .toast.show { opacity: 1; }
  .modal {
    position: fixed; inset: 0;
    background: rgba(12, 43, 64, 0.55);
    display: none; align-items: center; justify-content: center;
    z-index: 100;
  }
  .modal.open { display: flex; }
  .modal-inner {
    background: var(--panel2);
    border: 1px solid var(--border-strong);
    border-radius: 12px;
    box-shadow: var(--shadow-pop);
    padding: 16px;
    max-width: 90vw;
    max-height: 90vh;
    overflow: auto;
    text-align: center;
  }
  .modal-inner img { max-width: 512px; max-height: 512px; border-radius: 6px; image-rendering: auto; }
  details { margin-top: 4px; }
  summary { cursor: pointer; color: var(--focus); font-size: 11px; }
  .occ-list { margin: 4px 0 0 0; padding-left: 16px; color: var(--muted); font-size: 11px; }
</style>
</head>
<body>
<header>
  <div>
    <h1 id="hdrTitle">XC2 PBR 资产工作台</h1>
    <div class="subtitle" id="hdrSub"></div>
  </div>
  <div class="tabs">
    <button class="btn active" id="tabList" onclick="setView('list')">唯一编号清单（去重）</button>
    <button class="btn" id="tabGroups" onclick="setView('groups')">按材质组成套查看</button>
    <button class="btn primary" id="btnExportSel" onclick="exportSelectedPlan()">导出已勾选清单 (0)</button>
  </div>
</header>

<div class="container">
  <div class="stats-grid" id="statsGrid"></div>

  <div class="toolbar">
    <input type="search" id="qSearch" placeholder="搜索 16位哈希 / 官方资源名 / 材质名 / 地图代号 (如 ma07a)..." oninput="render()" />
    <select id="fScope" onchange="render()">
      <option value="all">全部影响范围</option>
      <option value="exclusive">🟢 仅当前地图独占</option>
      <option value="shared">🟡 跨地图共享</option>
      <option value="global">🔴 全局公共资产</option>
    </select>
    <select id="fRole" onchange="render()">
      <option value="all">全部通道角色</option>
      <option value="albedo">Albedo / 颜色</option>
      <option value="normal">Normal / 法线</option>
      <option value="alpha">Early-Z / Alpha 蒙版</option>
      <option value="scalar">Gloss / AO / 打包数据</option>
    </select>
    <select id="fOverride" onchange="render()">
      <option value="all">全部替换状态</option>
      <option value="overridden">✅ 已被本地包替换</option>
      <option value="unoverridden">⬜ 尚未替换</option>
    </select>
    <button class="btn" onclick="resetFilters()">重置筛选</button>
  </div>

  <div id="content"></div>
</div>

<div class="toast" id="toast">已复制</div>
<div class="modal" id="imgModal" onclick="this.classList.remove('open')">
  <div class="modal-inner" onclick="event.stopPropagation()">
    <img id="modalImg" src="" alt="preview" />
    <div id="modalCap" class="mono muted" style="margin-top:8px;"></div>
  </div>
</div>

<script>
const DATA = __PAYLOAD_JSON__;
const ASSETS_BY_HASH = Object.fromEntries(DATA.assets.map(a => [a.hash, a]));
let currentView = 'list';
const selectedHashes = new Set();

function esc(s) {
  return String(s ?? '').replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
}

function showToast(msg) {
  const t = document.getElementById('toast');
  t.textContent = msg;
  t.classList.add('show');
  clearTimeout(window.__toastTimer);
  window.__toastTimer = setTimeout(() => t.classList.remove('show'), 1800);
}

function copyText(text, label) {
  navigator.clipboard.writeText(text).then(() => showToast('已复制 ' + label + ': ' + text));
}

function openImg(src, cap) {
  document.getElementById('modalImg').src = src;
  document.getElementById('modalCap').textContent = cap;
  document.getElementById('imgModal').classList.add('open');
}

function toggleSelect(hash, checked) {
  if (checked) selectedHashes.add(hash);
  else selectedHashes.delete(hash);
  document.getElementById('btnExportSel').textContent = `导出已勾选清单 (${selectedHashes.size})`;
}

function mapLabel(code) {
  const n = DATA.map_labels[code];
  return n ? `${code} ${n}` : code;
}

function scopeBadge(a) {
  if (a.scope === 'exclusive') return '<span class="badge b-green">🟢 仅本图独占</span>';
  if (a.scope === 'shared') return `<span class="badge b-yellow">🟡 跨 ${a.maps.length} 图共享</span>`;
  return `<span class="badge b-red">🔴 全局公共 (${a.maps.length}图)</span>`;
}

function roleCategory(a) {
  const r = (a.role || '').toLowerCase();
  const f = (a.rec_fmt || '').toUpperCase();
  if (f === 'BC4_UNORM' || (a.asset_name || '').toLowerCase().includes('_alp')) return 'alpha';
  if (r.includes('normal')) return 'normal';
  if (r.includes('albedo') || f === 'BC7_SRGB') return 'albedo';
  return 'scalar';
}

function matchesFilter(a) {
  const q = document.getElementById('qSearch').value.trim().toLowerCase();
  const sc = document.getElementById('fScope').value;
  const rl = document.getElementById('fRole').value;
  const ov = document.getElementById('fOverride').value;

  if (sc !== 'all' && a.scope !== sc) return false;
  if (rl !== 'all' && roleCategory(a) !== rl) return false;
  if (ov === 'overridden' && !a.override) return false;
  if (ov === 'unoverridden' && a.override) return false;

  if (q) {
    const hay = [
      a.hash, a.asset_name, ...(a.materials || []), ...(a.maps || []),
      ...(a.models || []), a.role, a.orig_fmt, a.rec_fmt,
      a.override ? a.override.pack : ''
    ].join(' ').toLowerCase();
    if (!hay.includes(q)) return false;
  }
  return true;
}

function resetFilters() {
  document.getElementById('qSearch').value = '';
  document.getElementById('fScope').value = 'all';
  document.getElementById('fRole').value = 'all';
  document.getElementById('fOverride').value = 'all';
  render();
}

function setView(v) {
  currentView = v;
  document.getElementById('tabList').classList.toggle('active', v === 'list');
  document.getElementById('tabGroups').classList.toggle('active', v === 'groups');
  render();
}

function impactHtml(a) {
  let html = scopeBadge(a);
  if (a.other_maps && a.other_maps.length > 0) {
    html += '<div class="map-list"><span class="muted">还会影响：</span>';
    const shown = a.other_maps.slice(0, 8);
    for (const m of shown) {
      html += `<span class="badge b-gray">${esc(mapLabel(m))}</span>`;
    }
    if (a.other_maps.length > 8) {
      html += `<span class="badge b-gray">+${a.other_maps.length - 8} 张图</span>`;
    }
    html += '</div>';
  } else if (a.models && a.models.length > 0) {
    html += `<div class="muted">模型引用：${esc(a.models.slice(0, 3).join(', '))}</div>`;
  } else {
    html += '<div class="muted">未在其他已索引地图中出现，可放心修改</div>';
  }
  if (a.occurrences && a.occurrences.length > 1) {
    html += `<details><summary>查看全部 ${a.occurrences.length} 处来源</summary><ul class="occ-list">`;
    for (const o of a.occurrences) {
      const loc = o.map ? mapLabel(o.map) : (o.model || '?');
      html += `<li><b>[${esc(loc)}]</b> ${esc(o.source)} - ${esc(o.name)}</li>`;
    }
    html += '</ul></details>';
  }
  return html;
}

function overrideHtml(a) {
  if (!a.override) return '<span class="badge b-gray">未替换</span>';
  const conflict = a.override_count > 1 ? `<div class="muted">⚠️ 共 ${a.override_count} 个包定义此哈希（当前胜出）</div>` : '';
  return `<span class="badge b-green">✅ 已替换</span><div class="mono" style="margin-top:3px;">${esc(a.override.pack)}</div><div class="muted mono">${esc(a.override.file)}</div>${conflict}`;
}

function thumbHtml(a) {
  if (a.thumb) {
    return `<div class="thumb-box"><img src="${a.thumb}" alt="${esc(a.hash)}" onclick="openImg('${a.thumb}', '${esc(a.hash)} | ${esc(a.asset_name)} (${a.width}x${a.height} ${esc(a.orig_fmt)})')" /></div>`;
  }
  return `<div class="thumb-box"><div class="thumb-ph">${a.width}×${a.height}<br/>${esc(a.orig_fmt)}</div></div>`;
}

function renderListView() {
  const rows = DATA.assets.filter(matchesFilter);
  if (!rows.length) {
    return '<div class="stat-card" style="text-align:center;padding:32px;color:var(--muted);">没有匹配当前筛选条件的资产。</div>';
  }
  let html = `<table>
    <thead><tr>
      <th style="width:28px;">选</th>
      <th style="width:70px;">预览</th>
      <th style="width:210px;">唯一编号 (16-hex Hash)</th>
      <th>官方资产 / 材质 / 规格</th>
      <th style="width:200px;">通道角色 & 推荐 DDS</th>
      <th style="width:310px;">跨地图影响范围</th>
      <th style="width:190px;">本地 tex_override 状态</th>
    </tr></thead><tbody>`;

  for (const a of rows) {
    const chk = selectedHashes.has(a.hash) ? 'checked' : '';
    const mats = (a.materials || []).slice(0, 3).join(', ');
    html += `<tr>
      <td><input type="checkbox" ${chk} onchange="toggleSelect('${a.hash}', this.checked)" /></td>
      <td>${thumbHtml(a)}</td>
      <td>
        <div class="hash-cell">
          <div class="hash-row">
            <span class="mono" style="color:var(--accent);font-weight:600;">${esc(a.hash)}</span>
            <button class="btn xs" onclick="copyText('${a.hash}', 'Hash')">复制</button>
          </div>
          <div><button class="btn xs" onclick="copyText('${esc(a.suggested_filename)}', '推荐文件名')">复制标准文件名</button></div>
          <div class="muted">帧使用 ${a.frame_uses} 次 · 出现于组 #${a.group_ranks.slice(0,4).join(', #')}</div>
        </div>
      </td>
      <td>
        <div style="font-weight:600;">${esc(a.asset_name)}</div>
        <div class="muted">${mats ? '材质：' + esc(mats) : ''}</div>
        <div class="muted mono" style="margin-top:3px;">${a.width}×${a.height} · 原格式 ${esc(a.orig_fmt)}</div>
      </td>
      <td>
        <span class="badge b-blue">${esc(a.role)}</span>
        <span class="badge b-purple">${esc(a.rec_fmt)}</span>
        <div class="muted" style="margin-top:3px;">${esc(a.rec_tip)}</div>
        ${a.swizzles && a.swizzles.length ? `<div class="muted mono">swizzle: ${esc(a.swizzles.join(','))}</div>` : ''}
      </td>
      <td>${impactHtml(a)}</td>
      <td>${overrideHtml(a)}</td>
    </tr>`;
  }
  html += '</tbody></table>';
  return html;
}

function renderGroupsView() {
  let html = '';
  let shown = 0;
  for (const g of DATA.groups) {
    const matchedTex = g.textures
      .map(t => ({ slot: t.slot, swizzles: t.swizzles, asset: ASSETS_BY_HASH[t.hash] }))
      .filter(x => x.asset && matchesFilter(x.asset));
    if (!matchedTex.length) continue;
    shown++;
    html += `<div class="group-card">
      <div class="group-hdr">
        <div>
          <b>材质组 #${g.rank}</b>
          <span class="mono muted" style="margin-left:8px;">fs=${esc(g.fs_hash)}</span>
        </div>
        <div class="muted">绘制 ${g.draw_count} 次 · 权重分 ${g.score} · 覆盖视角 ${g.camera_hits}</div>
      </div>`;
    for (const w of g.warnings || []) {
      html += `<div class="warn-banner">⚠️ ${esc(w)}</div>`;
    }
    html += `<table><thead><tr>
      <th style="width:64px;">槽位</th>
      <th style="width:70px;">预览</th>
      <th style="width:200px;">唯一编号</th>
      <th>官方资产 & 推荐 DDS</th>
      <th style="width:300px;">跨地图影响范围</th>
      <th style="width:170px;">本地替换</th>
    </tr></thead><tbody>`;
    for (const item of matchedTex) {
      const a = item.asset;
      html += `<tr>
        <td class="mono muted">${esc(item.slot)}</td>
        <td>${thumbHtml(a)}</td>
        <td>
          <div class="hash-row">
            <span class="mono" style="color:var(--accent);">${esc(a.hash)}</span>
            <button class="btn xs" onclick="copyText('${a.hash}', 'Hash')">复制</button>
          </div>
          <div class="muted mono">${a.width}×${a.height} ${esc(a.orig_fmt)}</div>
        </td>
        <td>
          <div><b>${esc(a.asset_name)}</b></div>
          <div style="margin-top:3px;">
            <span class="badge b-blue">${esc(a.role)}</span>
            <span class="badge b-purple">${esc(a.rec_fmt)}</span>
          </div>
          <div class="muted">${esc(a.rec_tip)}</div>
        </td>
        <td>${impactHtml(a)}</td>
        <td>${overrideHtml(a)}</td>
      </tr>`;
    }
    html += '</tbody></table></div>';
  }
  if (!shown) {
    return '<div class="stat-card" style="text-align:center;padding:32px;color:var(--muted);">没有匹配当前筛选条件的材质组。</div>';
  }
  return html;
}

function exportSelectedPlan() {
  if (selectedHashes.size === 0) {
    showToast('请先在清单左侧勾选至少 1 个资产');
    return;
  }
  const items = Array.from(selectedHashes).map(h => {
    const a = ASSETS_BY_HASH[h];
    return {
      hash: a.hash,
      asset_name: a.asset_name,
      role: a.role,
      recommended_dds_fmt: a.rec_fmt,
      suggested_filename: a.suggested_filename,
      scope: a.scope,
      affected_maps: a.maps,
      source_image: ""
    };
  });
  const payload = {
    pack: {
      dir: `custom_${DATA.map_res}_2k`,
      name: `${DATA.map_name} Custom 2K Pack`,
      version: "1.0.0",
      enabled: true,
      priority: 50,
      map_res: DATA.map_res
    },
    targets: items
  };
  const blob = new Blob([JSON.stringify(payload, null, 2)], { type: 'application/json' });
  const a = document.createElement('a');
  a.href = URL.createObjectURL(blob);
  a.download = `${DATA.map_res}_selected_assets.json`;
  a.click();
  showToast(`已导出 ${items.length} 项资产清单 JSON`);
}

function render() {
  document.getElementById('content').innerHTML = currentView === 'list' ? renderListView() : renderGroupsView();
}

(function init() {
  document.getElementById('hdrTitle').textContent = `XC2 PBR 资产工作台 - ${DATA.map_name} (${DATA.map_res})`;
  document.getElementById('hdrSub').textContent =
    `天气=${DATA.weather_id} · 视角=${DATA.camera_count} · Top ${DATA.shown_groups}/${DATA.total_groups} 材质组 · 全图跨场景字典覆盖 ${DATA.maps_indexed_count} 张地图`;

  const s = DATA.stats;
  document.getElementById('statsGrid').innerHTML = `
    <div class="stat-card"><div class="stat-val">${s.total_unique}</div><div class="stat-lbl">当前场景唯一贴图</div></div>
    <div class="stat-card"><div class="stat-val" style="color:var(--green);">${s.overridden}</div><div class="stat-lbl">已被 tex_override 替换</div></div>
    <div class="stat-card"><div class="stat-val" style="color:var(--green);">${s.exclusive}</div><div class="stat-lbl">🟢 仅本图独占（安全改）</div></div>
    <div class="stat-card"><div class="stat-val" style="color:var(--yellow);">${s.shared}</div><div class="stat-lbl">🟡 跨地图共享（留意影响）</div></div>
    <div class="stat-card"><div class="stat-val" style="color:var(--red);">${s.global}</div><div class="stat-lbl">🔴 全局公共资产</div></div>
    <div class="stat-card"><div class="stat-val" style="color:var(--accent);">${s.with_thumb}</div><div class="stat-lbl">已附带原图缩略图</div></div>
  `;
  render();
})();
</script>
</body>
</html>
"""


def write_workbench_html(
    out_path: Path,
    blueprint: dict,
    hash_dict_raw: dict,
    export_dir: Path,
    override_dir: Path,
    map_labels: dict[str, str] | None = None,
) -> dict:
    payload = build_workbench_payload(blueprint, hash_dict_raw, export_dir, override_dir, map_labels)
    title = f"{payload['map_name']} ({payload['map_res']})"
    payload_json = json.dumps(payload, ensure_ascii=False).replace("</", "<\\/")
    html = HTML_TEMPLATE.replace("__TITLE__", title).replace("__PAYLOAD_JSON__", payload_json)
    out_path.write_text(html, encoding="utf-8")
    return payload
