# Xenoblade Recomp Launcher

> [!IMPORTANT]
> **Game ownership, copyright and encryption**
>
> You must legally own each game and provide a dump made from your own copy, including any required updates and add-on content you have legally obtained.
>
> This repository and its launcher releases do not contain or distribute original game files, game assets, ROMs, original game executables or encryption keys. The launcher does not download games, decrypt game data or require Nintendo encryption keys. It accepts already-decrypted game data, including compatible `.nup` packages supplied by the user. Recompilation takes place locally using the user's own game files.
>
> This project does not support piracy. Do not request or share game dumps, encryption keys or links to unauthorised game downloads through this project.
>
> Xenoblade Recomp Launcher is an independent, unofficial open-source project. It is not affiliated with or endorsed by Nintendo or Monolith Soft. All rights to the original games and their assets belong to their respective rights holders.

Play Xenoblade 1 Definitive Edition, Xenoblade 2, Xenoblade 3 and Xenoblade X Definitive Edition on Linux x86-64 or Windows x64, with one launcher for all four games and built-in support for the UNBURGER retranslation mods.

Import your game files, choose optional mods and configure the game through a desktop interface. Setup handles recompilation and shader preparation.

## Supported games

| Game | Edition | Required game version |
| --- | --- | --- |
| Xenoblade 1 Definitive Edition | Nintendo Switch 2 Edition | 2.0.0 |
| Xenoblade 2 | Nintendo Switch 2 Edition | 3.0.1 |
| Xenoblade 3 | Nintendo Switch 2 Edition | 3.0.0 |
| Xenoblade X Definitive Edition | Nintendo Switch 2 Edition | 2.0.0 |

All four games use the same native runtime and launcher, with separate installations, settings, saves, mods and shader caches.

All four games run natively on Linux x86-64 and Windows x64. Xenoblade 2 also supports an optional Proton/UMU backend on Linux.

## Features

### Launcher

- Guided Setup, from importing the game files to building the native executable and preparing shaders.
- Setup verifies the bundled Python environment and managed components before reuse. On Linux, Setup also downloads and verifies the upstream recompilation package when needed.
- Parallel Setup and incremental rebuilds, with build concurrency chosen from available CPU and memory resources. Valid compiled modules, dependency information and shader caches are reused; runtime-only changes can rebuild and relink without lifting unchanged game code again.
- Build and cache identity checks detect changes to runtime sources, compiler inputs and game modules before reusing a compiled executable.
- On Linux, the launcher checks for updates through GitHub Releases, with verified installation and rollback for managed AppImages. The Windows release is a portable package; to update it, extract the newer release package and start the launcher from that folder.
- Built-in UNBURGER installation with support for compatible local patch archives, update and rollback controls, and **Force Update** to refresh release metadata and reinstall a compatible patch. Original installations work without UNBURGER.
- Mod management with ZIP and folder imports, load order, enable/disable controls, cheats and conflict reporting.
- Per-game graphics, audio and input settings, save folder access and diagnostics.
- Optional NVIDIA DLSS component downloads from the graphics settings, plus AMD FidelityFX downloads for Windows and Proton.
- Per-game CPU scheduling options on Linux for AMD processors with asymmetric CCDs, including a choice of 3D V-Cache or standard cores.

### Graphics and controls

Press **F1** while playing to open the recompilation settings menu. Many settings can be changed without restarting the game. The menu defaults to English; an existing language selection is preserved.

The native runtime supports configurable rendering and output resolution, frame rate settings, AMD FSR 3.1, NVIDIA DLSS and DLAA on compatible hardware. It also provides shader and graphics pipeline preparation during Setup, with on-demand translation and compilation for new shaders and pipelines encountered during gameplay. Prepared shaders and pipeline caches are reused in later sessions. Pipeline preparation prioritises recorded and immediately needed graphics work, with configurable Balanced and Smooth preparation modes. Keyboard and mouse controls, gamepad support and configurable bindings are available across all four games. Some settings and enhancements are specific to individual games.

On native Linux, DLSS requires the NGX Runtime and NGX Build SDK. The **Install DLSS** action downloads both, after which the launcher's rebuild and relink action enables DLSS without lifting the game code again and reuses the existing lift and shader cache. Native Linux FSR 3.1 is built into the runtime. On Windows and Proton, the graphics settings provide download actions for the official NVIDIA Streamline and AMD FidelityFX DLLs instead. DLSS and DLAA availability depends on the GPU, driver and installed components.

### Performance and frame pacing

The native renderer supports asynchronous command submission. Presentation lead (`present_ahead`) and mirror capture (`mirror_capture`) can be configured in an installation's `nxrt.ini`. Their effect on frame pacing, memory use and rendering correctness varies with the game, GPU and driver. Mirror capture uses additional memory. If you encounter flickering, incorrect textures or instability after changing these settings, restore the previous values. See the [INI reference](docs/INI_REFERENCE.md) for defaults and configuration precedence.

### Xenoblade 2 enhancements

In addition to the shared settings, Xenoblade 2 includes the following features from the recompilation project and the launcher integration:

- Live changes to rendering resolution and quality, with support for ultrawide displays.
- Extended object and NPC draw distances.
- Experimental PBR lighting and world enhancements, including improved shadows, reflections, ambient occlusion and volumetric effects.
- 3D navigation guidance, a ground ribbon and a destination picker for fast travel.
- Live wardrobe changes and character outfit selection, including support for custom outfits.
- Party switching and dynamic button prompts for different controllers or keyboard and mouse.
- Optional English subtitles for voiced lines that have no subtitles in the original game.

You can turn 3D navigation, the destination picker and the additional voice subtitles on or off independently from F1. These enhancements are specific to Xenoblade 2 unless otherwise indicated in the launcher.

### Xenoblade X Definitive Edition enhancements

- Scene reconstruction with NVIDIA DLSS, DLAA and AMD FSR 3. DLAA has been tested in gameplay; the other reconstruction modes still need broader validation.
- Character Customization in the launcher and the F1 menu, with individual appearance sliders from 70% to 140%, including bust-scale controls. The launcher shows the Avatar row when the game data includes a compatible female Avatar face; the F1 Avatar row appears after the runtime observes the player's female model.
- Party changes apply live once the runtime has seen the character model, without restarting the game or manually rebuilding the model. An Avatar change applies at its next appearance update. The runtime applies an Avatar value only to a compatible female Avatar model; a male or unsupported Avatar keeps its original appearance.
- Individual reset controls and Reset All. At 100%, supported party characters return to their original game-defined proportions, while the Avatar uses its character-creation values. These adjustments do not modify save data.
- Character names follow the active UNBURGER translation when installed.

The game retains its own dynamic resolution; the Xenoblade 2 render-resolution lock does not apply.

## UNBURGER retranslation

UNBURGER is an English retranslation based on the original Japanese text, with a focus on restoring the meaning, terminology, names, characterisation and nuances of the dialogue.

The Xenoblade X Definitive Edition UNBURGER patch also provides an uncensored restoration of the game, reversing censorship changes in addition to retranslating the original Japanese script.

UNBURGER is selected by default during Setup for all four supported games. The launcher finds a compatible Nintendo Switch 2 release, installs the translation and applies the required executable patches before the build. It also configures the Japanese language slot used by the mod. You can choose a specific compatible release or supply your own patch archive.

The recompilation's own in-game menus have also been adapted to UNBURGER. Where supported, the relevant character names and terminology in the F1 menu and title-specific features such as Xenoblade 2's wardrobe and navigation interface follow UNBURGER instead of the official English localisation when the retranslation is active. Without the mod, the relevant names and terminology follow the game's active language where supported.

Xenoblade 2 also supports the optional **UNBURGER English Voice Subtitles** pack. It adds English subtitles to Japanese voice lines that are normally left unsubtitled, including dialogue outside the game's regular subtitle sequences. The launcher downloads the pack, and its display can be controlled from F1.

For more about the retranslations, see the individual projects:

- [Xenoblade 1 Definitive Edition UNBURGER](https://github.com/rsc-pl/Xenoblade-DE-Unburger)
- [Xenoblade 2 UNBURGER](https://github.com/rsc-pl/Xenoblade-2-Unburger)
- [Xenoblade 3 UNBURGER](https://github.com/rsc-pl/Xenoblade-3-Unburger)
- [Xenoblade X Definitive Edition UNBURGER](https://github.com/rsc-pl/Xenoblade-X-DE-Unburger)

UNBURGER is optional. You can also play without it and use the other launcher features. Xenoblade X Definitive Edition uses the Japanese text slot even when UNBURGER is disabled.

## Getting started

### System requirements

**Linux x86-64**

- A 64-bit x86 Linux system with X11 or Wayland.
- A Vulkan-capable GPU and suitable graphics drivers.
- The AppImage targets GLIBC 2.35 (Ubuntu 22.04 or compatible). FUSE is optional; the AppImage also supports extraction and execution without FUSE.

**Windows x64**

- A 64-bit Windows system.
- A Vulkan-capable GPU and suitable graphics drivers.

Allow enough disk space for your game data, compiled executable, intermediate build files and shader caches. An internet connection is needed to download components and mods that are not already available locally, including the upstream recompilation package on Linux, UNBURGER releases, voice subtitle packs and optional upscaler components.

You need a compatible decrypted dump or `.nup` package made from your own legally obtained game data, including any required updates and add-on content.

### Game Setup

The launcher is distributed as a prebuilt application. You do not need to build the launcher from source to use it. Setup recompiles your game files locally and prepares the shaders used by the game.

On Linux, the AppImage includes a managed Python environment, the recompilation dependencies and the shader harness. The optional PBR Workbench uses the same Python environment. You do not need to install Python or its modules separately to use the bundled environment.

The native Linux Setup builds the game executable and runtime against the host system. It therefore needs a native C/C++ toolchain, CMake 3.25 or newer, Ninja, pkg-config and the development libraries for Opus, libvpx, Vorbis, Ogg and dav1d. These are requirements for building the game during Setup, not for launching the prebuilt AppImage. Setup checks for the required components; see the [build instructions](docs/BUILD.md) for details. The optional Proton/UMU backend for Xenoblade 2 also needs a native Linux Zig compiler for Windows-target linking. The launcher can install and manage a GE-Proton runner.

On Windows, the portable package includes the compiler toolchain, managed Python environment, per-title runtime DLLs, import libraries, maps, runtime sources and shader harness used by Setup. No separate C++ toolchain or Python installation is required.

### Installation

Download the package for your operating system from [GitHub Releases](https://github.com/rsc-pl/UNBURGER-Xenoblade-Recomp-Launcher/releases).

- **Linux:** Download the x86-64 AppImage, make it executable in your file manager and open it. If FUSE is unavailable, run it with `--appimage-extract-and-run`. A `tar.zst` distribution archive is also available. Check the matching `.sha256` file to verify the download.
- **Windows:** Download and extract the Windows x64 ZIP archive, then start `xenoblade-launcher.exe` from the extracted directory. Keep the folder contents together; the launcher reads `manifest.json` and the `share/` directory during Setup and Play.

The native backend is selected by default. On Linux, you can optionally select Proton/UMU for Xenoblade 2.

1. Choose one of the four supported games.
2. Select your game files and an installation directory.
3. Choose whether to install UNBURGER, along with any available optional content.
4. Start Setup. The launcher prepares the game files, installs the selected patches, builds the executable and prepares its shaders.
5. Once Setup finishes, press **Play**.

The first Setup can take a while, depending on your hardware and the amount of shader and pipeline preparation required. Compilation is parallel and subsequent Setup runs reuse unchanged objects and compatible caches. Subsequent launches reuse the prepared executable and caches. Some pipelines can only be discovered during gameplay and prepared on a later Setup or launch. Run Setup again when a patch or runtime update requires it, or after replacing the Windows package with a newer release. There is normally no need to remove your existing installation or clear its caches.

## How static recompilation works

The game originally runs ARM64 machine code. Static recompilation translates that code ahead of time into code that can run on an x86-64 processor. The launcher uses the recompilation tools from the upstream project. On Linux, Setup builds a native ELF executable by default; for Xenoblade 2 it can also build a Windows-target executable for the optional Proton/UMU backend. On Windows, Setup builds a native PE executable and links it against the title's runtime DLL. The shared runtime implements the services the game expects from the console, with Vulkan handling the graphics.

This reduces some of the CPU overhead associated with conventional emulation. The original game logic and assets still come from your own game files. Performance depends on your hardware, drivers and the scene being rendered. Shader and pipeline compilation can still cause stutter during gameplay, particularly when visiting new areas. Frame pacing and rendering performance vary between the four games, rendering and upscaler availability depend on the GPU and driver, and some graphics enhancements are experimental.

## Building from source

This section is for developers who want to build the launcher itself or create distribution packages. It is not required when using a prebuilt launcher release.

The launcher is written in Rust using Iced. The native runtime is written in C++, and the shader harness is built with .NET. Source builds require the appropriate Rust and native toolchains, a supported host Python and the other tools described in the [build instructions](docs/BUILD.md).

On Linux, build the launcher executable from `launcher/`:

```sh
cargo build --release --locked
```

Run `target/release/xenoblade-launcher` from the `launcher` directory. For AppImage packaging, runtime dependencies and building the shader harness, follow the [build instructions](docs/BUILD.md).

On Windows x64, the launcher builds from the same Cargo workspace using the `x86_64-pc-windows-msvc` target with a static C runtime, producing `xenoblade-launcher.exe`. The portable package is assembled with `python3 packaging/build_windows_package.py` from the Windows launcher executable, the four per-title runtime DLLs with their import libraries and maps, the win-x64 shader harness, the managed Windows Python payload built by `packaging/build_python_payload_windows.py`, the pinned Zig toolchain archive and the public `runtime-native` source closure. The builder writes `manifest.json` and creates `Xenoblade-Recomp-Launcher-<version>-windows-x64.zip`; its `--mode verify` option checks an assembled folder or archive. The [build instructions](docs/BUILD.md) cover the Windows toolchain requirements and commands.

Further documentation:

- [Architecture](docs/ARCHITECTURE.md) and [Setup pipeline](docs/SETUP_PIPELINE.md)
- [Configuration reference](docs/INI_REFERENCE.md) and [mod format](docs/MOD_FORMAT.md)
- [UNBURGER integration](docs/UNBURGER.md) and [voice pack format](docs/VOICE_PACK_FORMAT.md)
- [Proton manager](docs/PROTON_MANAGER.md) and [upstream compatibility](docs/UPSTREAM_COMPATIBILITY.md)
- [Testing](docs/TESTING.md), [diagnostics](docs/DIAGNOSTICS.md) and [known limitations](docs/KNOWN_LIMITATIONS.md)

## Reporting problems

If you run into a problem, open an issue with your launcher version, game version, operating system and version, GPU, selected backend and a description of what happened. Relevant logs from the Diagnostics page are especially helpful; review exported logs for local paths before sharing. Please leave out game files, encryption keys, saves and personal information.

## Credits and licence

The main project this launcher builds on is [xc2-ns2-recomp](https://github.com/weile10000/xc2-ns2-recomp) by weile10000. It provides the foundation for static recompilation of the Xenoblade 2 Nintendo Switch 2 Edition. The launcher pins the upstream bootstrap package and integrates selected upstream runtime changes separately. See [upstream compatibility](docs/UPSTREAM_COMPATIBILITY.md) for the applicable versions and integration details. Much of the rendering and gameplay functionality in Xenoblade 2 comes from this project.

The Xenoblade 3 native integration builds on the boot code and game-specific adapters from [XC3-PC-PORT](https://github.com/leitoga/XC3-PC-PORT) by leitoga. Xenoblade X Definitive Edition support adapts the boot sequence and SDK hooks from [Xenoblade X PC port](https://github.com/leitoga/XCX-PC-PORT) by leitoga. Xenoblade 1 Definitive Edition support was developed within this runtime with reference to other recompilation projects. All four titles share the native runtime on Linux and Windows.

Thanks also to the developers of these recompilation projects for their work on rendering, shaders, compatibility and build tooling:

- [leitoga/XC2-PC-PORT](https://github.com/leitoga/XC2-PC-PORT)
- [MorpheusCode117/xc3-ns2-recomp](https://github.com/MorpheusCode117/xc3-ns2-recomp)
- [oakosb/xc3-ns2-recomp](https://github.com/oakosb/xc3-ns2-recomp)
- [jmars125/xc3-recomp](https://github.com/jmars125/xc3-recomp)
- [NoobClearZ/XC3Recomp](https://github.com/NoobClearZ/XC3Recomp)
- [MorpheusCode117/xc1de-ns2-recomp](https://github.com/MorpheusCode117/xc1de-ns2-recomp)
- [Duck912/xcde-ns2-recomp](https://github.com/Duck912/xcde-ns2-recomp)

The project is licensed under the [GNU General Public License v3.0 or later](LICENSE). See [third-party notices](THIRD_PARTY_NOTICES.md) and the [Xenoblade 3 source provenance](runtime-native/vendor/xc3/UPSTREAM-PROVENANCE.md) for the origins and licences of included code and dependencies.
