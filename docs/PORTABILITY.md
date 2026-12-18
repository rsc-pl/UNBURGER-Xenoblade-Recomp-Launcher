# Portability and host assumptions

Supported hosts are Linux x86_64 and Windows x64. Both run all four titles: Xenoblade 2, Xenoblade
3, Xenoblade 1 Definitive Edition and Xenoblade X Definitive Edition (XBX), all Nintendo Switch 2
editions. Linux uses native ELF builds by default and also supports an explicit Proton route for
Xenoblade 2. Windows x64 uses a native PE executable and the per-title runtime DLL. The upstream
setup engine remains pinned to `weile10000/xc2-ns2-recomp` v0.4.0, commit
`1732b2b64b9106bbce4e7942fb4553bd1167a127`; see [`UPSTREAM_COMPATIBILITY.md`](UPSTREAM_COMPATIBILITY.md).
No macOS, ARM or Steam Deck-specific build exists.

## Runtime requirements

### Linux x86_64

- Linux x86_64 with X11 or Wayland through the desktop stack.
- A Vulkan-capable GPU and driver. The graphics test suite additionally needs the Khronos validation
  layer.
- The packaged launcher's verified managed Python payload (portable CPython 3.13.18 with capstone,
  lz4, zstandard, Pillow and NumPy, GLIBC 2.27 requirement, within the 2.35 baseline) for Setup and
  the PBR Workbench. A source build or a host without the payload needs a native Linux Python 3.11
  through 3.14, or a verified native interpreter in an upstream Linux payload. A native Linux ELF
  Zig is required for the optional Proton (Windows-target) Xenoblade 2 link. The launcher rejects a
  PE `python.exe` or `zig.exe` rather than running it under Proton.
- Roughly 2 GiB free on the data and cache filesystems for Setup.
- A distribution whose GLIBC provides the symbols the release binary imports. The official AppImage
  is built against the configured `XC2_RELEASE_GLIBC` ceiling (2.35 by default); a host-toolchain
  build can import a newer GLIBC and is not the release floor. The bundled .NET shader harness
  imports up to GLIBC 2.27 and libstdc++ symbols up to GLIBCXX 3.4.22 and CXXABI 1.3.7, within the
  default baseline. The bundled managed Python payload's ELF files require GLIBC 2.27 or older,
  GLIBCXX 3.4.21 and CXXABI 1.3.9, within the default baseline; its Pillow and NumPy extensions
  link the system `libstdc++.so.6` and `libz.so.1`. Setup-built title executables run on the
  player's host and need that host's compiler and media libraries, so they are not part of the
  image's floor.

### Windows x64

- Windows x64 with a Vulkan-capable GPU and driver.
- The portable x64 release package beside the launcher: `xenoblade-launcher.exe`, `manifest.json`,
  `share/runtime-native` (the public runtime sources used by Setup), `share/windows-runtime`
  (prebuilt runtime DLL, import library and map for each title), `share/shader-harness` (win-x64
  harness and its manifest), `share/python-payload` (managed CPython 3.13.18 payload with its
  pinned wheels, licence files and provenance), `share/toolchain` (pinned Zig 0.17.0 archive) and
  the licence notices.
- Setup verifies those package inputs and installs the managed payload under `<install>/app`, the
  Zig toolchain and win-x64 harness under `work/native-windows`, and the title runtime DLL beside
  the linked `<title>_boot.exe`. The Windows host does not need GCC, pkg-config, XDG directories,
  GLIBC, a host Python environment or a separately installed Zig toolchain.
- Windows Setup expects the portable package layout. A loose launcher executable without the
  package cannot provision the managed Python payload, toolchain and runtime DLL; a diagnostic run
  can point `XC2_WINDOWS_PACKAGE_ROOT` at a package root.

## Directory resolution and portability seams

- Host directory roles are defined by `platform::dirs::HostDirs` for `config`, `data`, `cache`,
  `state` and `log`:
  - On Linux, `HostDirs::resolve` applies XDG defaults from the supplied home directory and
    optional directory bases (`~/.config`, `~/.local/share`, `~/.cache`, `~/.local/state`).
    `from_host_environment` reads absolute `HOME` and `XDG_*` values, ignores empty or relative
    XDG values, and falls back to `/` when `HOME` is absent or relative.
  - On Windows, `resolve_windows` prefers Known Folder values (`FOLDERID_ROAMING_APP_DATA`,
    `FOLDERID_LOCAL_APP_DATA` and `FOLDERID_PROFILE`) and falls back to `%APPDATA%`,
    `%LOCALAPPDATA%` and `%USERPROFILE%`. Configuration is under Roaming AppData in
    `xenoblade-launcher`; data is under Local AppData in `xenoblade-launcher`; cache defaults to a
    `cache` directory beneath data; state defaults to the data directory and the log directory is
    beneath state. Absolute `XC2_LAUNCHER_CONFIG_DIR`, `XC2_LAUNCHER_DATA_DIR`,
    `XC2_LAUNCHER_CACHE_DIR` and `XC2_LAUNCHER_STATE_DIR` values name the final role directories.
    Empty values are treated as unset, relative values are ignored with an
    `ignored-relative:<variable>` warning, and a missing absolute configuration or local AppData
    base returns an explicit `missing_config_base` or `missing_local_base` error instead of using
    `/`. Tools, runtime-build, shader-harness and launcher-release directories live beneath data.
  - The managed Proton root exists only on Linux; the Windows mapping has no Proton root.
  - `HostDirs` resolves platform directories. Some modules still construct `XdgRoots` directly.
- Steam paths, managed Proton roots and compatibility-tool directories are confined to
  `backend/proton.rs`, `backend/selection.rs` and `proton_manager/external.rs`. The Proton, UMU and
  Steam routes are Linux-specific; Windows runs the native PE backend and creates no Wine prefix.
  Proton management is optional and applies only to the Xenoblade 2 compatibility route on Linux.
- Linux-only reads in diagnostics and the Linux Setup doctor (os-release, kernel release, DRM
  sysfs, cgroup memory, `/proc/meminfo`, `statvfs`) have a non-Linux fallback that reports "not
  detected" or `None` instead of reading a foreign file or inventing a value. Native Windows Setup
  has its own doctor in `setup/native_windows.rs`; diagnostics system facts remain Linux-based.
- Process-group creation and `kill(-pid)` are Unix-specific. `platform/process.rs` provides the
  Windows process-tree implementation using Job Objects, `CreateProcessW` and direct process
  creation. Backends and services use the platform process host.
- The UMU and Proton wrapper scripts (`#!/bin/sh`) and the native Linux build's shell invocations
  are Linux runtime concepts. Native Windows Setup runs the packaged `python.exe`, `zig.exe` and
  win-x64 `spirv_harness.exe` directly through the process host without a POSIX shell or shebang.
- The Linux managed Python environment and shader harness are validated as ELF artifacts. The
  Windows implementation validates native PE artifacts and Windows-specific manifests, and
  `setup/native_windows.rs` provisions the packaged CPython payload, pinned Zig toolchain, win-x64
  harness, runtime DLL/import library/map and runtime-native source closure into the install. The
  native link produces `<title>_boot.exe` linked against the per-title runtime DLL. This
  provisioning is implemented for all four titles; package acceptance still uses the Windows
  package verifier and release checks described in [`BUILD.md`](BUILD.md).

Packaging stays separated by host: Linux builds the AppImage with `./build-appimage.sh` and
`packaging/verify_payload.py`; Windows assembles and verifies the portable x64 folder and ZIP with
`packaging/build_windows_package.py`. Both use the same launcher, shader-harness and
runtime-native sources.

## Platform boundaries and limits

- Linux and Windows x64 are the supported hosts. Linux X11 and Wayland both run through the
  desktop stack; rendering and upscaler availability depend on the GPU and driver.
- The Proton, UMU and Steam routes are Linux compatibility paths for Xenoblade 2. Native Windows
  has one execution backend and no compatibility runner or prefix.
- Linux-only requirements such as GCC and pkg-config for source builds, XDG directories, GLIBC
  ceilings and the Linux ELF shader harness do not apply to Windows. Windows Setup requires its
  portable package inputs.
- Host-specific behavior lives in `platform/` modules and backend/layout types. `launcher-core`
  holds the shared contracts and services; `launcher-gui` contains no process construction.
- Unsupported host combinations remain unsupported: there is no macOS, ARM or Steam Deck-specific
  build, and the launcher executables are x86_64 only.
