#!/usr/bin/env python3
"""
XC2 PBR Live Workbench Server - Local Web UI for Real-Time Game Sync.

Features:
  1. Watches `work/scene_scan/picked_asset.json` (written live by in-game Deep Pick)
     and automatically displays the clicked surface's layers, thumbnails (decoded
     directly from local bf2.ard), official names, channel roles, and cross-map impact.
  2. Sends live commands via `work/scene_scan/workbench_cmd.json` to the running game:
     - Magenta highlight (with smart auto-linking to sibling Albedo when clicking
       Normal/Gloss/AO/BC4 mask textures, plus clear user explanation)
     - Clear highlight / Remote Scene Scan / Hot Reload Textures
  3. Built-in CC0 asset search links (ambientCG / Poly Haven) tailored to the clicked material.
  4. Drag-and-drop CC0 `.zip` (or single PNG/JPG) importer: auto-detects Color,
     NormalGL / NormalDX (auto-flips G channel to OpenGL +Y), Roughness -> Gloss,
     AO, Opacity/Alpha, matches original albedo tone, encodes pre-mipped DDS into
     `work/tex_override/90_workbench_draft/`, and auto-triggers in-game Hot Reload.
"""
from __future__ import annotations

import argparse
import base64
import errno
import io
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time
import urllib.parse
import webbrowser
import zipfile
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import numpy as np
from PIL import Image

PBR_DIR = Path(__file__).resolve().parent
if str(PBR_DIR) not in sys.path:
    sys.path.insert(0, str(PBR_DIR))
import pbr_layout as layout  # noqa: E402

IS_INSTALLED_LAYOUT = layout.IS_INSTALLED_LAYOUT
APP_ROOT = layout.APP_ROOT
REPO_ROOT = layout.REPO_ROOT
WORK_BASE = layout.WORK_BASE
SCAN_DIR = layout.SCAN_DIR
EXPORT_DIR = layout.EXPORT_DIR
REF_KIT_DIR = layout.REF_KIT_DIR
OVERRIDE_DIR = layout.OVERRIDE_DIR
DRAFT_PACK_DIR = layout.DRAFT_PACK_DIR
HASH_DICT_PATH = SCAN_DIR / "hash_dict.json"
PICKED_PATH = SCAN_DIR / "picked_asset.json"
CMD_PATH = SCAN_DIR / "workbench_cmd.json"
ALIVE_PATH = SCAN_DIR / "workbench_alive.json"
THUMB_DIR = SCAN_DIR / "thumbs"

import build_hash_dict  # noqa: E402
import dds_codec  # noqa: E402
import decode_scene_scan  # noqa: E402
import mibl_thumb  # noqa: E402
import pack_spec  # noqa: E402
import workbench_html  # noqa: E402


def _detect_workbench_version() -> str:
    """Read version from PAYLOAD-VERSION (installed) or launcher tauri.conf.json (dev)."""
    try:
        pv = APP_ROOT / "PAYLOAD-VERSION"
        if pv.is_file():
            txt = pv.read_text(encoding="utf-8", errors="ignore").strip()
            if txt:
                return txt
    except Exception:
        pass
    try:
        tc = APP_ROOT / "launcher" / "src-tauri" / "tauri.conf.json"
        if tc.is_file():
            ver = str(json.loads(tc.read_text(encoding="utf-8")).get("version", "")).strip()
            if ver:
                return ver
    except Exception:
        pass
    return "dev"


WORKBENCH_VERSION = _detect_workbench_version()


def _detect_romfs_for_layout() -> Path:
    if IS_INSTALLED_LAYOUT:
        cand = APP_ROOT / "romfs"
        if (cand / "bf2.ard").exists():
            return cand
    return build_hash_dict.detect_default_romfs()


class WorkbenchState:
    def __init__(self) -> None:
        self.hash_dict_raw: dict = {}
        self.hashes: dict[str, dict] = {}
        self.map_labels: dict[str, str] = {}
        self.romfs_dir: Path = _detect_romfs_for_layout()
        self.ard = mibl_thumb.ArdThumbnailExtractor(self.romfs_dir, THUMB_DIR)
        self.spirv_cross = decode_scene_scan.find_spirv_cross()
        self.fs_cache: dict[str, dict] = {}
        self.index_building: bool = False
        self.index_error: str = ""
        self.reload_dict()

    def start_build_index(self) -> tuple[bool, str]:
        if self.index_building:
            return (False, "already_running")
        if not (self.romfs_dir / "bf2.ard").exists():
            return (False, f"romfs not found: {self.romfs_dir}")
        self.index_building = True
        self.index_error = ""

        def _worker() -> None:
            try:
                SCAN_DIR.mkdir(parents=True, exist_ok=True)
                script = PBR_DIR / "build_hash_dict.py"
                kwargs: dict = {}
                if sys.platform == "win32":
                    kwargs["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0x08000000)
                proc = subprocess.run(
                    [sys.executable, str(script), "--all-maps", "--romfs", str(self.romfs_dir), "--out", str(HASH_DICT_PATH)],
                    capture_output=True,
                    text=True,
                    **kwargs,
                )
                if proc.returncode != 0:
                    self.index_error = (proc.stderr or proc.stdout or f"exit {proc.returncode}")[-400:]
                else:
                    self.reload_dict()
            except Exception as exc:
                self.index_error = str(exc)
            finally:
                self.index_building = False

        threading.Thread(target=_worker, daemon=True).start()
        return (True, "started")

    def reload_dict(self) -> None:
        if HASH_DICT_PATH.exists():
            try:
                self.hash_dict_raw = json.loads(HASH_DICT_PATH.read_text(encoding="utf-8"))
                self.hashes = self.hash_dict_raw.get("hashes", self.hash_dict_raw)
                self.map_labels = dict(self.hash_dict_raw.get("map_labels", {}))
            except Exception:
                self.hash_dict_raw = {}
                self.hashes = {}
                self.map_labels = {}

    def get_fs_slots(self, fs_hash: str) -> dict:
        if not fs_hash or not self.spirv_cross:
            return {}
        if fs_hash not in self.fs_cache:
            spv = decode_scene_scan.DEFAULT_SPV_DIR / f"{fs_hash}.spv"
            self.fs_cache[fs_hash] = decode_scene_scan.decode_fs_slots(spv, self.spirv_cross)
        return self.fs_cache[fs_hash]

    def get_thumb_path(self, tex_hash: str) -> Path | None:
        h = tex_hash.lower()
        exp = sorted(EXPORT_DIR.glob(f"{h}_*.png")) if EXPORT_DIR.exists() else []
        if exp:
            return exp[-1]
        dinfo = self.hashes.get(h, {})
        src = str(dinfo.get("source", ""))
        return self.ard.get_or_build_thumbnail(h, src, max_dim=128)

    def suggest_cc0_query(self, names: list[str], models: list[str] | None = None) -> tuple[str, str, str, bool]:
        """Return (cc0_query, cat_zh, cat_en, is_character_or_actor)."""
        joined = " ".join(list(names) + list(models or [])).upper()
        # Character / Blade / NPC / Enemy / Weapon models first (never misclassify as ground!)
        if re.search(r"\bBL\d{3,}", joined):
            return ("Fabric", "异刃角色材质", "Blade Character", True)
        if re.search(r"\bPC\d{3,}", joined):
            return ("Fabric", "主角角色材质", "Playable Character", True)
        if re.search(r"\bNP\d{3,}", joined):
            return ("Fabric", "NPC 角色材质", "NPC Character", True)
        if re.search(r"\bEN\d{3,}", joined):
            return ("Leather", "敌人 / 怪物材质", "Enemy / Monster", True)
        if re.search(r"\bWP\d{3,}", joined) or "_WEP" in joined or "_WPN" in joined:
            return ("Metal", "武器材质", "Weapon", True)
        if any(k in joined for k in ("_BODY_", "_FACE_", "_HAIR_", "_EYE_")):
            return ("Fabric", "角色模型材质", "Character Model", True)

        rules = [
            (("GRASS", "LAWN", "TURF"), ("Grass", "草地 / 草皮", "Grass / Turf")),
            (("LEAF", "FOLIAGE", "PLNT", "VINE", "BUSH"), ("Foliage", "立草 / 植被 / 树叶", "Foliage / Leaves")),
            (("MOSS",), ("Moss", "苔藓", "Moss")),
            (("BARK", "TRUNK", "WOOD", "TREE"), ("Bark", "树皮 / 木材", "Bark / Wood")),
            (("ROCK", "STONE", "CLIFF", "TERRACE", "ROK"), ("Rock", "岩石 / 悬崖", "Rock / Cliff")),
            (("SOIL", "DIRT", "MUD", "SAND", "GRD"), ("Ground", "泥土 / 地面", "Soil / Ground")),
            (("WATER", "SEA", "RIVER"), ("Water", "水面法线", "Water Surface")),
            (("METAL", "BRASS", "IRON", "SHIP", "TANK", "FENCE"), ("Metal", "金属 / 船体", "Metal / Hull")),
            (("BRICK", "WALL", "TILE", "FLOOR", "BRIDGE"), ("Bricks", "砖石 / 建筑地板", "Bricks / Architecture")),
            (("CLOUD", "SKY"), ("Cloud", "云海 / 天空", "Cloud Sea / Sky")),
        ]
        for keys, (q, zh, en) in rules:
            if any(k in joined for k in keys):
                return (q, zh, en, False)
        return ("Ground", "通用场景材质", "General Scene Material", False)

    @staticmethod
    def classify_texture_semantics(
        asset_name: str, orig_fmt: str, base_role: str
    ) -> tuple[str, str, str, str, bool]:
        """
        Return (role, role_zh, role_en, rec_fmt, is_color_vis).
        Explicit XC2 channel suffixes always override generic heuristics so
        e.g. BL000401_BODY_NRM / _MTL / _MSK are never misclassified as Albedo.
        """
        up = asset_name.upper()
        fmt_up = orig_fmt.upper()

        if any(k in up for k in ("_NRM", "_NORM", "NORMAL")) or fmt_up.startswith("RGTC2"):
            is_bc5 = fmt_up.startswith("RGTC2")
            return (
                "NormalGL (XY)" if is_bc5 else "NormalGL (RGB)",
                "法线贴图",
                "Normal Map",
                "BC5_UNORM" if is_bc5 else "BC7_UNORM",
                False,
            )
        if "_GLO_MSK" in up or "_EMI_MSK" in up:
            return ("Emissive Mask", "自发光蒙版", "Emissive Mask", "BC7_UNORM", False)
        if "_GLO_COL" in up or "_EMI" in up or "EMISSIVE" in up:
            return ("Emissive (RGB)", "自发光底色", "Emissive Color", "BC7_SRGB", True)
        if re.search(r"(^|_)(MTL|MET|METAL|SPEC)(_|$|\d)", up):
            return ("Metallic / Spec", "金属度 / 高光", "Metallic / Specular", "BC7_UNORM", False)
        if any(k in up for k in ("_ALP", "ALPHA")) or fmt_up.startswith("RGTC1"):
            return ("Alpha/Early-Z Mask (.r)", "镂空 / 透明蒙版", "Cutout / Alpha Mask", "BC4_UNORM", False)
        if "_MSK" in up or "_MASK" in up:
            return ("Material Mask", "材质区域蒙版", "Material Region Mask", "BC7_UNORM", False)
        if re.search(r"(^|_)(AO|OCC)(_|$|\d)", up):
            return ("AO / Cavity", "环境光遮蔽", "Ambient Occlusion", "BC7_UNORM", False)
        if any(k in up for k in ("_GLS", "_GLOSS", "_RGH", "_ROUGH", "_PRM")):
            return ("Gloss / Roughness", "光泽度 / 粗糙度", "Gloss / Roughness", "BC7_UNORM", False)
        if re.fullmatch(r"TEMP\d+", up):
            return ("Packed PRM / Temp", "多通道参数图 (光泽/AO/蒙版)", "Packed Param (Gloss/AO/Mask)", "BC7_UNORM", False)
        if any(k in up for k in ("_COL", "ALBEDO", "DIFF", "BASECOLOR", "LAWN", "GRASS", "ROCK")):
            return ("Albedo (RGB)", "基础底色", "Base Color", "BC7_SRGB", True)

        # Fallback to PNG/shader heuristic role
        rec_fmt, _ = workbench_html.recommend_dds_format(base_role, orig_fmt, asset_name)
        rl = base_role.lower()
        is_color = (rec_fmt == "BC7_SRGB") or ("albedo" in rl)
        if "normal" in rl:
            return (base_role, "法线贴图", "Normal Map", rec_fmt, False)
        if "albedo" in rl:
            return (base_role, "基础底色", "Base Color", "BC7_SRGB", True)
        if "alpha" in rl or "mask" in rl:
            return (base_role, "蒙版通道", "Mask Channel", rec_fmt, False)
        if "packed" in rl:
            return (base_role, "多通道打包", "Channel-Packed", rec_fmt, False)
        if "scalar" in rl:
            return (base_role, "单通道参数 / 蒙版", "Scalar Param / Mask", rec_fmt, False)
        if "color/normal" in rl:
            return (base_role, "色彩或法线待确认", "Color or Normal", rec_fmt, False)
        return (base_role or "Unknown", "未知通道", "Unknown Channel", rec_fmt, is_color)

    @staticmethod
    def annotate_asset_name(asset_name: str, role_zh: str, role_en: str) -> tuple[str, str]:
        """Build concise bilingual parenthetical notes while keeping the raw asset name intact."""
        if not asset_name or asset_name == "?":
            return (role_zh, role_en)
        up = asset_name.upper()
        zh_parts: list[str] = []
        en_parts: list[str] = []

        if re.match(r"^BL\d+", up):
            zh_parts.append("异刃")
            en_parts.append("Blade")
        elif re.match(r"^PC\d+", up):
            zh_parts.append("主角")
            en_parts.append("Player")
        elif re.match(r"^NP\d+", up):
            zh_parts.append("NPC")
            en_parts.append("NPC")
        elif re.match(r"^EN\d+", up):
            zh_parts.append("敌人")
            en_parts.append("Enemy")
        elif re.match(r"^WP\d+", up):
            zh_parts.append("武器")
            en_parts.append("Weapon")
        elif re.match(r"^MA\d+", up):
            zh_parts.append("场景")
            en_parts.append("Map")
        elif re.fullmatch(r"TEMP\d+", up):
            zh_parts.append("临时/参数图")
            en_parts.append("Temp/Param")

        part_rules = (
            ("_BODY", "身体/服装", "Body/Outfit"),
            ("_FACE", "面部", "Face"),
            ("_HAIR", "头发", "Hair"),
            ("_EYE", "眼睛", "Eye"),
            ("_GLO", "自发光", "Glow"),
            ("_WING", "翅膀", "Wing"),
            ("_ACC", "饰品", "Accessory"),
            ("_WEP", "武器", "Weapon"),
            ("_WPN", "武器", "Weapon"),
        )
        for tok, pzh, pen in part_rules:
            if tok in up:
                zh_parts.append(pzh)
                en_parts.append(pen)
                break

        if role_zh and role_zh not in zh_parts:
            zh_parts.append(role_zh)
        if role_en and role_en not in en_parts:
            en_parts.append(role_en)
        return (" · ".join(zh_parts), " · ".join(en_parts))

    def enrich_picked(self) -> dict:
        if not PICKED_PATH.exists():
            return {
                "available": False,
                "mtime": 0,
                "maps_indexed_count": len(self.hash_dict_raw.get("maps_indexed", [])),
                "hashes_count": len(self.hashes),
                "romfs_found": (self.romfs_dir / "bf2.ard").exists(),
                "index_building": self.index_building,
                "index_error": self.index_error,
            }
        mtime = PICKED_PATH.stat().st_mtime
        raw = json.loads(PICKED_PATH.read_text(encoding="utf-8"))
        overrides = workbench_html.scan_tex_overrides(OVERRIDE_DIR)
        cur_map = str(raw.get("map_res", "") or "")
        labels = dict(self.map_labels)
        if cur_map and raw.get("map_name") and cur_map not in labels:
            labels[cur_map] = str(raw["map_name"])

        layers_out = []
        for h in raw.get("hits", []):
            fs = str(h.get("fs_hash", ""))
            slot_map = self.get_fs_slots(fs)
            texs_out = []
            albedo_hashes = []
            layer_names = []
            layer_models = []
            has_albedo = False
            has_bc4_alpha = False

            for t in h.get("textures", []):
                if t.get("is_rt"):
                    continue
                th = str(t.get("hash", "")).lower()
                if not th or th == "0000000000000000":
                    continue
                slot = str(t.get("slot", ""))
                sw_info = slot_map.get(slot, {})
                sws = sw_info.get("swizzles", [])
                cls = decode_scene_scan.classify_exported_png(th, EXPORT_DIR, sws)
                dinfo = self.hashes.get(th, {})
                asset_name = dinfo.get("name") or "?"
                layer_names.append(asset_name)
                models_list = list(dinfo.get("models", []))
                layer_models.extend(models_list)
                orig_fmt = str(t.get("fmt") or dinfo.get("fmt") or "?")
                base_role = cls.get("role") or "Unknown"
                role, role_zh, role_en, rec_fmt, is_color_vis = self.classify_texture_semantics(
                    asset_name, orig_fmt, base_role
                )
                asset_note_zh, asset_note_en = self.annotate_asset_name(asset_name, role_zh, role_en)
                _, rec_tip = workbench_html.recommend_dds_format(role, orig_fmt, asset_name)

                if is_color_vis:
                    has_albedo = True
                    albedo_hashes.append({"hash": th, "name": asset_name})
                if rec_fmt == "BC4_UNORM" or "_alp" in asset_name.lower():
                    has_bc4_alpha = True

                raw_maps = list(dinfo.get("maps", []))
                other_maps = [m for m in raw_maps if m != cur_map]
                maps_list = sorted(set(raw_maps + ([cur_map] if (cur_map and not models_list) else [])))
                if models_list and not other_maps:
                    scope = "model"
                elif not other_maps:
                    scope = "exclusive"
                elif len(other_maps) >= 4:
                    scope = "global"
                else:
                    scope = "shared"

                ov_list = overrides.get(th, [])
                active_ov = next((x for x in ov_list if x["enabled"]), None)

                texs_out.append(
                    {
                        "slot": slot,
                        "hash": th,
                        "asset_name": asset_name,
                        "asset_note_zh": asset_note_zh,
                        "asset_note_en": asset_note_en,
                        "materials": list(dinfo.get("materials", []))[:6],
                        "width": int(t.get("width", dinfo.get("width", 0))),
                        "height": int(t.get("height", dinfo.get("height", 0))),
                        "orig_fmt": orig_fmt,
                        "role": role,
                        "role_zh": role_zh,
                        "role_en": role_en,
                        "swizzles": sws,
                        "rec_fmt": rec_fmt,
                        "rec_tip": rec_tip,
                        "is_color_vis": is_color_vis,
                        "scope": scope,
                        "maps": maps_list,
                        "other_maps": other_maps,
                        "models": models_list[:6],
                        "frame_uses": int(t.get("frame_uses", 0)),
                        "override": active_ov,
                        "override_count": len(ov_list),
                        "has_thumb": self.get_thumb_path(th) is not None,
                    }
                )

            if not texs_out:
                continue
            cc0_q, cat_zh, cat_en, is_actor = self.suggest_cc0_query(layer_names, layer_models)
            warnings = []
            if has_albedo and has_bc4_alpha:
                warnings.append(
                    {
                        "zh": "同层含独立 Early-Z BC4 镂空蒙版，替换颜色贴图时请成套替换蒙版",
                        "en": "Layer includes a separate Early-Z BC4 cutout mask; replace the mask together with Albedo",
                    }
                )
            layers_out.append(
                {
                    "layer": h.get("layer", 0),
                    "pass_kind": h.get("pass_kind", 0),
                    "draw_index": h.get("draw_index", 0),
                    "fs_hash": fs,
                    "fs_frame_uses": h.get("fs_frame_uses", 0),
                    "albedo_hashes": albedo_hashes,
                    "cc0_query": cc0_q,
                    "cc0_category": cat_zh,
                    "cc0_category_zh": cat_zh,
                    "cc0_category_en": cat_en,
                    "is_actor": is_actor,
                    "warnings": warnings,
                    "textures": texs_out,
                }
            )

        return {
            "available": True,
            "mtime": mtime,
            "request_id": raw.get("request_id", 0),
            "map_res": cur_map,
            "map_name": labels.get(cur_map, raw.get("map_name", cur_map)),
            "weather_id": raw.get("weather_id", 0),
            "qx": raw.get("qx", 0),
            "qy": raw.get("qy", 0),
            "status": raw.get("status", ""),
            "map_labels": labels,
            "maps_indexed_count": len(self.hash_dict_raw.get("maps_indexed", [])),
            "hashes_count": len(self.hashes),
            "romfs_found": (self.romfs_dir / "bf2.ard").exists(),
            "index_building": self.index_building,
            "index_error": self.index_error,
            "layers": layers_out,
        }


STATE = WorkbenchState()


def send_game_cmd(payload: dict) -> None:
    SCAN_DIR.mkdir(parents=True, exist_ok=True)
    payload = {**payload, "ts": time.time()}
    tmp = CMD_PATH.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(payload, ensure_ascii=False), encoding="utf-8")
    os.replace(tmp, CMD_PATH)


def list_override_packs() -> list[dict]:
    """List texture pack folders under OVERRIDE_DIR (plus root loose overrides if present)."""
    out: list[dict] = []
    if not OVERRIDE_DIR.exists():
        return out
    root_dds = sum(1 for p in OVERRIDE_DIR.iterdir() if p.is_file() and p.suffix.lower() == ".dds")
    root_png = sum(1 for p in OVERRIDE_DIR.iterdir() if p.is_file() and p.suffix.lower() == ".png")
    if root_dds + root_png > 0:
        out.append({
            "folder": ".",
            "name": "(root loose overrides)",
            "dds_count": root_dds,
            "png_count": root_png,
            "path": str(OVERRIDE_DIR),
        })
    for d in sorted(OVERRIDE_DIR.iterdir()):
        if not d.is_dir():
            continue
        dds_c = sum(1 for p in d.rglob("*") if p.is_file() and p.suffix.lower() == ".dds")
        png_c = sum(1 for p in d.rglob("*") if p.is_file() and p.suffix.lower() == ".png")
        pname = d.name
        pj = d / "pack.json"
        if pj.exists():
            try:
                meta = json.loads(pj.read_text(encoding="utf-8"))
                if meta.get("name"):
                    pname = str(meta["name"])
            except Exception:
                pass
        out.append({
            "folder": d.name,
            "name": pname,
            "dds_count": dds_c,
            "png_count": png_c,
            "path": str(d),
        })
    return out


def _is_safe_open_dir(target: Path) -> bool:
    try:
        res = target.resolve()
        for base in (REF_KIT_DIR, OVERRIDE_DIR):
            b = base.resolve()
            if res == b or b in res.parents:
                return True
    except Exception:
        return False
    return False


def _load_image_bytes(data: bytes, size: int, is_rgb: bool) -> np.ndarray:
    im = Image.open(io.BytesIO(data)).resize((size, size), Image.LANCZOS)
    arr = np.array(im, dtype=np.float32)
    if arr.max() > 255.0:
        arr /= 65535.0
    else:
        arr /= 255.0
    if is_rgb:
        if arr.ndim == 2:
            arr = np.stack([arr] * 3, axis=-1)
        else:
            arr = arr[:, :, :3]
    else:
        arr = arr[:, :, 0] if arr.ndim == 3 else arr
    return arr


def import_cc0_bundle(
    filename: str,
    file_bytes: bytes,
    targets: dict,
    *,
    size: int = 2048,
    match_tone: bool = True,
    normal_strength: float = 0.85,
) -> dict:
    """
    Accept a CC0 `.zip` (ambientCG / Poly Haven) or a single PNG/JPG image,
    auto-detect PBR channels, flip NormalDX -> NormalGL if needed, convert
    Roughness -> Gloss, encode pre-mipped DDS into `90_workbench_draft/`,
    and trigger live in-game Hot Reload.
    """
    DRAFT_PACK_DIR.mkdir(parents=True, exist_ok=True)
    pjson = DRAFT_PACK_DIR / "pack.json"
    if not pjson.exists():
        pjson.write_text(
            json.dumps(
                {
                    "name": "Workbench Live Draft (工作台实时草稿包)",
                    "version": "1.0.0",
                    "author": "Local User",
                    "enabled": True,
                    "priority": 90,
                    "description": "Auto-generated by XC2 PBR Live Workbench for instant preview.",
                },
                indent=2,
                ensure_ascii=False,
            )
            + "\n",
            encoding="utf-8",
        )

    lower_name = filename.lower()
    channels: dict[str, tuple[str, bytes]] = {}
    notes: list[str] = []

    if lower_name.endswith(".zip"):
        with zipfile.ZipFile(io.BytesIO(file_bytes)) as zf:
            for info in zf.infolist():
                if info.is_dir():
                    continue
                bn = Path(info.filename).name
                bl = bn.lower()
                if not bl.endswith((".png", ".jpg", ".jpeg", ".tga", ".webp")):
                    continue
                raw = zf.read(info)
                if any(k in bl for k in ("color", "albedo", "diff", "basecolor", "col.", "_col", "-col")):
                    channels.setdefault("color", (bn, raw))
                elif any(k in bl for k in ("normalgl", "norm_gl", "nor_gl", "nrm_gl")):
                    channels["normal_gl"] = (bn, raw)
                elif any(k in bl for k in ("normaldx", "norm_dx", "nor_dx", "nrm_dx")):
                    channels.setdefault("normal_dx", (bn, raw))
                elif any(k in bl for k in ("normal", "_nrm", "-nrm", "_nor", "-nor")):
                    channels.setdefault("normal_gl", (bn, raw))
                elif any(k in bl for k in ("rough", "_rgh", "-rgh")):
                    channels.setdefault("roughness", (bn, raw))
                elif any(k in bl for k in ("ambientocclusion", "_ao", "-ao", "occlusion")):
                    channels.setdefault("ao", (bn, raw))
                elif any(k in bl for k in ("opacity", "alpha", "mask")):
                    channels.setdefault("alpha", (bn, raw))
    else:
        # Single image upload -> bind to the primary target provided
        if targets.get("albedo"):
            channels["color"] = (filename, file_bytes)
        elif targets.get("normal"):
            channels["normal_gl"] = (filename, file_bytes)
        elif targets.get("alpha"):
            channels["alpha"] = (filename, file_bytes)

    written: list[dict] = []
    stem_base = re.sub(r"[^0-9a-zA-Z]+", "_", Path(filename).stem).strip("_").lower()[:24] or "custom"

    # 1. Albedo
    alb_hash = str(targets.get("albedo", "")).strip().lower()
    if alb_hash and "color" in channels:
        cname, cbytes = channels["color"]
        col = _load_image_bytes(cbytes, size, is_rgb=True)
        if match_tone:
            orig_thumb = STATE.get_thumb_path(alb_hash)
            if orig_thumb and orig_thumb.exists():
                orig = np.array(Image.open(orig_thumb).convert("RGB"), dtype=np.float32) / 255.0
                om = orig.mean(axis=(0, 1))
                cm = np.maximum(col.mean(axis=(0, 1)), 1e-4)
                # Gentle 65% blend toward original mean tone to avoid neon/washed look
                scale = 0.35 + 0.65 * (om / cm)
                col = np.clip(col * scale, 0.0, 1.0)
                notes.append(f"Albedo 已参考原图平均色调温和对齐 ({cname})")
        rgba = np.full((size, size, 4), 255, dtype=np.uint8)
        rgba[:, :, :3] = np.round(col * 255.0).astype(np.uint8)
        if "alpha" in channels:
            alp = _load_image_bytes(channels["alpha"][1], size, is_rgb=False)
            rgba[:, :, 3] = np.round(np.clip(alp, 0.0, 1.0) * 255.0).astype(np.uint8)
        out_p = DRAFT_PACK_DIR / f"{alb_hash}_{stem_base}_col_{size}.dds"
        fmt, mips, pbytes = dds_codec.encode_rgba_to_dds(rgba, out_p, "bc7_srgb", is_normal=False)
        written.append({"hash": alb_hash, "role": "Albedo", "file": out_p.name, "fmt": fmt, "mips": mips, "mb": round(pbytes / (1024 * 1024), 2)})

    # 2. Normal (auto-flip DX -> GL if only NormalDX exists)
    nrm_hash = str(targets.get("normal", "")).strip().lower()
    if nrm_hash and ("normal_gl" in channels or "normal_dx" in channels):
        if "normal_gl" in channels:
            nname, nbytes = channels["normal_gl"]
            flip_g = False
        else:
            nname, nbytes = channels["normal_dx"]
            flip_g = True
            notes.append(f"检测到 DirectX 法线 ({nname})，已自动翻转 G 通道适配 XC2 OpenGL +Y")
        nrm = _load_image_bytes(nbytes, size, is_rgb=True)
        if flip_g:
            nrm[:, :, 1] = 1.0 - nrm[:, :, 1]
        v = nrm * 2.0 - 1.0
        v[:, :, 0] *= normal_strength
        v[:, :, 1] *= normal_strength
        v /= np.maximum(np.sqrt(np.sum(v ** 2, axis=-1, keepdims=True)), 1e-6)
        rgba = np.full((size, size, 4), 255, dtype=np.uint8)
        rgba[:, :, :3] = np.clip(np.round((v * 0.5 + 0.5) * 255.0), 0, 255).astype(np.uint8)
        nrm_fmt = str(targets.get("normal_fmt", "bc7_unorm")).lower()
        out_p = DRAFT_PACK_DIR / f"{nrm_hash}_{stem_base}_nrm_{size}.dds"
        fmt, mips, pbytes = dds_codec.encode_rgba_to_dds(rgba, out_p, nrm_fmt, is_normal=True)
        written.append({"hash": nrm_hash, "role": "NormalGL", "file": out_p.name, "fmt": fmt, "mips": mips, "mb": round(pbytes / (1024 * 1024), 2)})

    # 3. Early-Z / Alpha BC4 Mask
    alp_hash = str(targets.get("alpha", "")).strip().lower()
    if alp_hash and "alpha" in channels:
        aname, abytes = channels["alpha"]
        alp = _load_image_bytes(abytes, size, is_rgb=False)
        u8 = np.round(np.clip(alp, 0.0, 1.0) * 255.0).astype(np.uint8)
        rgba = np.full((size, size, 4), 255, dtype=np.uint8)
        rgba[:, :, 0] = u8
        rgba[:, :, 1] = u8
        rgba[:, :, 2] = u8
        out_p = DRAFT_PACK_DIR / f"{alp_hash}_{stem_base}_alp_{size}.dds"
        fmt, mips, pbytes = dds_codec.encode_rgba_to_dds(rgba, out_p, "bc4_unorm", is_normal=False)
        written.append({"hash": alp_hash, "role": "Early-Z Alpha Mask", "file": out_p.name, "fmt": fmt, "mips": mips, "mb": round(pbytes / (1024 * 1024), 2)})
        notes.append(f"已同步生成 Early-Z BC4 镂空蒙版 ({aname})")

    # 4. Gloss / AO scalar if mapped
    gloss_hash = str(targets.get("gloss", "")).strip().lower()
    if gloss_hash and ("roughness" in channels or "ao" in channels):
        rgba = np.full((size, size, 4), 255, dtype=np.uint8)
        if "roughness" in channels:
            rgh = _load_image_bytes(channels["roughness"][1], size, is_rgb=False)
            gloss = np.clip((1.0 - rgh - (1.0 - rgh).mean()) * 1.1 + 0.25, 0.05, 0.65)
            g_u8 = np.round(gloss * 255.0).astype(np.uint8)
            rgba[:, :, 0] = g_u8
            rgba[:, :, 1] = g_u8
            rgba[:, :, 2] = g_u8
            notes.append("已将 Roughness 自动反转为 XC2 Glossiness 并限制合理光泽区间")
        if "ao" in channels:
            ao = _load_image_bytes(channels["ao"][1], size, is_rgb=False)
            rgba[:, :, 1] = np.round(np.clip(ao * 0.94 + 0.06, 0.20, 1.0) * 255.0).astype(np.uint8)
        gfmt = str(targets.get("gloss_fmt", "bc7_unorm")).lower()
        out_p = DRAFT_PACK_DIR / f"{gloss_hash}_{stem_base}_gloss_{size}.dds"
        fmt, mips, pbytes = dds_codec.encode_rgba_to_dds(rgba, out_p, gfmt, is_normal=False)
        written.append({"hash": gloss_hash, "role": "Gloss/AO", "file": out_p.name, "fmt": fmt, "mips": mips, "mb": round(pbytes / (1024 * 1024), 2)})

    if written:
        send_game_cmd({"action": "reload"})
        notes.append("已自动通知运行中的游戏执行热重载 (Hot Reload Textures)")
    return {"ok": len(written) > 0, "written": written, "notes": notes, "detected_channels": sorted(channels.keys())}


LIVE_UI_HTML = r"""<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>XC2 PBR 实时联调工作台 (Live Workbench)</title>
<style>
  :root {
    color-scheme: light;
    --bg: #bfe3f7; --panel: #d9eefb; --panel2: #eef8fe; --sunken: #a5d3ec;
    --border: #8ec4e2; --border-strong: #6aa6c9;
    --text: #0c2b40; --muted: #3d6480; --faint: #6b8fa8;
    --accent: #d0244c; --accent-strong: #b01b3f; --on-accent: #fff5f7;
    --focus: #1667c4; --green: #1a7f6b; --yellow: #a35c06; --red: #c0273c;
    --purple: #6d28d9; --magenta: #b81d98;
    --shadow-card: 0 1px 2px rgba(12, 43, 64, 0.10), 0 8px 24px rgba(12, 43, 64, 0.08);
    --shadow-pop: 0 12px 40px rgba(12, 43, 64, 0.18);
    --ui: "Segoe UI Variable Text", "Segoe UI", "Microsoft YaHei UI", "Microsoft YaHei", system-ui, -apple-system, sans-serif;
    --mono: "Cascadia Mono", Consolas, "Microsoft YaHei UI", ui-monospace, monospace;
  }
  * { box-sizing: border-box; }
  body { margin: 0; background: var(--bg); color: var(--text); font-family: var(--ui); font-size: 13px; line-height: 1.5; }
  header { padding: 14px 22px; background: var(--panel); border-bottom: 1px solid var(--border); box-shadow: 0 1px 2px rgba(12, 43, 64, 0.06); display: flex; flex-wrap: wrap; justify-content: space-between; align-items: center; gap: 10px; }
  h1 { margin: 0; font-size: 18px; font-weight: 650; color: var(--text); letter-spacing: -0.01em; }
  .sub { color: var(--muted); font-size: 12px; margin-top: 2px; }
  .wrap { max-width: 1460px; margin: 0 auto; padding: 18px 22px 60px; }
  .btn { background: var(--panel2); color: var(--text); border: 1px solid var(--border-strong); border-radius: 6px; padding: 6px 12px; cursor: pointer; font-size: 12px; font-weight: 500; font-family: inherit; transition: background 140ms ease, border-color 140ms ease, color 140ms ease; }
  .btn:hover { border-color: var(--accent); background: #ffffff; }
  .btn.primary { background: var(--accent); border-color: var(--accent); color: var(--on-accent); font-weight: 600; }
  .btn.primary:hover { background: var(--accent-strong); border-color: var(--accent-strong); }
  .btn.magenta { background: rgba(184, 29, 152, 0.12); border-color: rgba(184, 29, 152, 0.55); color: #8c1273; font-weight: 600; }
  .btn.magenta:hover { background: rgba(184, 29, 152, 0.22); border-color: var(--magenta); }
  .btn.danger { background: rgba(192, 39, 60, 0.12); border-color: rgba(192, 39, 60, 0.45); color: var(--red); font-weight: 600; }
  .btn.danger:hover { background: rgba(192, 39, 60, 0.20); border-color: var(--red); }
  .btn.xs { padding: 3px 9px; font-size: 11px; }
  .banner { background: var(--panel2); border: 1px solid var(--border); border-radius: 10px; padding: 12px 16px; margin-bottom: 14px; color: var(--text); }
  .banner.warn { background: rgba(163, 92, 6, 0.10); border-color: rgba(163, 92, 6, 0.35); color: #784204; }
  .banner.info { background: var(--panel2); border-color: var(--border-strong); color: var(--text); }
  code { font-family: var(--mono); font-size: 12px; background: rgba(12, 43, 64, 0.07); padding: 1px 5px; border-radius: 4px; color: var(--text); }
  .layer-tabs { display: flex; flex-wrap: wrap; gap: 8px; margin-bottom: 14px; }
  .layer-tab { background: var(--panel); border: 1px solid var(--border); border-radius: 10px; padding: 8px 13px; cursor: pointer; transition: border-color 140ms ease, background 140ms ease, box-shadow 140ms ease; }
  .layer-tab:hover { background: var(--panel2); border-color: var(--border-strong); }
  .layer-tab.active { border-color: var(--accent); background: var(--panel2); box-shadow: 0 0 0 1px var(--accent), var(--shadow-card); }
  .grid2 { display: grid; grid-template-columns: 1.5fr 1fr; gap: 16px; align-items: start; }
  @media (max-width: 1050px) { .grid2 { grid-template-columns: 1fr; } }
  .card { background: var(--panel); border: 1px solid var(--border); border-radius: 10px; box-shadow: var(--shadow-card); overflow: hidden; margin-bottom: 14px; }
  .card-hdr { padding: 10px 14px; background: var(--panel2); border-bottom: 1px solid var(--border); display: flex; justify-content: space-between; align-items: center; gap: 8px; flex-wrap: wrap; }
  .card-body { padding: 14px; }
  table { width: 100%; border-collapse: collapse; background: var(--panel2); }
  th, td { padding: 9px 10px; border-bottom: 1px solid var(--border); text-align: left; vertical-align: top; }
  th { font-size: 11px; font-weight: 650; color: var(--muted); background: var(--panel); text-transform: uppercase; letter-spacing: 0.03em; }
  tbody tr:hover td { background: rgba(22, 103, 196, 0.05); }
  .mono { font-family: var(--mono); font-size: 12px; }
  .muted { color: var(--muted); font-size: 11px; }
  .thumb { width: 54px; height: 54px; border-radius: 6px; border: 1px solid var(--border-strong); object-fit: cover; background: var(--sunken); display: block; }
  .badge { display: inline-block; padding: 2px 8px; border-radius: 999px; font-size: 11px; font-weight: 600; margin: 1px 3px 1px 0; }
  .b-green { background: rgba(26, 127, 107, 0.13); color: var(--green); border: 1px solid rgba(26, 127, 107, 0.35); }
  .b-yellow { background: rgba(163, 92, 6, 0.13); color: var(--yellow); border: 1px solid rgba(163, 92, 6, 0.35); }
  .b-red { background: rgba(192, 39, 60, 0.12); color: var(--red); border: 1px solid rgba(192, 39, 60, 0.35); }
  .b-blue { background: rgba(22, 103, 196, 0.12); color: var(--focus); border: 1px solid rgba(22, 103, 196, 0.32); }
  .b-purple { background: rgba(109, 40, 217, 0.12); color: var(--purple); border: 1px solid rgba(109, 40, 217, 0.32); }
  .b-gray { background: rgba(61, 100, 128, 0.10); color: var(--muted); border: 1px solid rgba(61, 100, 128, 0.25); }
  .dropzone {
    border: 2px dashed var(--border-strong);
    border-radius: 10px;
    padding: 22px 14px;
    text-align: center;
    background: var(--panel2);
    color: var(--text);
    cursor: pointer;
    transition: background 140ms ease, border-color 140ms ease;
  }
  .dropzone:hover, .dropzone.over { background: rgba(208, 36, 76, 0.08); border-color: var(--accent); }
  select, input[type="text"] { background: var(--panel2); color: var(--text); border: 1px solid var(--border-strong); border-radius: 6px; padding: 6px 9px; font-size: 12px; font-family: inherit; width: 100%; }
  select:focus, input[type="text"]:focus { outline: 2px solid var(--focus); outline-offset: 1px; }
  .form-row { margin-bottom: 9px; }
  .form-row label { display: block; font-size: 11px; font-weight: 600; color: var(--muted); margin-bottom: 3px; }
  .toast { position: fixed; right: 18px; bottom: 18px; background: var(--text); border: 1px solid var(--accent); color: #ffffff; padding: 10px 15px; border-radius: 10px; box-shadow: var(--shadow-pop); max-width: 440px; opacity: 0; pointer-events: none; transition: opacity .2s; z-index: 99; }
  .toast.show { opacity: 1; }
  .cc0-links { display: flex; flex-wrap: wrap; gap: 8px; margin-top: 8px; }
  a.btn { text-decoration: none; display: inline-block; }
</style>
</head>
<body>
<header>
  <div>
    <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">
      <h1 id="hdrTitle">XC2 PBR 实时联调工作台 (Live Workbench)</h1>
      <span class="badge ok" id="hdrVer">v__WB_VERSION__</span>
    </div>
    <div class="sub" id="hdrSub">正在连接游戏实时拾取数据 (scene_scan/picked_asset.json)...</div>
  </div>
  <div style="display:flex;gap:8px;flex-wrap:wrap;align-items:center;">
    <button class="btn magenta" id="btnClearHl" style="display:none;" onclick="clearHighlight()">关闭品红高亮</button>
    <button class="btn" id="btnValidator" onclick="toggleValidatorPanel()">材质包 Spec 体检</button>
    <button class="btn" id="btnScan" onclick="sendCmd({action:'scene_scan'}, tr('已通知游戏执行一次全场景扫描', 'Triggered in-game full scene scan'))">远程扫描当前视角</button>
    <button class="btn primary" id="btnReload" onclick="sendCmd({action:'reload'}, tr('已通知游戏热重载 tex_override 材质包', 'Triggered in-game tex_override hot reload'))">热重载游戏材质</button>
    <button class="btn magenta" id="btnLang" style="font-weight:700;" onclick="toggleLang()" title="Switch UI Language / 切换界面语言">EN / 中文</button>
  </div>
</header>

<div class="wrap">
  <div class="banner info" id="guideBanner"></div>
  <div id="indexBanner" class="banner warn" style="display:none;"></div>

  <div id="validatorPanel" class="card" style="display:none;">
    <div class="card-hdr">
      <b id="valPanelTitle">材质包 6 项 Spec 自动体检 (Texture Pack Spec Audit)</b>
      <button class="btn xs" onclick="toggleValidatorPanel(false)" id="btnCloseVal">收起</button>
    </div>
    <div class="card-body">
      <div style="display:flex;gap:8px;flex-wrap:wrap;align-items:center;margin-bottom:10px;">
        <select id="valPackSel" style="max-width:420px;"></select>
        <button class="btn primary" id="btnRunVal" onclick="runPackValidation()">开始 6 项 Spec 体检</button>
        <button class="btn" id="btnRefreshPacks" onclick="loadPacksForValidator()">刷新列表</button>
        <button class="btn" id="btnOpenPackDir" onclick="openSelectedPackDir()">打开包目录</button>
      </div>
      <div id="valReportArea" class="muted"></div>
    </div>
  </div>

  <div id="hlAlert" class="banner warn" style="display:none;"></div>
  <div id="refKitBanner" class="banner info" style="display:none;"></div>
  <div id="layerTabs" class="layer-tabs"></div>
  <div id="mainArea"></div>
</div>

<div class="toast" id="toast"></div>

<script>
let stateData = null;
let lastMtime = 0;
let selectedLayerIdx = 0;
let activeHlKey = '';
let uiLang = (localStorage.getItem('xc2_wb_lang') === 'en') ? 'en' : 'zh';

function isZh() { return uiLang === 'zh'; }
function tr(zh, en) { return isZh() ? zh : en; }

function applyStaticI18n() {
  document.documentElement.lang = isZh() ? 'zh-CN' : 'en';
  document.title = tr('XC2 PBR 实时联调工作台 (Live Workbench)', 'XC2 PBR Live Workbench') + ' v__WB_VERSION__';
  document.getElementById('hdrTitle').textContent = tr('XC2 PBR 实时联调工作台 (Live Workbench)', 'XC2 PBR Live Workbench');
  document.getElementById('btnClearHl').textContent = tr('关闭品红高亮', 'Clear Magenta HL');
  document.getElementById('btnValidator').textContent = tr('材质包 Spec 体检', 'Spec Audit (6-Point)');
  document.getElementById('btnScan').textContent = tr('远程扫描当前视角', 'Remote Scene Scan');
  document.getElementById('btnReload').textContent = tr('热重载游戏材质', 'Hot Reload Textures');
  document.getElementById('btnLang').textContent = isZh() ? 'EN / 中文 (当前: 中)' : 'EN / 中文 (Now: EN)';
  const vpTitle = document.getElementById('valPanelTitle');
  if (vpTitle) vpTitle.textContent = tr('材质包 6 项 Spec 自动体检 (Texture Pack Spec Audit)', '6-Point Texture Pack Spec Audit');
  const bCloseVal = document.getElementById('btnCloseVal');
  if (bCloseVal) bCloseVal.textContent = tr('收起', 'Close');
  const bRunVal = document.getElementById('btnRunVal');
  if (bRunVal) bRunVal.textContent = tr('开始 6 项 Spec 体检', 'Run 6-Point Spec Audit');
  const bRefPacks = document.getElementById('btnRefreshPacks');
  if (bRefPacks) bRefPacks.textContent = tr('刷新列表', 'Refresh');
  const bOpenDir = document.getElementById('btnOpenPackDir');
  if (bOpenDir) bOpenDir.textContent = tr('打开包目录', 'Open Folder');
  document.getElementById('guideBanner').innerHTML = isZh()
    ? `<b>快速上手：</b>
       ① 在运行中的游戏里按 <b>End</b> 打开诊断面板，点顶部放大镜后点击画面上想改的物体（Deep Pick 拾取）→ 这里会自动弹出它的全部贴图与影响范围；
       ② 点「高亮定位」或双击列表行在游戏里确认位置（非颜色贴图会自动联动高亮同组 Albedo 并提示）；
       ③ 从右侧推荐站点下载免费 CC0 素材 <code>.zip</code>（或拖入自制 PNG），<b>直接拖进右侧框内</b>，自动转 DDS 并热重载进游戏看效果；
       ④ <b>材质包 Spec 体检：</b>做好或导入材质包后，点右上角「<b>材质包 Spec 体检</b>」→ 选择目标包 → 点「开始 6 项 Spec 体检」，可一键检查命名、DDS 格式、法线方向（OpenGL +Y）、Mipmap 与显存占用，全部 PASS 即可打包分享。`
    : `<b>Quick Guide:</b>
       1) Press <b>End</b> in-game to open Diagnostics, click the top Magnifier, and left-click any surface (Deep Pick); all bound textures and impact scope appear here automatically;
       2) Click <b>Highlight</b> (or double-click any row) to locate it in-game (non-color maps auto-link to sibling Albedo with a tip);
       3) Download a free CC0 <code>.zip</code> (or prepare a PNG) and <b>drop it into the box on the right</b> to auto-convert to DDS and hot-reload live;
       4) <b>Spec Audit (6-Point):</b> When your pack is ready, click <b>Spec Audit (6-Point)</b> in the top bar -> pick a pack -> <b>Run 6-Point Spec Audit</b> to check filenames, DDS format, OpenGL +Y normals, mipmaps, and VRAM budget before sharing.`;
}

function toggleLang() {
  uiLang = isZh() ? 'en' : 'zh';
  localStorage.setItem('xc2_wb_lang', uiLang);
  applyStaticI18n();
  render();
  if (lastValReport) renderValidationReport(lastValReport);
}

function setHlActive(key) {
  activeHlKey = key || '';
  const btn = document.getElementById('btnClearHl');
  if (btn) btn.style.display = activeHlKey ? 'inline-block' : 'none';
}

function clearHighlight() {
  setHlActive('');
  sendCmd({ action: 'clear_highlight' }, tr('已关闭游戏内品红高亮', 'Cleared in-game magenta highlight'));
}

function esc(s) {
  return String(s ?? '').replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
}

function showToast(msg) {
  const t = document.getElementById('toast');
  t.textContent = msg;
  t.classList.add('show');
  clearTimeout(window.__t);
  window.__t = setTimeout(() => t.classList.remove('show'), 3200);
}

function showHlAlert(msg) {
  const el = document.getElementById('hlAlert');
  if (!msg) { el.style.display = 'none'; return; }
  el.innerHTML = msg;
  el.style.display = 'block';
}

async function sendCmd(payload, toastMsg) {
  const r = await fetch('/api/cmd', { method: 'POST', headers: {'Content-Type':'application/json'}, body: JSON.stringify(payload) });
  const j = await r.json();
  if (toastMsg) showToast(toastMsg);
  if (payload.action === 'clear_highlight') showHlAlert('');
  return j;
}

function highlightTexture(layerIdx, texIdx) {
  const layer = stateData.layers[layerIdx];
  const t = layer.textures[texIdx];
  const key = 'tex:' + t.hash;
  if (activeHlKey === key) {
    clearHighlight();
    return;
  }
  setHlActive(key);
  const roleLabel = `${t.role} (${isZh() ? (t.role_zh || t.role) : (t.role_en || t.role)})`;
  if (t.is_color_vis) {
    showHlAlert('');
    sendCmd(
      { action: 'highlight', hashes: [t.hash], fs_hash: '' },
      tr(`已高亮颜色贴图：${t.asset_name}（再双击可取消）`, `Highlighted color texture: ${t.asset_name} (double-click again to clear)`)
    );
    return;
  }
  // Non-color texture: smartly link to sibling Albedo so user sees visible magenta!
  if (layer.albedo_hashes && layer.albedo_hashes.length > 0) {
    const alb = layer.albedo_hashes[0];
    showHlAlert(isZh()
      ? `⚠️ <b>防误解提示：</b>你点击的 <code>${esc(t.asset_name)}</code> 属于 <b>${esc(roleLabel)}</b>（非颜色通道），单独替换成洋红在画面上不会呈紫红色。` +
        `工作台已为你<b>自动联动高亮同材质组的颜色贴图 <code>${esc(alb.name)}</code></b>，帮你立刻在游戏里定位它所在的位置！（再双击取消高亮）`
      : `⚠️ <b>Channel Tip:</b> <code>${esc(t.asset_name)}</code> is <b>${esc(roleLabel)}</b> (non-color data), so tinting it magenta directly won't appear purple in-game. ` +
        `Workbench automatically <b>linked highlight to sibling Albedo <code>${esc(alb.name)}</code></b> so you can locate it immediately! (Double-click again to clear)`
    );
    sendCmd(
      { action: 'highlight', hashes: [alb.hash], fs_hash: '' },
      tr(`已自动联动高亮同组 Albedo：${alb.name}`, `Auto-linked highlight to sibling Albedo: ${alb.name}`)
    );
  } else {
    showHlAlert(isZh()
      ? `⚠️ <b>通道提示：</b><code>${esc(t.asset_name)}</code> 是 <b>${esc(roleLabel)}</b>（纯数据/蒙版通道），且当前层未检测到颜色贴图。` +
        `高亮后画面不会呈紫红色，而是可能表现为法线扭曲、高光异常或蒙版变成实心，这属于正常现象。`
      : `⚠️ <b>Channel Tip:</b> <code>${esc(t.asset_name)}</code> is <b>${esc(roleLabel)}</b> (data/mask only) and no Albedo was detected in this layer. ` +
        `Highlighting will not turn purple; normal/spec/mask distortion is expected.`
    );
    sendCmd(
      { action: 'highlight', hashes: [t.hash], fs_hash: '' },
      tr(`已高亮数据贴图：${t.asset_name}（无紫红属正常）`, `Highlighted data texture: ${t.asset_name} (no purple tint expected)`)
    );
  }
}

function highlightLayer(layerIdx) {
  const layer = stateData.layers[layerIdx];
  const key = 'layer:' + layer.layer;
  if (activeHlKey === key) {
    clearHighlight();
    return;
  }
  setHlActive(key);
  const hs = (layer.albedo_hashes && layer.albedo_hashes.length > 0)
    ? layer.albedo_hashes.map(x => x.hash)
    : layer.textures.map(x => x.hash);
  if (layer.albedo_hashes && layer.albedo_hashes.length > 0) {
    showHlAlert(isZh()
      ? `✅ 已高亮本层 <b>${hs.length}</b> 张颜色贴图（未锁死单一 Shader 变体，远近 LOD 会同步变紫红）。`
      : `✅ Highlighted <b>${hs.length}</b> color texture(s) in this layer (cross-LOD, not locked to a single shader variant).`
    );
  } else {
    showHlAlert(isZh()
      ? `⚠️ 本层不含明显 Albedo 颜色贴图，已尝试高亮全部 ${hs.length} 张绑定贴图（若为纯法线/蒙版层可能无紫红）。`
      : `⚠️ No Albedo detected in this layer; highlighted all ${hs.length} bound texture(s) (normal/mask-only layers may not tint purple).`
    );
  }
  sendCmd({ action: 'highlight', hashes: hs, fs_hash: '' }, tr(`已高亮材质层 #${layer.layer}`, `Highlighted layer #${layer.layer}`));
}

function mapBadge(code) {
  const lbl = (stateData && stateData.map_labels && stateData.map_labels[code]) ? `${code} ${stateData.map_labels[code]}` : code;
  return `<span class="badge b-gray">${esc(lbl)}</span>`;
}

function scopeBadge(t) {
  if (t.scope === 'model') {
    return isZh()
      ? '<span class="badge b-purple">🟣 角色/模型资产 (全图随行)</span>'
      : '<span class="badge b-purple">🟣 Character/Model (All Maps)</span>';
  }
  if (t.scope === 'exclusive') {
    return isZh()
      ? '<span class="badge b-green">🟢 仅本图独占</span>'
      : '<span class="badge b-green">🟢 Map-Exclusive</span>';
  }
  if (t.scope === 'shared') {
    const n = (t.other_maps || []).length + 1;
    return isZh()
      ? `<span class="badge b-yellow">🟡 跨 ${n} 图共享</span>`
      : `<span class="badge b-yellow">🟡 Shared (${n} maps)</span>`;
  }
  const n = Math.max((t.maps || []).length, (t.other_maps || []).length + 1);
  return isZh()
    ? `<span class="badge b-red">🔴 全局公共 (${n}图)</span>`
    : `<span class="badge b-red">🔴 Global Shared (${n} maps)</span>`;
}

function renderIndexBanner() {
  const el = document.getElementById('indexBanner');
  if (!el || !stateData) return;
  if (stateData.index_building) {
    el.innerHTML = tr(
      '⏳ <b>正在扫描本机 romfs 建立全图资产索引（约 45 秒，仅首次需要）...</b> 完成后会自动刷新显示官方资产名与跨图影响。',
      '⏳ <b>Building all-map asset index from local romfs (~45 s, first-time only)...</b> Names & cross-map impact will appear automatically once done.'
    );
    el.style.display = 'block';
    return;
  }
  if ((stateData.hashes_count || 0) === 0 && stateData.romfs_found) {
    const err = stateData.index_error ? `<div style="color:var(--red);margin-top:4px;">${esc(stateData.index_error)}</div>` : '';
    el.innerHTML = `<div style="display:flex;justify-content:space-between;align-items:center;gap:10px;flex-wrap:wrap;">
      <div>${tr(
        '📌 <b>尚未建立本机全图资产索引：</b>建立后即可显示官方贴图名、原图缩略图与跨地图影响范围（仅首次需要约 45 秒）。',
        '📌 <b>Local asset index not built yet:</b> Build once (~45 s from your local romfs) to unlock official texture names, thumbnails & cross-map impact.'
      )}</div>
      <button class="btn primary xs" onclick="triggerBuildIndex()">${tr('一键扫描本机资源建索引', 'Build Local Asset Index')}</button>
    </div>${err}`;
    el.style.display = 'block';
    return;
  }
  el.style.display = 'none';
}

async function triggerBuildIndex() {
  const r = await fetch('/api/build_index', { method: 'POST', headers: {'Content-Type':'application/json'}, body: '{}' });
  const j = await r.json();
  if (j.ok) {
    showToast(tr('已开始后台扫描本机 romfs 建索引（约 45 秒）...', 'Started background romfs index build (~45 s)...'));
  } else {
    showToast(j.error || 'Failed');
  }
  pollState(true);
}

function render() {
  applyStaticI18n();
  renderIndexBanner();
  if (!stateData || !stateData.available || !stateData.layers || stateData.layers.length === 0) {
    document.getElementById('hdrSub').textContent = tr(
      '正在连接游戏实时拾取数据 (work/scene_scan/picked_asset.json)...',
      'Waiting for live in-game Deep Pick (work/scene_scan/picked_asset.json)...'
    );
    document.getElementById('layerTabs').innerHTML = '';
    document.getElementById('mainArea').innerHTML = `
      <div class="card"><div class="card-body" style="padding:36px;text-align:center;color:var(--muted);">
        ${isZh()
          ? '尚未收到游戏内的点击拾取记录。<br/><br/>请在运行中的游戏里按 <b>End</b> 打开调试面板，点击顶部大放大镜后在画面上左键点击任意物体，本页面将在 1 秒内自动刷新显示！'
          : 'No in-game Deep Pick captured yet.<br/><br/>Press <b>End</b> in-game, open Diagnostics, click the top Magnifier, and left-click any surface; this view updates within 1 second!'
        }
      </div></div>`;
    return;
  }

  document.getElementById('hdrSub').textContent = isZh()
    ? `当前地图：${stateData.map_name} (${stateData.map_res}) · 天气=${stateData.weather_id} · 拾取请求 #${stateData.request_id} · 全图字典覆盖 ${stateData.maps_indexed_count} 张地图`
    : `Map: ${stateData.map_name} (${stateData.map_res}) · Weather=${stateData.weather_id} · Pick #${stateData.request_id} · Index: ${stateData.maps_indexed_count} maps`;

  if (selectedLayerIdx >= stateData.layers.length) selectedLayerIdx = 0;

  let tabs = '';
  stateData.layers.forEach((L, idx) => {
    const active = idx === selectedLayerIdx ? 'active' : '';
    const first = L.textures[0] ? L.textures[0].asset_name : L.fs_hash.slice(0, 8);
    const cat = isZh() ? (L.cc0_category_zh || L.cc0_category) : (L.cc0_category_en || L.cc0_category);
    tabs += `<div class="layer-tab ${active}" onclick="selectedLayerIdx=${idx};render()">
      <b>${tr('穿透层', 'Layer')} #${L.layer}</b> · ${esc(cat)}
      <div class="muted">${esc(first)} (${L.textures.length} ${tr('张贴图', 'textures')})</div>
    </div>`;
  });
  document.getElementById('layerTabs').innerHTML = tabs;

  const L = stateData.layers[selectedLayerIdx];
  const layerCat = isZh() ? (L.cc0_category_zh || L.cc0_category) : (L.cc0_category_en || L.cc0_category);
  const albDef = L.textures.find(t => t.is_color_vis && !t.role.toLowerCase().includes('emissive')) || L.textures.find(t => t.is_color_vis);
  const nrmDef = L.textures.find(t => t.role.toLowerCase().includes('normal'));
  const alpDef = L.textures.find(t => t.rec_fmt === 'BC4_UNORM' || t.asset_name.toLowerCase().includes('_alp'));
  const glsDef = L.textures.find(t => !t.is_color_vis && !t.role.toLowerCase().includes('normal') && t.rec_fmt !== 'BC4_UNORM');

  let warnHtml = '';
  for (const w of L.warnings || []) {
    const wtxt = (typeof w === 'object' && w !== null) ? (isZh() ? w.zh : w.en) : String(w);
    warnHtml += `<div class="banner warn" style="margin:0;border-radius:0;border-left:0;border-right:0;">⚠️ ${esc(wtxt)}</div>`;
  }

  let rows = '';
  L.textures.forEach((t, ti) => {
    const thumb = t.has_thumb
      ? `<img class="thumb" src="/api/thumb/${t.hash}" alt="${t.hash}" />`
      : `<div class="thumb" style="display:flex;align-items:center;justify-content:center;font-size:10px;color:var(--muted);">${t.width}×${t.height}</div>`;
    const assetNote = isZh() ? (t.asset_note_zh || '') : (t.asset_note_en || '');
    const roleNote = isZh() ? (t.role_zh || '') : (t.role_en || '');
    const roleText = (roleNote && roleNote.toLowerCase() !== t.role.toLowerCase())
      ? `${t.role} (${roleNote})`
      : t.role;
    let impactDetail = '';
    if (t.scope === 'model') {
      const mtags = (t.models || []).slice(0, 4).map(m => `<span class="badge b-gray">${esc(m)}</span>`).join('');
      impactDetail = mtags || `<span class="muted">${tr('随角色模型在所有地图生效', 'Applies wherever this model appears')}</span>`;
    } else {
      const otherMaps = (t.other_maps || []).slice(0, 6).map(mapBadge).join('') +
        (t.other_maps && t.other_maps.length > 6 ? `<span class="badge b-gray">+${t.other_maps.length - 6}${tr('图', ' maps')}</span>` : '');
      impactDetail = otherMaps || `<span class="muted">${tr('仅影响当前地图', 'Current map only')}</span>`;
    }
    const ov = t.override
      ? `<span class="badge b-green">✅ ${esc(t.override.pack)}</span><div class="muted mono">${esc(t.override.file)}</div>`
      : `<span class="badge b-gray">${tr('未替换', 'Stock')}</span>`;
    rows += `<tr ondblclick="highlightTexture(${selectedLayerIdx}, ${ti})" title="${esc(tr('双击快速品红高亮 / 再双击取消高亮', 'Double-click to toggle magenta highlight'))}" style="cursor:pointer;">
      <td>${thumb}</td>
      <td>
        <div><b>${esc(t.asset_name)}</b>${assetNote ? ` <span class="muted">(${esc(assetNote)})</span>` : ''}</div>
        <div class="muted mono">${t.hash} · ${t.width}×${t.height} ${esc(t.orig_fmt)}</div>
        <div style="margin-top:4px;">
          <span class="badge b-blue">${esc(roleText)}</span>
          <span class="badge b-gray">${tr('推荐', 'Rec.')} ${esc(t.rec_fmt)}</span>
        </div>
      </td>
      <td>
        ${scopeBadge(t)}
        <div style="margin-top:4px;">${impactDetail}</div>
      </td>
      <td>
        ${ov}
        <div style="margin-top:6px;">
          <button class="btn magenta xs" onclick="highlightTexture(${selectedLayerIdx}, ${ti})">${tr('高亮定位', 'Highlight')}</button>
        </div>
      </td>
    </tr>`;
  });

  const optList = (defHash) => {
    let s = `<option value="">${tr('(不替换此通道)', '(Skip this channel)')}</option>`;
    for (const t of L.textures) {
      const sel = (defHash && t.hash === defHash) ? 'selected' : '';
      const rNote = isZh() ? (t.role_zh || t.role) : (t.role_en || t.role);
      s += `<option value="${t.hash}" ${sel}>${esc(t.asset_name)} [${t.hash.slice(0,8)} · ${esc(rNote)}]</option>`;
    }
    return s;
  };

  const qEnc = encodeURIComponent((L.cc0_query || '').toLowerCase());
  const cc0Hint = L.is_actor
    ? tr(
        `识别为 <b>${esc(layerCat)}</b>（角色/异刃贴图通常需按 UV 重绘或精修；若要叠加布料/金属细节，可搜关键词 <code>${esc(L.cc0_query)}</code>）：`,
        `Detected as <b>${esc(layerCat)}</b> (character UVs are usually hand-edited; for fabric/metal detail references, search <code>${esc(L.cc0_query)}</code>):`
      )
    : tr(
        `识别为 <b>${esc(layerCat)}</b>，推荐直接搜索关键词 <code>${esc(L.cc0_query)}</code> 并下载 <b>2K-PNG.zip</b>：`,
        `Detected as <b>${esc(layerCat)}</b>. Search <code>${esc(L.cc0_query)}</code> and download a <b>2K-PNG.zip</b>:`
      );

  document.getElementById('mainArea').innerHTML = `
  <div class="grid2">
    <div class="card">
      <div class="card-hdr">
        <div><b>${tr('你点中的物体：层', 'Picked Surface: Layer')} #${L.layer}（${esc(layerCat)}）</b> <span class="muted mono">fs=${esc(L.fs_hash)}</span></div>
        <div style="display:flex;gap:6px;flex-wrap:wrap;">
          <button class="btn xs" onclick="exportRefKit(${selectedLayerIdx})">${tr('导出原版参考套件', 'Export Vanilla Ref Kit')}</button>
          <button class="btn magenta xs" onclick="highlightLayer(${selectedLayerIdx})">${tr('在游戏里品红高亮整层', 'Highlight Entire Layer')}</button>
        </div>
      </div>
      ${warnHtml}
      <table>
        <thead><tr>
          <th style="width:66px;">${tr('原图', 'Thumb')}</th>
          <th>${tr('资产 & 通道', 'Asset & Channel')}</th>
          <th style="width:240px;">${tr('跨地图影响', 'Impact Scope')}</th>
          <th style="width:140px;">${tr('状态 & 操作', 'Status & Actions')}</th>
        </tr></thead>
        <tbody>${rows}</tbody>
      </table>
    </div>

    <div>
      <div class="card">
        <div class="card-hdr"><b>${tr('① 去哪里找免费素材？（CC0 免版权）', '1) Find Free CC0 Textures')}</b></div>
        <div class="card-body">
          <div class="muted">${cc0Hint}</div>
          <div class="cc0-links">
            <a class="btn primary" target="_blank" rel="noopener" href="https://3dassets.one/?q=${qEnc}&license=cc0">${tr(`3Dassets.one 全站聚合搜 ${esc(L.cc0_query)} ↗`, `3Dassets.one (All-in-One): ${esc(L.cc0_query)} ↗`)}</a>
            <a class="btn" target="_blank" rel="noopener" href="https://ambientcg.com/list?q=${qEnc}">${tr(`ambientCG 搜 ${esc(L.cc0_query)} ↗`, `ambientCG: ${esc(L.cc0_query)} ↗`)}</a>
            <a class="btn" target="_blank" rel="noopener" href="https://polyhaven.com/textures?q=${qEnc}">${tr(`Poly Haven 搜 ${esc(L.cc0_query)} ↗`, `Poly Haven: ${esc(L.cc0_query)} ↗`)}</a>
            <a class="btn" target="_blank" rel="noopener" href="https://www.cgbookcase.com/textures?search=${qEnc}">${tr(`CGBookcase 搜 ${esc(L.cc0_query)} ↗`, `CGBookcase: ${esc(L.cc0_query)} ↗`)}</a>
            <a class="btn" target="_blank" rel="noopener" href="https://www.texturecan.com/">${tr('TextureCan 分类库 ↗', 'TextureCan Library ↗')}</a>
            <a class="btn" target="_blank" rel="noopener" href="https://www.sharetextures.com/">${tr('ShareTextures 分类库 ↗', 'ShareTextures Library ↗')}</a>
          </div>
        </div>
      </div>

      <div class="card">
        <div class="card-hdr">
          <b>${tr('② 拖入 CC0 压缩包 (.zip) 或 PNG 一键替换并热重载', '2) Drop CC0 .zip / PNG to Convert & Hot Reload')}</b>
          <button class="btn danger xs" onclick="clearDraft()">${tr('清空草稿包', 'Clear Draft Pack')}</button>
        </div>
        <div class="card-body">
          <div class="form-row"><label>${tr('颜色贴图 (Albedo) 目标', 'Albedo (Base Color) Target')}</label><select id="tAlb">${optList(albDef ? albDef.hash : '')}</select></div>
          <div class="form-row"><label>${tr('法线贴图 (Normal，DX自动转GL) 目标', 'Normal Map (Auto DX -> GL) Target')}</label><select id="tNrm">${optList(nrmDef ? nrmDef.hash : '')}</select></div>
          <div class="form-row"><label>${tr('Early-Z / Alpha 镂空蒙版 (BC4) 目标', 'Early-Z / Alpha Cutout Mask (BC4) Target')}</label><select id="tAlp">${optList(alpDef ? alpDef.hash : '')}</select></div>
          <div class="form-row"><label>${tr('光泽/AO/参数贴图 (Roughness自动转Gloss) 目标', 'Gloss / AO / Param (Auto Roughness -> Gloss) Target')}</label><select id="tGls">${optList(glsDef ? glsDef.hash : '')}</select></div>
          <div style="display:flex;gap:10px;align-items:center;margin-bottom:10px;">
            <div style="flex:1;"><label class="muted">${tr('输出分辨率', 'Output Resolution')}</label>
              <select id="tSize"><option value="2048" selected>2048 × 2048 (${tr('推荐 2K', 'Recommended 2K')})</option><option value="1024">1024 × 1024 (${tr('轻量 1K', 'Light 1K')})</option></select>
            </div>
            <label style="margin-top:14px;font-size:12px;"><input type="checkbox" id="tTone" checked /> ${tr('自动对齐原图色调', 'Match Original Tone')}</label>
          </div>
          <div class="dropzone" id="dz" onclick="document.getElementById('fileIn').click()">
            <b>${tr('把下载的 CC0 .zip 压缩包（或单张 PNG）拖到这里', 'Drop a CC0 .zip bundle (or single PNG) here')}</b>
            <div class="muted" style="margin-top:4px;">${tr('自动拆包 → 自动翻转 DX 法线 → 自动转 DDS → 自动热重载游戏', 'Auto-unpack -> Flip DX Normal -> Encode DDS -> Live Hot Reload')}</div>
          </div>
          <input type="file" id="fileIn" style="display:none;" accept=".zip,.png,.jpg,.jpeg,.tga" onchange="handleFiles(this.files)" />
          <div id="importLog" class="muted" style="margin-top:10px;"></div>
        </div>
      </div>
    </div>
  </div>`;

  const dz = document.getElementById('dz');
  dz.ondragover = (e) => { e.preventDefault(); dz.classList.add('over'); };
  dz.ondragleave = () => dz.classList.remove('over');
  dz.ondrop = (e) => { e.preventDefault(); dz.classList.remove('over'); handleFiles(e.dataTransfer.files); };
}

async function handleFiles(files) {
  if (!files || !files.length) return;
  const f = files[0];
  const log = document.getElementById('importLog');
  log.innerHTML = tr(
    `正在转码并导入 <b>${esc(f.name)}</b>（2K BC7 编码需 2-8 秒，请稍候）...`,
    `Encoding & importing <b>${esc(f.name)}</b> (2K BC7 takes ~2-8 s, please wait)...`
  );
  const b64 = await new Promise((resolve, reject) => {
    const fr = new FileReader();
    fr.onload = () => {
      const s = String(fr.result || '');
      const idx = s.indexOf(',');
      resolve(idx >= 0 ? s.slice(idx + 1) : s);
    };
    fr.onerror = () => reject(fr.error || new Error('File read failed'));
    fr.readAsDataURL(f);
  });
  const targets = {
    albedo: document.getElementById('tAlb').value,
    normal: document.getElementById('tNrm').value,
    alpha: document.getElementById('tAlp').value,
    gloss: document.getElementById('tGls').value,
  };
  const r = await fetch('/api/import_cc0', {
    method: 'POST',
    headers: {'Content-Type':'application/json'},
    body: JSON.stringify({
      filename: f.name,
      data_b64: b64,
      targets,
      size: parseInt(document.getElementById('tSize').value, 10),
      match_tone: document.getElementById('tTone').checked,
    })
  });
  const j = await r.json();
  if (j.ok) {
    const lines = j.written.map(w => `✅ ${w.role}: ${w.file} (${w.fmt}, ${w.mb} MB)`).join('<br/>');
    const notes = (j.notes || []).map(n => `💡 ${esc(n)}`).join('<br/>');
    log.innerHTML = `<div style="color:var(--green);">${lines}</div><div style="margin-top:6px;">${notes}</div>`;
    showToast(tr(`导入成功（${j.written.length} 张 DDS），已通知游戏热重载！`, `Imported ${j.written.length} DDS file(s) & triggered hot reload!`));
    pollState(true);
  } else {
    log.innerHTML = `<span style="color:var(--red);">${tr(
      `未生成任何贴图：请确认目标槽位已选择，且压缩包内含 Color/Normal/Alpha PNG（识别到的通道：${esc((j.detected_channels||[]).join(', '))}）`,
      `No textures generated: select target slots and verify the bundle contains Color/Normal/Alpha PNGs (detected: ${esc((j.detected_channels||[]).join(', '))})`
    )}</span>`;
  }
}

async function clearDraft() {
  await fetch('/api/clear_draft', { method: 'POST' });
  showToast(tr('已清空工作台草稿包并通知游戏热重载', 'Cleared draft pack & triggered hot reload'));
  pollState(true);
}

let cachedPacks = [];
let lastValReport = null;

function toggleValidatorPanel(forceOpen) {
  const el = document.getElementById('validatorPanel');
  const show = (typeof forceOpen === 'boolean') ? forceOpen : (el.style.display === 'none');
  el.style.display = show ? 'block' : 'none';
  if (show) loadPacksForValidator();
}

async function loadPacksForValidator() {
  const sel = document.getElementById('valPackSel');
  try {
    const r = await fetch('/api/packs');
    const j = await r.json();
    cachedPacks = j.packs || [];
    if (!cachedPacks.length) {
      sel.innerHTML = `<option value="">${tr('(tex_override 下暂无材质包)', '(No packs found in tex_override)')}</option>`;
      return;
    }
    sel.innerHTML = cachedPacks.map(p =>
      `<option value="${esc(p.folder)}">${esc(p.folder)} - ${esc(p.name)} (${p.dds_count} DDS, ${p.png_count} PNG)</option>`
    ).join('');
  } catch (e) {
    sel.innerHTML = `<option value="">${tr('加载失败', 'Failed to load')}</option>`;
  }
}

async function runPackValidation() {
  const folder = document.getElementById('valPackSel').value;
  if (!folder) { showToast(tr('请先选择一个材质包', 'Please select a texture pack first')); return; }
  const area = document.getElementById('valReportArea');
  area.innerHTML = tr('正在执行 6 项 Spec 体检（含 DDS 载荷与像素抽检）...', 'Running 6-point Spec audit (DDS payload & pixel sanity)...');
  const r = await fetch('/api/validate_pack', {
    method: 'POST',
    headers: {'Content-Type': 'application/json'},
    body: JSON.stringify({ folder }),
  });
  const j = await r.json();
  lastValReport = j;
  renderValidationReport(j);
}

function renderValidationReport(rep) {
  const area = document.getElementById('valReportArea');
  if (!area || !rep) return;
  if (!rep.ok) {
    area.innerHTML = `<span style="color:var(--red);">${esc(rep.error || 'Audit failed')}</span>`;
    return;
  }
  const s = rep.summary;
  const stBadge = (st) => {
    if (st === 'pass') return '<span class="badge b-green">PASS</span>';
    if (st === 'warn') return '<span class="badge b-yellow">WARN</span>';
    return '<span class="badge b-red">FAIL</span>';
  };
  let html = `<div style="margin-bottom:10px;display:flex;gap:8px;flex-wrap:wrap;align-items:center;">
    <b>${esc(rep.pack_name)}</b>
    <span class="badge b-gray">${s.files} ${tr('文件', 'files')} (${s.dds} DDS / ${s.png} PNG)</span>
    <span class="badge b-blue">${tr('估算显存', 'Est. VRAM')}: ${s.est_vram_mb} MB</span>
    <span class="badge b-green">PASS ${s.pass}</span>
    ${s.warn ? `<span class="badge b-yellow">WARN ${s.warn}</span>` : ''}
    ${s.fail ? `<span class="badge b-red">FAIL ${s.fail}</span>` : ''}
  </div><div style="display:grid;grid-template-columns:repeat(auto-fit,minmax(320px,1fr));gap:10px;">`;
  for (const c of rep.checks || []) {
    const title = isZh() ? c.title_zh : c.title_en;
    const sum = isZh() ? c.summary_zh : c.summary_en;
    let issHtml = '';
    if (c.issues && c.issues.length) {
      const items = c.issues.slice(0, 12).map(x => {
        const cls = x.level === 'fail' ? 'b-red' : (x.level === 'warn' ? 'b-yellow' : 'b-blue');
        const msg = isZh() ? x.msg_zh : x.msg_en;
        return `<li style="margin:4px 0;"><span class="badge ${cls}">${x.level.toUpperCase()}</span> <code>${esc(x.file)}</code> - ${esc(msg)}</li>`;
      }).join('');
      const more = c.issues.length > 12 ? `<div class="muted">... +${c.issues.length - 12} ${tr('条更多', 'more')}</div>` : '';
      issHtml = `<details style="margin-top:6px;" ${c.status === 'fail' ? 'open' : ''}><summary style="cursor:pointer;font-weight:600;">${tr('查看明细', 'Details')} (${c.issues.length})</summary><ul style="padding-left:16px;margin:6px 0 0;">${items}</ul>${more}</details>`;
    }
    html += `<div style="background:var(--panel2);border:1px solid var(--border);border-radius:8px;padding:10px 12px;">
      <div style="display:flex;justify-content:space-between;align-items:center;gap:6px;">
        <b>${esc(title)}</b>${stBadge(c.status)}
      </div>
      <div class="muted" style="margin-top:4px;">${esc(sum)}</div>
      ${issHtml}
    </div>`;
  }
  html += '</div>';
  area.innerHTML = html;
}

async function openDir(pathStr) {
  try {
    const r = await fetch('/api/open_dir', {
      method: 'POST',
      headers: {'Content-Type': 'application/json'},
      body: JSON.stringify({ path: pathStr || '' }),
    });
    const j = await r.json();
    if (!j.ok) {
      showToast(tr(`打开目录失败：${j.error || r.status}`, `Failed to open folder: ${j.error || r.status}`));
    } else if (j.path) {
      showToast(tr(`已打开目录：${j.path}`, `Opened folder: ${j.path}`));
    }
  } catch (e) {
    showToast(tr(`打开目录异常：${e}`, `Open folder error: ${e}`));
  }
}

function openSelectedPackDir() {
  const folder = document.getElementById('valPackSel').value;
  const hit = cachedPacks.find(p => p.folder === folder);
  openDir(hit && hit.path ? hit.path : '');
}

async function exportRefKit(layerIdx) {
  showToast(tr('正在从本机 bf2.ard 解码导出全分辨率原版参考套件...', 'Decoding full-res vanilla reference kit from local bf2.ard...'));
  const r = await fetch('/api/export_ref_kit', {
    method: 'POST',
    headers: {'Content-Type': 'application/json'},
    body: JSON.stringify({ layer_idx: layerIdx }),
  });
  const j = await r.json();
  const banner = document.getElementById('refKitBanner');
  if (j.ok) {
    banner.style.display = 'block';
    const escapedPath = JSON.stringify(j.out_dir);
    banner.innerHTML = `<div style="display:flex;justify-content:space-between;align-items:center;gap:10px;flex-wrap:wrap;">
      <div>✅ <b>${tr('原版参考套件已导出', 'Vanilla Reference Kit Exported')}:</b>
        ${tr(`共 ${j.exported_count} 张全分辨率 PNG + manifest.json + README.txt + pack_template/`, `${j.exported_count} full-res PNG(s) + manifest.json + README.txt + pack_template/`)}
        <div class="muted mono" style="margin-top:2px;">${esc(j.out_dir)}</div>
      </div>
      <div style="display:flex;gap:6px;">
        <button class="btn primary xs" onclick='openDir(${escapedPath})'>${tr('打开套件目录', 'Open Kit Folder')}</button>
        <button class="btn xs" onclick="document.getElementById('refKitBanner').style.display='none'">${tr('关闭', 'Dismiss')}</button>
      </div>
    </div>`;
    showToast(tr(`参考套件导出成功（${j.exported_count} 张原图）`, `Exported reference kit (${j.exported_count} PNGs)`));
  } else {
    showToast(j.error || tr('导出失败：请先确保已建立全图索引且本机 bf2.ard 可用', 'Export failed: ensure local asset index & bf2.ard are available'));
  }
}

async function pollState(force = false) {
  try {
    const r = await fetch('/api/state');
    const j = await r.json();
    const idxChanged = !stateData || stateData.index_building !== j.index_building || stateData.hashes_count !== j.hashes_count;
    if (force || !stateData || j.mtime !== lastMtime || idxChanged) {
      const isNewPick = stateData && j.mtime !== lastMtime && j.available;
      lastMtime = j.mtime || 0;
      stateData = j;
      if (isNewPick) {
        selectedLayerIdx = 0;
        showToast(tr(
          `收到游戏新拾取：${j.map_name}（${j.layers.length} 个穿透层）`,
          `New in-game pick: ${j.map_name} (${j.layers.length} layer(s))`
        ));
      }
      render();
    }
  } catch (e) {}
}

applyStaticI18n();
pollState(true);
setInterval(() => pollState(false), 1200);
const _sendCloseBeacon = () => {
  try { navigator.sendBeacon('/api/client_closed', '{}'); } catch (e) {}
};
window.addEventListener('pagehide', _sendCloseBeacon);
window.addEventListener('beforeunload', _sendCloseBeacon);
</script>
</body>
</html>
"""


_CLOSE_LOCK = threading.Lock()
_CLOSE_DEADLINE: float = 0.0
_LAST_CLIENT_SEEN: float = 0.0
_IDLE_SHUTDOWN_SEC: float = 15.0


def _cancel_close_timer() -> None:
    global _CLOSE_DEADLINE, _LAST_CLIENT_SEEN
    with _CLOSE_LOCK:
        _CLOSE_DEADLINE = 0.0
        _LAST_CLIENT_SEEN = time.time()


def _arm_close_timer(delay_sec: float = 4.0) -> None:
    global _CLOSE_DEADLINE
    with _CLOSE_LOCK:
        _CLOSE_DEADLINE = time.time() + delay_sec


class WorkbenchHandler(BaseHTTPRequestHandler):
    def log_message(self, fmt: str, *args) -> None:
        return  # keep console clean

    def _send_json(self, obj: dict, status: int = 200) -> None:
        raw = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self) -> None:
        parsed = urllib.parse.urlparse(self.path)
        if parsed.path in ("/", "/index.html"):
            _cancel_close_timer()
            raw = LIVE_UI_HTML.replace("__WB_VERSION__", WORKBENCH_VERSION).encode("utf-8")
            self.send_response(HTTPStatus.OK)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
            return

        if parsed.path == "/api/ping":
            self._send_json({"ok": True, "pid": os.getpid(), "version": WORKBENCH_VERSION})
            return

        if parsed.path == "/api/state":
            _cancel_close_timer()
            self._send_json(STATE.enrich_picked())
            return

        if parsed.path == "/api/packs":
            _cancel_close_timer()
            self._send_json({"ok": True, "override_dir": str(OVERRIDE_DIR), "packs": list_override_packs()})
            return

        if parsed.path.startswith("/api/thumb/"):
            th = parsed.path[len("/api/thumb/") :].strip().lower()
            if re.fullmatch(r"[0-9a-f]{16}", th):
                p = STATE.get_thumb_path(th)
                if p and p.exists():
                    raw = p.read_bytes()
                    self.send_response(HTTPStatus.OK)
                    self.send_header("Content-Type", "image/png")
                    self.send_header("Cache-Control", "public, max-age=3600")
                    self.send_header("Content-Length", str(len(raw)))
                    self.end_headers()
                    self.wfile.write(raw)
                    return
            self.send_error(HTTPStatus.NOT_FOUND)
            return

        self.send_error(HTTPStatus.NOT_FOUND)

    def do_POST(self) -> None:
        parsed = urllib.parse.urlparse(self.path)
        clen = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(clen) if clen > 0 else b"{}"
        try:
            data = json.loads(body.decode("utf-8"))
        except Exception:
            data = {}

        if parsed.path == "/api/client_closed":
            _arm_close_timer(4.0)
            self._send_json({"ok": True})
            return

        if parsed.path == "/api/build_index":
            ok, msg = STATE.start_build_index()
            self._send_json({"ok": ok, "status": msg, "error": "" if ok else msg})
            return

        if parsed.path == "/api/cmd":
            send_game_cmd(data)
            self._send_json({"ok": True})
            return

        if parsed.path == "/api/import_cc0":
            try:
                fbytes = base64.b64decode(data.get("data_b64", ""))
                res = import_cc0_bundle(
                    str(data.get("filename", "upload.zip")),
                    fbytes,
                    dict(data.get("targets", {})),
                    size=int(data.get("size", 2048)),
                    match_tone=bool(data.get("match_tone", True)),
                )
                self._send_json(res)
            except Exception as exc:
                self._send_json({"ok": False, "error": str(exc)}, status=500)
            return

        if parsed.path == "/api/clear_draft":
            if DRAFT_PACK_DIR.exists():
                for fp in DRAFT_PACK_DIR.glob("*.dds"):
                    fp.unlink(missing_ok=True)
                for fp in DRAFT_PACK_DIR.glob("*.png"):
                    fp.unlink(missing_ok=True)
            send_game_cmd({"action": "reload"})
            self._send_json({"ok": True})
            return

        if parsed.path == "/api/validate_pack":
            folder = str(data.get("folder", "")).strip()
            if folder == ".":
                rep = pack_spec.validate_pack(OVERRIDE_DIR, hash_dict=STATE.hashes, is_root_loose=True)
                self._send_json(rep)
                return
            if not folder or "/" in folder or "\\" in folder or folder in (".", ".."):
                self._send_json({"ok": False, "error": "Invalid pack folder name"}, status=400)
                return
            target_dir = OVERRIDE_DIR / folder
            rep = pack_spec.validate_pack(target_dir, hash_dict=STATE.hashes)
            self._send_json(rep)
            return

        if parsed.path == "/api/export_ref_kit":
            picked = STATE.enrich_picked()
            layers = picked.get("layers", [])
            layer_idx = int(data.get("layer_idx", 0))
            if not picked.get("available") or layer_idx < 0 or layer_idx >= len(layers):
                self._send_json({"ok": False, "error": "No picked layer available"}, status=400)
                return
            layer = layers[layer_idx]
            map_res = str(picked.get("map_res") or "xc2")
            first_name = layer["textures"][0]["asset_name"] if layer.get("textures") else f"layer{layer.get('layer', 0)}"
            slug = pack_spec._safe_slug(first_name, f"layer{layer.get('layer', 0)}")
            stamp = time.strftime("%Y%m%d_%H%M%S")
            out_dir = REF_KIT_DIR / f"{map_res}_{slug}_{stamp}"
            res = pack_spec.export_reference_kit(
                layer.get("textures", []),
                out_dir,
                ard_extractor=STATE.ard,
                hash_dict=STATE.hashes,
                export_dir=EXPORT_DIR,
                kit_title=f"{picked.get('map_name', map_res)} - {first_name}",
                map_res=map_res,
            )
            self._send_json(res)
            return

        if parsed.path == "/api/open_dir":
            raw_path = str(data.get("path", "")).strip()
            target = Path(raw_path) if raw_path else OVERRIDE_DIR
            if not _is_safe_open_dir(target):
                self._send_json({"ok": False, "error": "Directory not allowed"}, status=403)
                return
            try:
                target.mkdir(parents=True, exist_ok=True)
                norm = os.path.normpath(str(target.resolve()))
                if sys.platform == "win32":
                    try:
                        subprocess.Popen(["explorer.exe", norm])
                    except Exception:
                        os.startfile(norm)  # type: ignore[attr-defined]
                elif sys.platform.startswith("linux"):
                    opener = shutil.which("xdg-open")
                    if opener:
                        subprocess.Popen([opener, norm], stdout=subprocess.DEVNULL,
                                         stderr=subprocess.DEVNULL, start_new_session=True)
                self._send_json({"ok": True, "path": norm})
            except Exception as exc:
                self._send_json({"ok": False, "error": str(exc)}, status=500)
            return

        self.send_error(HTTPStatus.NOT_FOUND)


_CHROMIUM_EXE_NAMES = {
    "chrome.exe",
    "msedge.exe",
    "brave.exe",
    "vivaldi.exe",
    "chromium.exe",
    "centbrowser.exe",
    "360chrome.exe",
    "360chromex.exe",
}


def _find_windows_default_browser() -> str | None:
    """Resolve the user's Windows default HTTP browser executable from UserChoice."""
    if sys.platform != "win32":
        return None
    try:
        import shlex
        import winreg

        with winreg.OpenKey(
            winreg.HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\http\UserChoice",
        ) as k:
            prog_id, _ = winreg.QueryValueEx(k, "ProgId")
        if not prog_id:
            return None
        cmd = ""
        for hive, sub in (
            (winreg.HKEY_CURRENT_USER, rf"Software\Classes\{prog_id}\shell\open\command"),
            (winreg.HKEY_CLASSES_ROOT, rf"{prog_id}\shell\open\command"),
        ):
            try:
                with winreg.OpenKey(hive, sub) as ck:
                    cmd, _ = winreg.QueryValueEx(ck, "")
                if cmd:
                    break
            except OSError:
                continue
        if not cmd:
            return None
        parts = shlex.split(cmd, posix=False)
        if not parts:
            return None
        exe = parts[0].strip().strip('"')
        if Path(exe).is_file():
            return exe
    except Exception:
        return None
    return None


def _find_chromium_app_browser() -> tuple[str | None, bool]:
    """Return (chromium_exe, used_default_browser).

    Respects the user's system default browser first:
    - If the default browser is Chromium-based (Chrome, Edge, Brave, Vivaldi, etc.),
      return it so --app opens in their preferred browser.
    - If the default browser is non-Chromium (e.g. Firefox), return (None, True) so
      open_workbench_ui falls back to webbrowser.open() instead of forcing Edge.
    """
    if sys.platform == "win32":
        default_exe = _find_windows_default_browser()
        if default_exe:
            if Path(default_exe).name.lower() in _CHROMIUM_EXE_NAMES:
                return (default_exe, True)
            return (None, True)
        pf86 = os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")
        pf = os.environ.get("ProgramFiles", r"C:\Program Files")
        local = os.environ.get("LOCALAPPDATA", "")
        candidates = [
            Path(pf) / "Google" / "Chrome" / "Application" / "chrome.exe",
            Path(pf86) / "Google" / "Chrome" / "Application" / "chrome.exe",
            Path(pf86) / "Microsoft" / "Edge" / "Application" / "msedge.exe",
            Path(pf) / "Microsoft" / "Edge" / "Application" / "msedge.exe",
        ]
        if local:
            candidates.insert(2, Path(local) / "Google" / "Chrome" / "Application" / "chrome.exe")
        for c in candidates:
            if c.is_file():
                return (str(c), False)
    for name in ("chrome", "google-chrome", "msedge", "chromium"):
        found = shutil.which(name)
        if found:
            return (found, False)
    return (None, False)


def open_workbench_ui(url: str, mode: str = "auto") -> str:
    """Open the workbench in the user's default browser (--app if Chromium, otherwise tab)."""
    if mode in ("auto", "app"):
        browser, _ = _find_chromium_app_browser()
        if browser:
            try:
                kwargs: dict = {}
                if sys.platform == "win32":
                    kwargs["creationflags"] = (
                        getattr(subprocess, "DETACHED_PROCESS", 0x00000008)
                        | getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0x00000200)
                    )
                subprocess.Popen(
                    [browser, f"--app={url}", "--window-size=1040,860"],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    **kwargs,
                )
                return f"app-window ({Path(browser).name})"
            except Exception:
                pass
    webbrowser.open(url)
    return "default-browser"


def _write_alive(host: str, port: int, url: str) -> None:
    try:
        SCAN_DIR.mkdir(parents=True, exist_ok=True)
        tmp = ALIVE_PATH.with_suffix(".json.tmp")
        payload = {
            "pid": os.getpid(),
            "host": host,
            "port": port,
            "url": url,
            "started": int(time.time()),
        }
        tmp.write_text(json.dumps(payload, ensure_ascii=False), encoding="utf-8")
        tmp.replace(ALIVE_PATH)
    except Exception:
        pass


def _clear_alive() -> None:
    try:
        if ALIVE_PATH.exists():
            data = json.loads(ALIVE_PATH.read_text(encoding="utf-8"))
            if int(data.get("pid", -1)) == os.getpid():
                ALIVE_PATH.unlink(missing_ok=True)
    except Exception:
        try:
            ALIVE_PATH.unlink(missing_ok=True)
        except Exception:
            pass


def main() -> int:
    ap = argparse.ArgumentParser(description="XC2 PBR Live Workbench local HTTP server")
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=17654)
    ap.add_argument("--no-browser", action="store_true")
    ap.add_argument(
        "--browser-mode",
        choices=("auto", "app", "tab"),
        default="auto",
        help="auto/app: standalone Edge/Chrome --app window (fallback to browser tab); tab: default browser tab",
    )
    args = ap.parse_args()

    url = f"http://{args.host}:{args.port}/"
    try:
        srv = ThreadingHTTPServer((args.host, args.port), WorkbenchHandler)
    except OSError as exc:
        if exc.errno in (errno.EADDRINUSE, 10048):
            print(f"XC2 PBR Live Workbench is already running at {url}")
            if not args.no_browser:
                opened = open_workbench_ui(url, args.browser_mode)
                print(f"  Opened existing session via {opened}.")
            return 0
        raise

    _write_alive(args.host, args.port, url)
    print(f"XC2 PBR Live Workbench running at {url}")
    print(f"  Dictionary : {HASH_DICT_PATH} ({len(STATE.hashes)} hashes, {len(STATE.map_labels)} map labels)")
    print(f"  Live Pick  : {PICKED_PATH}")
    print(f"  Game Bridge: {CMD_PATH}")
    print("Press Ctrl+C to stop.")

    if not args.no_browser:
        opened = open_workbench_ui(url, args.browser_mode)
        print(f"  Window Mode: {opened}")

    stop_watch = threading.Event()

    def _watch_client_close() -> None:
        while not stop_watch.wait(0.5):
            now = time.time()
            with _CLOSE_LOCK:
                dl = _CLOSE_DEADLINE
                last_seen = _LAST_CLIENT_SEEN
            beacon_expired = (dl > 0.0 and now >= dl)
            idle_expired = (
                last_seen > 0.0
                and (now - last_seen) >= _IDLE_SHUTDOWN_SEC
                and not STATE.index_building
            )
            if beacon_expired or idle_expired:
                print("\nWorkbench window closed; shutting down local server cleanly.")
                _clear_alive()
                srv.shutdown()
                return

    threading.Thread(target=_watch_client_close, daemon=True).start()

    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        print("\nShutting down workbench server.")
    finally:
        stop_watch.set()
        _clear_alive()
        STATE.ard.close()
        srv.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
