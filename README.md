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

Play Xenoblade 1, 2, 3 and X natively on Linux, with one launcher for all four games and built-in support for the UNBURGER retranslation mods.

The launcher takes care of the steps normally involved in setting up a static recompilation. You can provide your own game files, choose which mods to install and configure the game through a desktop interface. There is no need to run the recompilation tools or prepare shaders by hand during a normal installation.

## Supported games

| Game | Edition | Required game version |
| --- | --- | --- |
| Xenoblade 1 Definitive Edition | Nintendo Switch 2 Edition | 2.0.0 |
| Xenoblade 2 | Nintendo Switch 2 Edition | 3.0.1 |
| Xenoblade 3 | Nintendo Switch 2 Edition | 3.0.0 |
| Xenoblade X Definitive Edition | Nintendo Switch 2 Edition | 2.0.0 |

All four games use the same native runtime and launcher, with separate installations, settings, saves, mods and shader caches.

The current release targets Linux x86-64. Native Linux is the default backend for all four games. An optional Proton/UMU compatibility backend remains available for Xenoblade 2. Native Windows x64 support is in development, but the complete Setup and Play workflow is not yet available as a supported release.

## Features

### Launcher

- Guided Setup, from importing the game files to recompiling the executable and preparing shaders.
- Automatic download and verification of the compatible recompilation payload and required managed components.
- Parallel Setup and incremental rebuilds, with build concurrency chosen from available CPU and memory resources. Valid compiled modules, dependency information and shader caches are reused; runtime-only changes can rebuild and relink without lifting unchanged game code again.
- Build and cache identity checks detect changes to runtime sources, compiler inputs and game modules before reusing a compiled executable.
- Launcher update checks through GitHub Releases, with verified installation and rollback for managed AppImages.
- Built-in UNBURGER installation with support for compatible local patch archives, update and rollback controls, and **Force Update** to refresh release metadata and reinstall a compatible patch. Original installations work without UNBURGER.
- Mod management with ZIP and folder imports, load order, enable/disable controls, cheats and conflict reporting.
- Per-game graphics, audio and input settings, save folder access and diagnostics.
- Optional NVIDIA DLSS installation directly from the graphics settings.
- Per-game CPU scheduling options for AMD processors with asymmetric CCDs, including a choice of 3D V-Cache or standard cores.

### Graphics and controls

Press **F1** while playing to open the recompilation settings menu. Many settings can be changed without restarting the game.

The native runtime supports configurable rendering and output resolution, frame rate settings, AMD FSR 3.1, NVIDIA DLSS and DLAA on compatible hardware. It also provides shader and graphics pipeline preparation during Setup, with on-demand translation and compilation for new shaders and pipelines encountered during gameplay. Prepared shaders and pipeline caches are reused in later sessions. Pipeline preparation prioritises recorded and immediately needed graphics work, with configurable Balanced and Smooth preparation modes. Keyboard and mouse controls, gamepad support and configurable bindings are available across all four games. Some settings and enhancements are specific to individual games.

DLSS requires two NVIDIA components: the NGX Runtime and the NGX Build SDK. The launcher can download both through its **Install DLSS** action. Once installed, rebuild the runtime and relink the game using the action provided in the launcher. This does not require lifting the game code again.

### Performance and frame pacing

The shared native renderer supports asynchronous command submission and configurable presentation lead. On a GeForce RTX 4090, gameplay testing across all four games showed substantially better frame pacing with the following explicit settings in the installation's `nxrt.ini`:

```ini
[nvn]
mirror_capture = on
present_ahead = 1
```

These are optional performance settings, not universal defaults. Mirror capture consumes additional memory, and rendering correctness and stability can depend on the title, GPU and driver. If you see flickering, incorrect textures or instability, restore the previous settings or try `present_ahead = 0`. Keep the existing automatic memory-budget policy on hardware that has not been validated. See the [INI reference](docs/INI_REFERENCE.md) for the actual defaults and configuration precedence.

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

### Xenoblade X enhancements

- Scene reconstruction with NVIDIA DLSS, DLAA and AMD FSR 3. DLAA has been tested in gameplay; the other reconstruction modes still need broader validation.
- Character Customization in the launcher and the F1 menu, with individual appearance sliders from 70% to 140%, including bust-scale controls.
- Live adjustments once the runtime has seen the character model, without restarting the game or manually rebuilding the model.
- Individual reset controls and Reset All. At 100%, supported party characters return to their original game-defined proportions, while the Avatar uses its character-creation values. These adjustments do not modify save data.
- Character names follow the active UNBURGER translation when installed.

The game retains its own dynamic resolution; the Xenoblade 2 render-resolution lock does not apply.

## UNBURGER retranslation

UNBURGER is an English retranslation based on the original Japanese text, with a focus on restoring the meaning, terminology, names, characterisation and nuances of the dialogue.

The Xenoblade X Definitive Edition UNBURGER patch also provides an uncensored restoration of the game, reversing censorship changes in addition to retranslating the original Japanese script.

UNBURGER is selected by default during Setup for all four supported games. The launcher finds a compatible Nintendo Switch 2 release, installs the translation and applies the required ExeFS patches before recompilation. It also configures the Japanese language slot used by the mod. You can choose a specific compatible release or supply your own patch archive.

The recompilation's own in-game menus have also been adapted to UNBURGER. Where supported, the relevant character names and terminology in the F1 menu and title-specific features such as Xenoblade 2's wardrobe and navigation interface follow UNBURGER instead of the official English localisation when the retranslation is active. Without the mod, the relevant names and terminology follow the game's active language where supported.

Xenoblade 2 also supports the optional **UNBURGER English Voice Subtitles** pack (downloaded automatically). It adds English subtitles to Japanese voice lines that are normally left unsubtitled, including dialogue outside the game's regular subtitle sequences. You can install the pack through the launcher and control its display from F1.

For more about the retranslations, see the individual projects:

- [Xenoblade 1 Definitive Edition UNBURGER](https://github.com/rsc-pl/Xenoblade-DE-Unburger)
- [Xenoblade 2 UNBURGER](https://github.com/rsc-pl/Xenoblade-2-Unburger)
- [Xenoblade 3 UNBURGER](https://github.com/rsc-pl/Xenoblade-3-Unburger)
- [Xenoblade X Definitive Edition UNBURGER](https://github.com/rsc-pl/Xenoblade-X-DE-Unburger)

UNBURGER is optional. You can also play without it and use the other launcher features. Xenoblade X currently uses the Japanese text slot even when UNBURGER is disabled.

## Getting started

### Requirements

You'll need a 64-bit x86 Linux system with a Vulkan-capable GPU and suitable drivers, a native C/C++ toolchain, CMake, Ninja and pkg-config. Setup checks for the development libraries for Opus, libvpx, Vorbis, Ogg and dav1d before building the native runtime. The AppImage build includes a verified portable CPython 3.13.18 payload for Setup and targets a GLIBC 2.35 baseline (Ubuntu 22.04 or compatible); source builds can use a supported host Python. Setup-built game executables also depend on the host's compiler and libraries. See the [build instructions](docs/BUILD.md) for details.

Allow enough disk space for your game data, compiled executable, intermediate build files and shader caches. An internet connection is needed for components and mods that are not already available locally.

**You must legally own the game and dump it yourself from your own game cartridge, along with any required updates and add-on content you have legally obtained.** Provide a compatible decrypted dump or `.nup` package made from your own game data. This project does not provide or distribute any game files, game assets, ROMs or encryption keys. The launcher does not download games or decrypt game data.

### Installation

Download the AppImage from this repository's Releases page, make it executable in your file manager and open it.

1. Choose one of the four supported games.
2. Select your game files and an installation directory.
3. Choose whether to install UNBURGER, along with any available optional content.
4. Start Setup. The launcher prepares the game files, installs the selected patches, recompiles the game and prepares its shaders.
5. Once Setup finishes, press **Play**.

The first Setup can take a while, depending on your hardware and the amount of shader and pipeline preparation required. Compilation is parallel and subsequent Setup runs reuse unchanged objects and compatible caches. Subsequent launches reuse the prepared executable and caches. Some pipelines can only be discovered during gameplay and prepared on a later Setup or launch. Run Setup again when a patch or runtime update requires it. There is normally no need to remove your existing installation or clear its caches.

## How static recompilation works

The game originally runs ARM64 machine code. Static recompilation translates that code ahead of time into code that can run on an x86-64 PC. The launcher uses the recompilation tools from the upstream project and builds a native Linux executable from their output. The shared runtime also contains platform-specific Windows implementations, which are not yet part of the supported release workflow. The shared runtime implements the services the game expects from the console, with Vulkan handling the graphics.

This reduces some of the CPU overhead associated with conventional emulation. The original game logic and assets still come from your own game files. Performance depends on your hardware, drivers and the scene being rendered. Shader and pipeline compilation can still cause stutter during gameplay, particularly when visiting new areas. Frame pacing and rendering performance vary between the four games, and some graphics enhancements are experimental.

## Building from source

The launcher is written in Rust using Iced. The native runtime is written in C++, and the shader harness is built with .NET.

To build the launcher executable:

```sh
cd launcher
cargo build --release --locked
```

Run `target/release/xenoblade-launcher` from the `launcher` directory. For AppImage packaging, runtime dependencies and building the shader harness, follow the [build instructions](docs/BUILD.md).

Further documentation:

- [Architecture](docs/ARCHITECTURE.md) and [Setup pipeline](docs/SETUP_PIPELINE.md)
- [Configuration reference](docs/INI_REFERENCE.md) and [mod format](docs/MOD_FORMAT.md)
- [UNBURGER integration](docs/UNBURGER.md) and [voice pack format](docs/VOICE_PACK_FORMAT.md)
- [Proton manager](docs/PROTON_MANAGER.md) and [upstream compatibility](docs/UPSTREAM_COMPATIBILITY.md)
- [Testing](docs/TESTING.md), [diagnostics](docs/DIAGNOSTICS.md) and [known limitations](docs/KNOWN_LIMITATIONS.md)

## Reporting problems

If you run into a problem, open an issue with your launcher version, game version, Linux distribution, GPU, selected backend and a description of what happened. Relevant logs from the Diagnostics page are especially helpful. Please leave out game files, encryption keys, saves and personal information.

## Credits and licence

The main project this launcher builds on is [xc2-ns2-recomp](https://github.com/weile10000/xc2-ns2-recomp) by weile10000. It provides the foundation for static recompilation of the Xenoblade 2 Nintendo Switch 2 Edition. The current integration uses upstream v0.4.0. Much of the rendering and gameplay functionality in Xenoblade 2 comes from this project.

The Xenoblade 3 native integration builds on the boot code and game-specific adapters from [XC3-PC-PORT](https://github.com/leitoga/XC3-PC-PORT) by leitoga. Xenoblade X support adapts the boot sequence and SDK hooks from [Xenoblade X PC port](https://github.com/leitoga/XCX-PC-PORT) by leitoga. Xenoblade 1 Definitive Edition support was developed within this runtime with reference to other recompilation projects. All four titles share the native Linux runtime.

Thanks also to the developers of these recompilation projects, whose work was consulted while developing and testing support for the series, particularly when investigating rendering, shader, compatibility and build issues:

- [leitoga/XC2-PC-PORT](https://github.com/leitoga/XC2-PC-PORT)
- [MorpheusCode117/xc3-ns2-recomp](https://github.com/MorpheusCode117/xc3-ns2-recomp)
- [oakosb/xc3-ns2-recomp](https://github.com/oakosb/xc3-ns2-recomp)
- [jmars125/xc3-recomp](https://github.com/jmars125/xc3-recomp)
- [NoobClearZ/XC3Recomp](https://github.com/NoobClearZ/XC3Recomp)
- [MorpheusCode117/xc1de-ns2-recomp](https://github.com/MorpheusCode117/xc1de-ns2-recomp)
- [Duck912/xcde-ns2-recomp](https://github.com/Duck912/xcde-ns2-recomp)

The project is licensed under the [GNU General Public License v3.0 or later](LICENSE). See [third-party notices](THIRD_PARTY_NOTICES.md) and the [Xenoblade 3 source provenance](runtime-native/vendor/xc3/UPSTREAM-PROVENANCE.md) for the origins and licences of included code and dependencies.
