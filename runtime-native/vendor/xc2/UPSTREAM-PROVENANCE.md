# Provenance and licences

This record comes from the upstream `weile10000/xc2-ns2-recomp` v0.4.0 tree. Paths such as
`third_party/...`, `xc2/...` and `tools\...` below name that upstream tree; in this repository the
imported subset lives under `runtime-native/vendor/xc2/`.

The project is **GPL-3.0-or-later**. Upstream code it uses:

| project | used for | licence | version / snapshot |
|---|---|---|---|
| [drakolordx7/nxrecomp](https://github.com/drakolordx7/nxrecomp) | the AArch64 → C++ static recompiler | GPL-3.0-or-later | commit `de23ddc8e2447fe6b4ec626807a31dab7ab4b807` (2026-11-02), cloned to `third_party/nxrecomp` |
| `Goldoire/fefw-recomp` *(upstream removed / 404)* | the runtime fork base (kernel/SVCs, IPC services, NVN2 → Vulkan, diagnostics) | GPL-3.0-or-later | snapshot 2026-11-09 (`6f1d964`), vendored & maintained self-contained at `third_party/fefw-recomp`; **the list of changes is `third_party/fefw-recomp/MODIFICATIONS.md`** |
| [seedds/nxnative](https://github.com/seedds/nxnative) (branch `xc2-ns2-profile`) | the Opus HLE path: `dm/host/hle_codec.c` → `xc2/src/x2_opus301.cpp` | MIT (see `LICENSE.nxnative.MIT`) | ported 2026-11-16 |
| [AksharDP/xc2-recomp](https://github.com/AksharDP/xc2-recomp) (Switch 1) | **read-only reference**: findings cross-checked by file and line, no code copied | MIT | from 2026-11-09 |
| [weile10000/xc2-ns2-recomp](https://github.com/weile10000/xc2-ns2-recomp) | the XC2 game half vendored at `vendor/xc2` (boot, party, prompts, voice, nav overlay and the enhancement groups), the setup engine baseline, and the PBR composite with its generated shader source | GPL-3.0-or-later | v0.4.0, commit `1732b2b64b9106bbce4e7942fb4553bd1167a127` |

The PBR composite, its shader sources and the XC2 toon-ramp, wardrobe, draw-distance and
game-state groups in `vendor/xc2/src` come from that release, as does the wrapped navigation
overlay. They are redistributed under the same GPL-3.0-or-later terms and keep their original
headers. Some vendored XC2 sources also carry reviewed upstream v0.4.1 updates in the current
native runtime, while the production bootstrap and package pin remains v0.4.0 at the commit
recorded above.

`fefw-recomp` is itself built on nxrecomp; its `recomp/THIRD_PARTY.md` records the finer sources (smo-recomp,
SuperMarioWonderRecomp, ssbu-recomp and others). This project inherits those notices through the fork and
**removes no copyright header**.

## Game data

- This repository contains no game code, no keys and no assets. The ExeFS is extracted by the user from their own
  dump and placed in `xc2\game\xc2ns301\` (or `xc2ns2` for the older 3.0.0 route); that directory is
  git-ignored, and `tools\run\play.ps1` and `tools\build\build-boot.ps1` default to it.
- The lifted C++ under `work/` is derived from the game (recompiled output) and is likewise not committed.
- Only sources and build scripts are distributed.

## What this project adds

- the scaffolding under `src/`, `sites/` and the build scripts under `tools/`;
- `xc2/recomp/xc2ns2/config.py`, the module table and build ids the lifter reads. `third_party/nxrecomp/` is a
  local, git-ignored dependency, so the lift configuration lives in this repository and is read from here at build
  time; a fresh clone has to put nxrecomp into `third_party/nxrecomp` itself.

## Lift site lists

`runtime-native/targets/xc2ns2/native/sites/` holds the hook site lists for the current XC2
target. `sites-sdk.txt` and `sites-rtld.txt` are the upstream v0.4.0 `xc2/sites/` files copied
byte for byte. `sites-main.txt` carries the upstream v0.4.1 hook-table update (grass, LOD,
cascaded shadow map and fade sites), with the upstream v0.4.1 weapon-transmog block excluded:

| file | SHA-256 |
|---|---|
| `sites-main.txt` | `7888febbd8278345e155d447f4569b56fceb8d681eda565444dfecb6ecbd37f3` |
| `sites-sdk.txt` | `7578ae22789f5f3c689b386cb85654895c805725007d42a7557053ca105b1609` |
| `sites-rtld.txt` | `f1b623d12ddbe2aa6b4e3ce93a6a6859b7f02e332821acd356a641fdbccfa31b` |

The lists carry hook addresses only, no game bytes, and follow the same layout as the other
targets' `native/sites/` lists.
