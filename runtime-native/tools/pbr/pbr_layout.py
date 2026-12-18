#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Shared path resolution for the PBR workbench scripts.

The upstream scripts expected <repo>/tools/pbr or <install>/app/tools/pbr. This tree keeps
them under runtime-native/tools/pbr, and the runtime passes the work base it uses for
scene_scan, tex_export and tex_override in XC2_PBR_WORK_BASE. Environment overrides let a
manual run or a packaged install target the same directories without editing the scripts.
"""
from __future__ import annotations

import os
from pathlib import Path

PBR_DIR = Path(__file__).resolve().parent
_UPSTREAM_INSTALL = PBR_DIR.parents[1].name.lower() == "app" and (PBR_DIR.parents[2] / "xc2_boot.exe").exists()
_RUNTIME_LAYOUT = PBR_DIR.parent.name == "tools" and PBR_DIR.parents[1].name == "runtime-native"
if _UPSTREAM_INSTALL:
    APP_ROOT = PBR_DIR.parents[2]
    REPO_ROOT = APP_ROOT
elif _RUNTIME_LAYOUT:
    REPO_ROOT = PBR_DIR.parents[2]
    APP_ROOT = REPO_ROOT
else:
    REPO_ROOT = PBR_DIR.parents[1]
    APP_ROOT = REPO_ROOT
IS_INSTALLED_LAYOUT = _UPSTREAM_INSTALL
INSTALL_ROOT = APP_ROOT


def _env_path(name: str) -> Path | None:
    value = os.environ.get(name, "").strip()
    return Path(value).expanduser() if value else None


WORK_BASE = _env_path("XC2_PBR_WORK_BASE") or (APP_ROOT if IS_INSTALLED_LAYOUT else (REPO_ROOT / "work"))
SCAN_DIR = WORK_BASE / "scene_scan"
EXPORT_DIR = WORK_BASE / "tex_export"
REF_KIT_DIR = WORK_BASE / "ref_kits"
OVERRIDE_DIR = _env_path("XC2_PBR_OVERRIDE_DIR") or (WORK_BASE / "tex_override")
DRAFT_PACK_DIR = OVERRIDE_DIR / "90_workbench_draft"


def detect_default_romfs() -> Path:
    env_dir = _env_path("XC2_ROMFS")
    if env_dir:
        return env_dir
    candidates = [
        INSTALL_ROOT / "romfs",
        REPO_ROOT / "xc2" / "game" / "romfs-301",
        REPO_ROOT.parent / "data" / "romfs-301",
        REPO_ROOT / "romfs",
        REPO_ROOT.parent / "romfs",
        REPO_ROOT / "runtime-native" / "romfs",
        Path.cwd() / "romfs",
    ]
    for cand in candidates:
        if (cand / "bf2.arh").exists() and (cand / "bf2.ard").exists():
            return cand
    return candidates[0]


DEFAULT_ROMFS = detect_default_romfs()


def detect_spirv_dir() -> Path:
    env_dir = _env_path("XC2_SPIRV_DIR")
    if env_dir:
        return env_dir
    if IS_INSTALLED_LAYOUT:
        return INSTALL_ROOT / "shader_cache" / "spirv"
    return REPO_ROOT / "xc2" / "build" / "boot" / "shader_cache" / "spirv"


DEFAULT_SPV_DIR = detect_spirv_dir()
