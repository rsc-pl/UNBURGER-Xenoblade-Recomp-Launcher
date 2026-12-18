# PBR workbench tools

These scripts come from the `weile10000/xc2-ns2-recomp` v0.4.1 tree (`tools/pbr/` and
`tools/mods/arh_index.py`). They are GPL-3.0-or-later like the rest of the upstream project;
`runtime-native/LICENSE` is the full licence text.

Upstream source files and their SHA-256:

| file | upstream path | SHA-256 |
|---|---|---|
| `arh_index.py` | `tools/mods/arh_index.py` | `5e385237e2fed14c960bbc3924bdb606cf0252e0b0ef793e707615e326fba39f` |
| `build_hash_dict.py` | `tools/pbr/build_hash_dict.py` | `5e84a6b803cec326bf83f2fb0aa8cb9e383a1b7f4360c222379152701306969b` |
| `dds_codec.py` | `tools/pbr/dds_codec.py` | `8440a0f98897b584ad37869397b68cd24f13349f68ba9186fd87b4727829486e` |
| `decode_scene_scan.py` | `tools/pbr/decode_scene_scan.py` | `64eba925f0f2d9bef5db871428c3ccecc4a0ddfd512583127d4bc59d75279746` |
| `mibl_thumb.py` | `tools/pbr/mibl_thumb.py` | `57b52f0e3b7040b836f2bd63fb5bb346efb7356d9a3aaefe70f33d48b6b500d9` |
| `pack_spec.py` | `tools/pbr/pack_spec.py` | `be1ecf49e39e5313f9a5c4e91f5b49c54e7d07ed1a4a5e77932d72eb4b4ea6dd` |
| `workbench_html.py` | `tools/pbr/workbench_html.py` | `536e2e2194372a73ce3626f87549e08cf8b219dc8b40859dea8d98983f822129` |
| `workbench_server.py` | `tools/pbr/workbench_server.py` | `df424eafe180b14396f5237d6027b69e32214a2fc515cb3d2bbe1b4523df697a` |

`arh_index.py` is byte-identical to the upstream file. The other scripts keep their upstream
logic, comments, UI strings and generated HTML/CSS except for these local changes, verified by a
diff against the v0.4.1 reference tree:

- `pbr_layout.py` is new. It resolves the repository, installed-package and runtime layouts and
  work directories when the scripts live under `runtime-native/tools/pbr/`, and honours
  `XC2_PBR_WORK_BASE`, `XC2_PBR_OVERRIDE_DIR`, `XC2_ROMFS` and `XC2_SPIRV_DIR`.
- The scripts import `arh_index` from this directory instead of `tools/mods`, resolve the work
  directories through `pbr_layout.py`, and use `spirv-cross` from `VULKAN_SDK/Bin` or `PATH`.
  `dds_codec.py` additionally checks `xc2/build/release/tools` for `xc2_bc7enc.exe`.
- The workbench opens folders and the UI through host integration: `xdg-open` was added for pack
  folders on Linux; the Windows `explorer.exe`/`os.startfile` folder-open path, the default
  browser fallback and the Chromium app-window startup are upstream v0.4.1 behaviour, not local
  additions.
- The workbench title, UI labels and documentation were revised for consistency, and two
  upstream section tags were removed. These edits do not change behaviour.

No rendering or PBR algorithm changes were made. The diff was verified against the v0.4.1
reference tree; this record does not claim that every other hunk is upstream-exact.

## Dependencies

The scripts import Pillow (`PIL`) and NumPy in `workbench_server.py`, `workbench_html.py`,
`decode_scene_scan.py`, `dds_codec.py`, `mibl_thumb.py` and `pack_spec.py`. Both wheels are part
of the managed launcher Python payload: Pillow 12.3.0 and NumPy 2.3.5 on Linux x86_64 and Windows
x86_64, with their licence texts and dependency provenance under the payload's `licenses/`
directory. The runtime launches the workbench only with that verified managed payload, not with a
Python from `PATH` or a user environment. No other Python third-party package is imported.

The scripts also use optional external tools and files: `spirv-cross` for shader swizzle decoding
(`decode_scene_scan.py`), `texconv` or `xc2_bc7enc` for high-quality BC7/BCn encoding
(`dds_codec.py`), `xdg-open` on Linux and `explorer.exe` or `os.startfile` on Windows for opening
folders, the default desktop browser or a Chromium app window for the UI, and an optional
`extract_bdat_speakers` module for map labels (`build_hash_dict.py`). None of these tools is
bundled; the scripts skip or report the dependent step when a tool is absent. The workbench also
reads the player's own RomFS and shader cache when those paths are configured.

The upstream `tools/pbr/launch-workbench.cmd` Windows shim is not shipped. The runtime launches
`workbench_server.py` directly with `-B` and a log file.
