# Upstream compatibility

The launcher builds on `weile10000/xc2-ns2-recomp` v0.4.0 at commit
`1732b2b64b9106bbce4e7942fb4553bd1167a127`. This page records the exact pin, the maintained
patches, the build interfaces, layer separability and the procedure for evaluating a new upstream
release.

## Pinned production upstream

| Fact | Value |
|---|---|
| Repository | `https://github.com/weile10000/xc2-ns2-recomp` |
| Version | `v0.4.0` |
| Commit | `1732b2b64b9106bbce4e7942fb4553bd1167a127` |
| Package asset | `XC2-package-dist-0.4.0.zip` (250,957,764 bytes) |
| Package SHA-256 | `bcc356ba2d826f1f0ee5e82bd856a0ddd875b068c088ffe02b9292b3d2fed58a` |
| Target downloaded by the bootstrap | v0.4.0 package and `SHA256SUMS.txt` from the official release |

The package is installed on demand by Setup; it is not vendored into this repository. The launcher
never ships or downloads game data, and it does not execute the original Windows launcher from the
package.

The launcher's own product version is a separate four-component identifier
(`UPSTREAM_MAJOR.UPSTREAM_MINOR.UPSTREAM_PATCH.LAUNCHER_REVISION`), defined by
`LAUNCHER_PRODUCT_VERSION` in `launcher/crates/launcher-core/src/version.rs`; see
[`BUILD.md`](BUILD.md). It is not the upstream pin and is not derived from it at runtime.

Setup hashes the installed `engine/xc2_setup.py` to classify the payload. A verified v0.4.0 payload
is current and reused. A supported v0.3.6 payload is migrated by normal online Setup to v0.4.0, and
the previous `app/` is kept under `work/updates/previous/` for recovery.

## Maintained adapter patches

The native Linux path needs three stacked patches to the pinned `engine/xc2_setup.py`. The
current stack is embedded in `launcher-core` under `assets/native-linux/0.4.0/` and applied to a
generated copy, never in place. Every stage is hash-verified; a mismatch is a visible
`AdapterIncompatible` and no process starts.

| Stage | Input | Patch | Output |
|---|---|---|---|
| 1 | upstream `xc2_setup.py` `2f48fd476588722e2480c592fb122db58bef61b1931cdb5703667579734689b3` | `linux-link.diff` `5f2b73fc0ed1544dce47c84a404b9fa1da7feb1bff551cac85c200f1054fa30e` | `859b4eb28ee92d69c45b8af13679a811442ec8734653c984b122a41d96c130f7` |
| 2 | stage 1 result | `python-resolve.patch` `249f8f8a8ea1749edcaa749c6acc103d4f16c0a5376e0f35e57015c58b875ba1` | `ef78384267bb757d7575707208b96cc091985c2d54e192988497218675a5286b` |
| 3 | stage 2 result | `native-host.patch` `7f82de5463a19c0c9fd36528a6880cf8fadd2f308f75734da00aa6612cf6f3ad` | `47f83d185cdf9dd4c3f63291a26961fda2282eecd69531969618134911262f3b` |

The adapter values live in `launcher-core/src/setup/native_link.rs`: `ADAPTER_0_4_0` is the
current stack and `ADAPTER_0_3_6` the retained one, both listed in `SUPPORTED_ADAPTERS` newest
first. The active revision is chosen from the installed engine's SHA-256, so an existing v0.3.6
install keeps its verified patches. `CURRENT_NATIVE_LINK_UPSTREAM_VERSION` names the version the
About page displays (`v0.4.0`); `NATIVE_LINK_UPSTREAM_VERSION` remains the v0.3.6 baseline the
adapter was first written against. The `BASE_SHA256`, `DIFF_SHA256`, `LINK_RESULT_SHA256`,
`PYTHON_PATCH_SHA256`, `PYTHON_RESULT_SHA256`, `HOST_PATCH_SHA256` and `RESULT_SHA256` aliases
name the retained v0.3.6 stages.

The vendored `runtime-native/vendor/xc2/setup/xc2_setup.py` is the exact v0.3.6 base
(`4996010a…`). It is test data for the retained legacy adapter: the unit and integration tests that
exercise `prepare_adapter` need a byte-exact baseline. Production never runs it. Setup patches the
player's installed v0.4.0 `engine/xc2_setup.py` (`2f48fd47…`), so the v0.4.0 engine, including its
prefill and progress-status handling, is what runs.

What each patch does:

1. **`linux-link.diff`** adds the native-hosted link: an optional native object directory, stale
   PCH removal instead of blind reuse, the sidecar PCH stamp (header hashes and mtimes, generated
   header, compiler command), `-Xclang -fno-pch-timestamp` plus a cache-busting define, atomic
   output through `xc2_boot.native-tmp.exe` after an ABI check, `HIGH_ENTROPY_VA` clearing after
   the replace, failure cleanup and progress lines, and the `--linux-link` entry point.
2. **`python-resolve.patch`** makes the engine prefer a native ELF `XC2_PYTHON` and use the
   bundled `python.exe` only on Windows. This is what lets every package step run under the
   managed Python environment.
3. **`native-host.patch`** makes the engine usable on Linux: `junction()` becomes a directory
   symlink instead of `mklink /J`, home redaction writes `~` instead of `%USERPROFILE%`, the
   package doctor stops advertising the Windows Zig and `spirv-val.exe` as effective tools, the
   shader step takes the harness from `XC2_SHADER_HARNESS`, the headless prefill and pipeline
   precompile use `XC2_PROTON_RUNNER`, and the manifest finalization is explicit.

The link still targets `x86_64-pc-windows-gnu`; only the host that runs Zig is native Linux. The
separate native ELF build is in `runtime-native/`.

### Runtime and boot patches

The maintained runtime patch `runtime-native/targets/xc2ns2/native/patches/xc2_nav_overlay-ui-language.diff`
(SHA-256 `3db6d0b43b63343b79744d1360125a723858502123e5b7fd3e1112e99736e288`) pins exact lines
in the upstream v0.4.0 `xc2_nav_overlay.cpp` (source SHA-256
`9536f430a0ffe6d56f6f10879a520a43414e8bf1616d6e19f2dc8085074e32ee`). It makes the overlay's own
chrome (banner labels, key hints, toasts and the F4 picker) follow `nxrt::ui::language()`
(`controls.ini [fps] menu_lang`) instead of the title's `[system] language` slot; game BDAT text is
untouched.

The XB3 target applies the diffs in `runtime-native/targets/xc3ns2/native/patches/`:

| Patch | Purpose |
|---|---|
| `xc3_boot-binding-engine-mouse.diff` | boot input/engine wiring and mouse camera |
| `nxrecomp-extra-entry-extent.diff` | lifter entry-extent correction |
| `nxrecomp-intra-function-ret.diff` | intra-function return handling |
| `nxrecomp-stlr-seqcst.diff` | `stlr` sequential-consistency handling |
| `nxrecomp-br-dispatch-lr.diff` | branch dispatch through `lr` |
| `nxrecomp-dp1-opcode2-pac.diff` | data-processing opcode-2 PAC handling |
| `nxrecomp-tier2-pac-register.diff` | tier-2 PAC register handling |

`apply_upstream_patch.py` refuses a source that does not match byte for byte: there is no fuzz and
no line offset. A new upstream snapshot means regenerating a diff against it and re-running the
affected test (`ctest -R xc2_nav_ui_language` for the XB2 overlay patch).

The XBX target applies one correction to the installed `nxrecomp` package before it lifts:
`runtime-native/targets/xcxns2/native/patches/nxrecomp-bounded-discovery.diff` (SHA-256
`fcd671015d45c1ce230c226d932d96f5038ff5906993ddbe1abdfaab7ef96201`, against the v0.4.0
`program.py` `6d4c0daecb07fb60af09fdb64c09bf56a65a6f6d29057fda7c6d56fa416e1663`, result
`0c878889db8d0788bb8f7054aad98dcfbdaa51deb4bbb5ef1caf4f94be03afff`). It makes discovery end a
found entry at the next known entry and rescan an entry whose end shrank, so one large gap without
unwind data is not lifted into every branch target. `patch_nxrecomp.py` verifies the source, patch
and result hashes, applies the correction to the installed package only, and writes a small marker
beside it.

## Build interfaces

The shared runtime is a CMake project:

```bash
TASK_ROOT="${TASK_ROOT:-$HOME/xc2-builds}"
cmake -S runtime-native -B "$TASK_ROOT/xc2-native-build" -G Ninja \
  -DNXRT_BUILD_GFX=ON -DNXRT_BUILD_GAMES=ON -DNXRT_GAMES="xc2ns2;xc3ns2;xc1de;xcxns2"
cmake --build "$TASK_ROOT/xc2-native-build"
```

| Option | Default | Meaning |
|---|---|---|
| `NXRT_BUILD_TESTS` | `ON` | build `nxrt_tests` and register CTest entries |
| `NXRT_BUILD_GFX` | `OFF` | graphics shell (SDL3, Vulkan, NVN front end) |
| `NXRT_BUILD_GAMES` | `OFF` | build game modules under `games/` |
| `NXRT_GAMES` | `xc2ns2;xc3ns2;xc1de;xcxns2` | semicolon-separated module ids (only used when `NXRT_BUILD_GAMES` is on) |
| `NXRT_TEST_GAME` | empty | module id used to run the tests |
| `NXRT_BUILD_LIFT_TESTS` | `ON` | lift test programs with `nxrecomp` and run them with CTest |

### Runtime build identity

The About page reports the runtime identity passed as `NXRT_BUILD_COMMIT`. A build that knows the
identity supplies it with `-DNXRT_BUILD_COMMIT=<identity>`; without a value the page reports
`unknown`. Configuration never queries Git or another version-control system, so a build needs no
repository metadata and works from an exported source tree. Keep this explicit input when the
runtime CMake files are rebased; do not reintroduce automatic version detection.

A bare runtime build stays game-independent. The shipped title adapters are `xc2ns2`, `xc3ns2`,
`xc1de` and `xcxns2`. The native ELF link is driven by
`runtime-native/targets/<title>/native/build_native_boot.sh`, which consumes the player's lifted
C++ and writes `build/native/install-manifest.json`.

## Compatibility contracts

- **Runtime ABI.** The Windows target exports 17 names from `xc2_rt.def`. A changed export set
  requires a rebuilt link and a rebased adapter; a missing ABI is an error, never an empty
  manifest entry.
- **Config format.** `nxrt.ini` keys are compared with the installed file. Added and removed
  `(section, key)` pairs are reported, but the launcher never rewrites configuration.
- **Lift/link cache.** The native cache key covers the effective patched lift hash, compiler
  identity, CPU, flags, headers, runtime ABI, stub sources, module list and install root. An IPS
  install, removal or update changes the lift hash, so no object from the previous patch can be
  paired with the new executable. Reuse requires the recorded artifact and the current inputs to
  match; a mismatch reruns the step instead of trusting `status.json`.
- **Shaders.** The cache is append-only and keyed by archive size/mtime, harness and script hashes.
  A missing or stale stamp is pending work, not a completed step.

## Layer separability

The launcher workspace, the native runtime, the upstream setup engine and the optional UNBURGER
provider can be replaced independently:

- Workspace: `launcher/Cargo.toml` with `launcher-core`, `launcher-unburger` and
  `xenoblade-launcher` (`launcher-gui`).
- Runtime: `runtime-native/`.
- Upstream setup engine: the pinned `weile10000/xc2-ns2-recomp` package, recorded by the adapter.

### Layers and ownership

```text
launcher-gui (Iced)       view models, navigation, consent prompts; never builds a process
launcher-core             backend abstraction, storage, Setup orchestration, mods, voice,
                          diagnostics, launcher updates, Proton manager
  └── backend trait       ProtonBackend (Linux/UMU) and one native ELF backend per title
launcher-unburger         release discovery, archive validation, IPS planning and mod lifecycle
runtime-native            game-independent OS/HLE runtime and graphics shell
  ├── games/<id>/         game adapter data and title facts
  └── targets/<id>/       target descriptor, lift/link scripts, manifest writer
upstream setup engine     xc2_setup.py and its payload, pinned by the adapter record
```

**GUI to core.** The GUI depends on `ExecutionBackend`, `SetupEngine` and `StorageLayout`, not on
upstream file names. `launcher-gui/tests/no_process.rs` mechanically forbids process construction
in the view layer, so another front end can reuse `launcher-core`.

**Core to backend.** `ExecutionBackend` is the only place a launch plan is formed. One
implementation ships for the Windows route (`ProtonBackend`) and one native ELF implementation per
title (`NativeLinuxBackend`, `Xb3NativeBackend`, `Xb1NativeBackend`, `XcxNativeBackend`). Adding a
host backend means implementing the trait, not editing the GUI.

**Core to upstream engine.** The Rust side invokes the upstream setup script through a versioned
adapter. The adapter is local and an upstream ZIP does not overwrite it. An upstream change is
detected by the declared version and patch application, not by patching Rust game logic.

### Host and game boundaries

Host assumptions are kept in a small number of named places: XDG and `$HOME` resolution, Steam and
managed Proton roots, Linux-only system reads, process-group control, and the UMU/native shell
wrappers. [`PORTABILITY.md`](PORTABILITY.md) lists the rules. A non-Linux host may be unsupported,
but it must not silently read a foreign file or report a syscall as successful without evidence.

`runtime-native` is game-independent. A title is added as a module:

| Piece | Location | Role |
|---|---|---|
| Data adapter | `runtime-native/games/<id>/<id>_data.cpp`, `<id>_game.h` | identity, title ids, Build IDs, file names |
| Core adapter | `runtime-native/games/<id>/<id>_core.cpp` | title facts from `main.npdm`; links `nxrt` |
| Target descriptor | `runtime-native/targets/<id>/target.json` | machine-readable target identity |
| Native build | `runtime-native/targets/<id>/native/build_native_boot.sh`; XC2 and XC3 also ship `write_native_manifest.py` | ELF link; the launcher or that helper writes `install-manifest.json` |

CMake keeps the base build game-free (`NXRT_BUILD_GAMES=OFF`). A module is built with
`-DNXRT_BUILD_GAMES=ON -DNXRT_GAMES="xc2ns2;xc3ns2;xc1de;xcxns2"`. The shipped adapters are the
four Xenoblade Switch 2 targets. The launcher never embeds a game adapter's C++; it names the target
through the build script and the install manifest.

### UNBURGER is optional

- `launcher-core` defines the `TranslationHook` trait. The dependency points from
  `launcher-unburger` to core, never the reverse; the GUI composition root supplies the adapter.
- With `TranslationSelection::Original`, the hook performs no translation work. The pipeline keeps
  `doctor -> ingest -> lift -> link -> shaders -> done`; the `translation` step is omitted.
- If a translation is selected but no hook was supplied, Setup fails with
  `SetupFailure::TranslationUnavailable`. It is not silently skipped.
- Removing UNBURGER means removing `launcher-unburger`, the GUI adapter and the registry entries;
  core and runtime continue to work.

### Licenses and attribution

| Component | License | Evidence |
|---|---|---|
| Launcher crates | GPL-3.0-or-later | `launcher/Cargo.toml` |
| `runtime-native` | GPL-3.0 | `runtime-native/LICENSE` |
| Runtime third-party | MIT-style (FidelityFX SDK, NVIDIA NIS/Streamline) | `runtime-native/third_party/*/LICENSE.txt`; `ffnvcodec` headers carry the notice |
| Shader harness | Mesa NAK MIT, Ryubing MIT, Sascha Willems MIT, SuperMarioWonderRecomp MIT, `smo-recomp` GPL-3.0 | `shader-harness/third_party/` and the upstream notices |
| Cargo dependencies | permissive licenses, no unlicensed package | `cargo metadata --offline` in `THIRD_PARTY_NOTICES.md` |

The release package carries the corresponding notices: the root `LICENSE` and
`THIRD_PARTY_NOTICES.md`, the shader-harness licence texts, and the `runtime-native` licence and
notices. See [`../THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md) and the packaging limitation
in [`KNOWN_LIMITATIONS.md`](KNOWN_LIMITATIONS.md).

### Changing one layer

- New game: add `runtime-native/games/<id>/` and `targets/<id>/`, then build with
  `NXRT_BUILD_GAMES`. Do not add game code to `launcher-core` or `launcher-gui`.
- New host: implement `ExecutionBackend`; keep host paths in the portability layer.
- Drop UNBURGER: remove the crate and its GUI adapter; core and runtime stay.
- Update upstream: change the pin and re-check the CLI and patch contract; no GUI rewrite.

## Evaluating a new upstream release

A new upstream release is adopted by changing the pin in this repository. The launcher does not
install upstream payload updates after Setup; evaluation is a manual procedure:

1. **Discover.** Read the GitHub releases and keep stable `vX.Y.Z` tags only. The release must
   carry `XC2-package-dist-<version>.zip`, `xc2-launcher-<version>-src.zip` and `SHA256SUMS.txt`.
2. **Verify.** Hash the package and compare it with the exact line in `SHA256SUMS.txt` before it
   becomes the pinned Setup input. A missing line or a mismatch is a refusal.
3. **Inspect.** Compare `engine/xc2_setup.py`, `runtime/xc2_rt.def` and the `nxrt.ini` key set with
   the installed payload.
4. **Rebase.** Regenerate each adapter diff against the new script, apply the stack in order, and
   record every result hash in `native_link.rs`. Add the revision to `SUPPORTED_ADAPTERS`; the
   active revision is selected from the installed engine's SHA-256, so an existing install keeps
   its verified adapter. If the ABI changed, re-check the 17 exports and rebuild the link.
5. **Test.** Run the affected `launcher-core` tests, the CTest entries and the public gates, then
   update the pin and the recorded package identity.

A payload whose engine hash matches no supported adapter is refused with a visible
incompatibility; it is never patched blind.

## Package acquisition

Setup ensures `<install>/app` holds the pinned payload. The `bootstrap_payload` step downloads
`XC2-package-dist-<version>.zip` and `SHA256SUMS.txt` from the official release, or reads a local
archive with a supplied sums file. It verifies the SHA-256, extracts through the safe-entry checks
into `work/updates/` staging and moves the payload into `app/`. An incomplete `app/` is moved to
`work/updates/previous/app-invalid-<stamp>` before the fresh payload is installed; a complete
payload returns immediately. Player data outside `app/` is never touched, and the downloaded
archive is kept in `work/updates/downloads/`.

```text
work/updates/downloads/               verified package and SHA256SUMS.txt
work/updates/staging/bootstrap-<v>/   extraction directory
work/updates/previous/app-invalid-*   an incomplete app/ moved aside
```

## Tests

`cargo test -p launcher-core updates::` uses synthetic temporary directories and a fake HTTP
transport, so nothing is downloaded. It covers `SHA256SUMS.txt` parsing and rejection, GitHub
release parsing and compatibility filtering, digest and checksum validation, the explicit release
index, structural verification, managed versus unmanaged images, rollback and interrupted
replacement.

`launcher-core/tests/setup_integration.rs` runs the production `SystemRunner` and a real
`/usr/bin/python3` with a controlled engine and a controlled native link, and proves the
orchestration pipeline, progress, translation ordering, resume, manifest preservation, failure,
cancellation, log tail and checkout mode. The compilation and link in that suite are controlled;
a real native compile on a retail dump is the remaining verification.
