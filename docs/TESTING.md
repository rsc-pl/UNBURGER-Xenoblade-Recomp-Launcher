# Testing

The project has four automated test layers: the hermetic Rust workspace, the native runtime CTest
suite, the shader-harness tests, and external integration against pinned release assets. A required
Rust gate does not pass when its input is missing: an external probe is ignored by default and
fails when selected without its input, and the acceptance runner enforces a minimum executed-case
count. The native C++ framework prints executed, failed and skipped cases separately. A CTest
entry is one group, and its exit code is success when no case failed, so an all-skipped group still
exits 0; use the printed case counts, not the group total, to tell a skipped case from a passed
one.

`scripts/run-acceptance.sh` is the canonical Linux acceptance runner for the Rust layers, the
mandatory external Cargo targets and the isolated runtime-preparation check
(`runtime-native/tests/native_runtime_prepare.sh`). It does not run CTest, the full native graphics
suite, the shader-harness build, the AppImage build or the Windows package checks; run those
separately as described below. `scripts/verify-public.sh` is the shorter Rust-only gate. Native
Windows verification has separate host-side, native-host and privacy scopes; see
[Native Windows verification](#native-windows-verification).

## Rust workspace

From `launcher/`:

```bash
cargo fmt --all -- --check
cargo check --workspace --offline
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo test --workspace --offline
cargo build --release --offline
```

The suite is hermetic: HTTP tests use fake transports, fixtures are synthetic, and no test opens a
socket, reads a real game install or writes outside a temporary directory. Diagnostics, Setup,
Play, mods, voice, updates, UNBURGER and GUI view models each have their own integration tests.
`launcher-gui/tests/no_process.rs` enforces that the GUI never constructs a process.

Focused suites:

```bash
cargo test -p launcher-core --offline diagnostics
cargo test -p launcher-core --offline --test negative_paths
cargo test -p launcher-core --offline app_service::play
cargo test -p launcher-gui --offline --test view_model
cargo test -p launcher-gui --offline --test maintenance
cargo test -p launcher-gui --offline --test no_process
cargo test -p launcher-core --offline proton_manager
cargo test -p launcher-core --offline updates
```

## External integration and fixtures

External integration needs real release assets. They are public downloads with published checksums
recorded in `scripts/test-fixtures.lock.json`; the upstream package fixture pins upstream v0.4.0.
Acquire them into an isolated directory outside the source tree. The examples use `TASK_ROOT` for
that directory; create it first:

```bash
export TASK_ROOT="${TASK_ROOT:-$HOME/xc2-builds}"
mkdir -p "$TASK_ROOT"
```

Prepare the complete fixture set at the same explicit root that the runner will read:

```bash
export XC2_TEST_FIXTURES="$TASK_ROOT/xc2-fixtures"
scripts/prepare-test-fixtures.sh --dest "$XC2_TEST_FIXTURES"
```

For focused work, prepare only the needed ids at the same root. The full acceptance run requires
the complete set:

```bash
scripts/prepare-test-fixtures.sh --dest "$XC2_TEST_FIXTURES" upstream-package unburger-switch2
```

The canonical runner enables the external Cargo features, supplies the fixtures, and fails when a
required target is missing. It also rejects a feature-disabled zero-case binary instead of
reporting it as a pass. The runner also needs an explicit prepared install for the orchestration
probe and an explicit harness archive and executable when those targets are included. Build the
harness publish and pack a `.tar.xz` whose top directory is `dist/`; the `build-appimage.sh` output
directory holds the equivalent bundle. Set every required environment variable before running the
runner:

```bash
shader-harness/build.sh "$TASK_ROOT/harness/dist"
tar -C "$TASK_ROOT/harness" --owner=0 --group=0 --numeric-owner \
  -cJf "$TASK_ROOT/harness/spirv-harness-linux-x64.tar.xz" dist

export XC2_ORCHESTRATION_INSTALL="$TASK_ROOT/upstream-install"  # has work/python-venv/bin/python
export XC2_HARNESS_ARCHIVE="$TASK_ROOT/harness/spirv-harness-linux-x64.tar.xz"
export XC2_TEST_HARNESS="$TASK_ROOT/harness/dist/spirv_harness"
XC2_TEST_FIXTURES="$XC2_TEST_FIXTURES" scripts/run-acceptance.sh
```

The external targets are:

| Feature | Target | Input |
| --- | --- | --- |
| `external-upstream` | `launcher-core` `upstream_package` | `XC2_PACKAGE_ZIP`, `XC2_PACKAGE_SUMS` |
| `external-upstream` | `launcher-core` `upstream_orchestration` | prepared `XC2_ORCHESTRATION_INSTALL` with `work/python-venv` |
| `external-archive` | `launcher-unburger` `real_assets` | `XC2_UNBURGER_ASSETS` |
| none | `launcher-unburger` `real_unburger_archive` (`--ignored`) | `XC2_UNBURGER_ZIP`, `XC2_VOICE_ZIP` |
| none | `launcher-core` `real_voice`, `real_ge_proton` (`--ignored`) | matching `XC2_*` paths |
| `external-harness` | `launcher-core` `harness_archive`, `shader_harness_contract` | current-source harness bundle and built `XC2_TEST_HARNESS` |

`upstream_orchestration` needs an install whose managed venv was provisioned by the upstream
engine. Create it once with the launcher's Setup flow or the upstream `xc2_setup.py`, then point
`XC2_ORCHESTRATION_INSTALL` at it. Fixture preparation does not create this install. Without it the
runner reports a non-zero failure; it does not silently skip. The same prepared install is why the
orchestration probe is not independently reproducible from public inputs alone.

## Optional retail-data probes

These read a game dump owned by the tester and are never part of the default run. Use a disposable
test install containing a copy of the input ExeFS. The XB3 probe installs the mod and writes
configuration and patched ExeFS under the supplied test root. Do not point it at a normal game
installation.

```bash
XB3_LIVE_INSTALL="$TASK_ROOT/xb3-live-install" \
XB3_LIVE_ZIP="$TASK_ROOT/Xenoblade-3-Unburger-Switch2-0.5.0.zip" \
XB3_LIVE_PAYLOAD="$TASK_ROOT/payload" \
cargo test -p launcher-unburger --offline --test xb3_live -- --ignored
```

`XB3_LIVE_INSTALL` must contain an ExeFS `main` at `exefs/main`, `nup_dump/exefs/main`,
`nup_dump/base/exefs/main` or `dump/exefs/main`, and `XB3_LIVE_PAYLOAD` must be a payload root
carrying `tools/mods/exefs_patch.py`. The probe writes the mod, `nxrt.ini` changes,
`build/exefs-patched` and the launcher manifest (`build/xb3-unburger.json`) under that disposable
root; it does not modify the input archive or the vanilla ExeFS it reads.
`scripts/run-acceptance.sh --retail` runs this probe when the `XB3_LIVE_*` variables are set. Run
the probe commands below from `launcher/`.

The shader-census probe is a separate optional probe. It reads the archives under
`XC2_SHADER_VARIANT_INSTALL` and writes its variant inventory into the directory named by
`XC2_SHADER_VARIANT_OUT`; that output directory is cleared and recreated first, so use a fresh
disposable path:

```bash
XC2_SHADER_VARIANT_INSTALL="$TASK_ROOT/install" \
XC2_SHADER_VARIANT_OUT="$TASK_ROOT/output" \
cargo test -p launcher-core --offline shader_census::tests::inventories_real_control_variants_when_provided -- --ignored
```

Both probes read the tester's own game data and leave the source tree unchanged. Neither is part
of the default run; `run-acceptance.sh --retail` covers only the XB3 live probe.

## Native runtime

Configure an isolated build directory. The graphics dependencies described in
[`BUILD.md`](BUILD.md) are fetched on the first graphics configure:

```bash
cmake -S runtime-native -B "$TASK_ROOT/xc2-native-build" -G Ninja \
  -DCMAKE_BUILD_TYPE=Release \
  -DNXRT_BUILD_TESTS=ON
cmake --build "$TASK_ROOT/xc2-native-build" --target nxrt_tests
ctest --test-dir "$TASK_ROOT/xc2-native-build" -j1
```

The graphics build adds the NVN2/Vulkan front end. Build both test executables, because CTest
registers groups from each of them:

```bash
cmake -S runtime-native -B "$TASK_ROOT/xc2-native-gfx-build" -G Ninja \
  -DCMAKE_BUILD_TYPE=Release \
  -DNXRT_BUILD_TESTS=ON -DNXRT_BUILD_GFX=ON
cmake --build "$TASK_ROOT/xc2-native-gfx-build" --target nxrt_tests nxrt_gfx_tests
ctest --test-dir "$TASK_ROOT/xc2-native-gfx-build" -j1
```

The graphics tests require the Khronos validation layer. Install it from the distribution package or
the Vulkan SDK, then expose its loader search path process-scoped, for example:

```bash
export VK_LAYER_PATH=/path/to/vulkan/explicit_layer.d
export LD_LIBRARY_PATH=/path/to/vulkan/lib:$LD_LIBRARY_PATH
```

The preparation Setup performs before a title link has its own check, which starts from an empty
build directory, verifies the dependency closure and recovers a deleted archive:

```bash
runtime-native/tests/native_runtime_prepare.sh
```

The four-title hermetic build fixtures under `runtime-native/targets/shared/tests/` cover fresh
and unchanged preparations, runtime implementation/header changes, generated-source changes,
compiler configuration changes, explicit and automatic parallelism, recovery of unverified
generated sources, and manifest/provenance publication consistency:

```bash
runtime-native/targets/shared/tests/test_implementation_contract.sh
runtime-native/targets/shared/tests/test_migration_fixture.sh
runtime-native/targets/xc1de/native/tests/test_boot_fixture.sh
runtime-native/targets/xc2ns2/native/tests/test_boot_rebuild.sh
runtime-native/targets/xc3ns2/native/tests/test_boot_fixture.sh
runtime-native/targets/xcxns2/native/tests/test_boot_fixture.sh
```

The manifest parity test (`cargo test -p launcher-core --offline --test native_manifest_parity`)
proves that the launcher's Rust writers and the shared Python writer produce byte-identical
documents for all four titles. The fixtures report actual compiler/linker/archive invocation
counts and observed worker concurrency.

Run the graphics suite serially. Its scheduler-sampling test is load-sensitive and can fail when the
machine is oversubscribed. `test_gfx_device.cpp::validation_layer_really_reports_errors` provokes a
real validation error and asserts that the layer counted it. If the layer is absent, the graphics
tests fail explicitly; a run without the validation oracle is not a pass.

A native case that lacks an optional prerequisite prints `[ SKIP ]` and appears in the skipped
count; it is not a passed case. CTest registers one entry per group and does not turn an all-skipped
group into a failure, so a group total is not evidence that its cases ran. The minimum executed-case
checks in `scripts/run-acceptance.sh` are the required release contract for the targets they cover.

`tests/lift` is added only when all three conditions hold: `NXRT_BUILD_LIFT_TESTS` is `ON` (the
default), `../recomp/cmake/NxRecomp.cmake` exists, and `../tools/.venv/Scripts/python.exe`
(Windows) or `../tools/.venv/bin/python3` (Unix) exists. The lift tests also need the AArch64 clang
and Unicorn environment described in `runtime-native/tests/lift/CMakeLists.txt`. Without all
conditions, configure prints that `tests/lift` is off and CTest omits the `lift_*` entries; a
passing base or graphics build is not evidence that those tests ran. `NXRT_RECOMP_INCLUDE` is only
the directory that holds the generated-code ABI headers (`nxrecomp/ctx.h`) for the `nxrt` target;
it does not enable `tests/lift` and does not replace either prerequisite. The `gfx` group's
`table_matches_the_reference_header` cross-checks the NVN entry table
against an optional `mp1r-practice-mod` reference checkout: the directory named by `NXRT_REFS_DIR`,
a `refs/` folder under the test-data root (`NXRT_ROOT` or the nearest parent that holds `runtime/`
and `work/`), or a `refs/` folder two or three levels above the build. Without that reference the
case reports a skip. Supply the reference to run the cross-check; it is not part of the mandatory
suite.

## Shader harness

The harness is built from the pinned Ryubing source and the active translator patches:

```bash
shader-harness/build.sh
"${XDG_CACHE_HOME:-$HOME/.cache}/xenoblade-launcher/shader-harness/dist/spirv_harness" --help
```

`--help` prints usage and exits non-zero by design. A translate smoke test feeds a synthetic NVN2
block and checks the produced SPIR-V without game data. `--warp-tests` writes the synthetic Ampere
regression corpus; the suite asserts the translator's module count and that it refuses invalid
blocks with the expected reason.

The publish directory carries `manifest.json`, which records the source digest and the SHA-256 of
every file. The external acceptance gate
(`cargo test -p launcher-core --features external-harness --test harness_archive`) installs a
bundle from `XC2_HARNESS_ARCHIVE`, runs it, and proves that a payload altered after packaging is
refused by the manifest. Build the publish with `shader-harness/build.sh` from the current source
and pack its `dist/` directory; `build-appimage.sh` creates the same bundle under its output
directory. There is no separate accepted artifact and no historical archive hash to compare. The
win-x64 harness build and its manifest are covered under
[Native Windows verification](#native-windows-verification). See [`BUILD.md`](BUILD.md) for the
manifest fields and the cache identity.

## AppImage

`./build-appimage.sh` builds the release binary and the current-source harness, assembles the
AppDir with the `runtime-native` source closure, runs `packaging/verify_payload.py` against the
launcher and the assembled AppDir, creates the image, and extracts it to check the launcher,
the four title build scripts, the harness archive and its manifest. It then runs
`packaging/verify_payload.py` again against the extracted payload. The compatibility check
covers GLIBC, GLIBCXX and CXXABI ceilings, dependency closure, RPATH and RUNPATH entries,
manifest identity and payload closure. Run its disposable self-test with
`python3 packaging/verify_payload.py --self-test`. The minimum resource set is: `spirv-val` is
not required, .NET is not required on the target machine, and no game data or private input is
read. See [`BUILD.md`](BUILD.md) for the prerequisites and the payload contents. A visual start
remains an explicit manual step.

## Native Windows verification

Native Windows verification has three separate scopes. Host-side checks compile and verify Windows
artifacts without executing them; native host validation runs the packaged launcher, Setup and Play
on a Windows host with tester-supplied game data; source and package privacy is checked by the
separate release privacy verifier. A passing host-side suite or package verification does not
certify Windows gameplay or the absence of private data.

### Host-side build and static tests

From `launcher/`, cross-target Rust checks compile the test targets without executing them. The
release package target is `x86_64-pc-windows-msvc`; a Linux host needs an MSVC-compatible toolchain
and Windows SDK headers and libraries, for example a prepared `cargo-xwin` cache selected by
`XWIN_CACHE_DIR`:

```bash
cargo check -p launcher-core --all-targets --target x86_64-pc-windows-msvc --offline
cargo check -p xenoblade-launcher --all-targets --target x86_64-pc-windows-msvc --offline
```

The Windows runtime DLL build, shader-harness publish, Python payload build and package assembly
and verification commands are in [BUILD.md](BUILD.md#windows-package). From the repository root,
verify a prepared package and payload on the host without execution:

```bash
PRODUCT_VERSION="$(sed -n 's/^pub const LAUNCHER_PRODUCT_VERSION: &str = "\([0-9][0-9.]*\)";$/\1/p' \
  launcher/crates/launcher-core/src/version.rs)"
export WINDOWS_PACKAGE_ZIP="$TASK_ROOT/package/Xenoblade-Recomp-Launcher-${PRODUCT_VERSION}-windows-x64.zip"
python3 packaging/build_windows_package.py --mode verify --package "$WINDOWS_PACKAGE_ZIP"
python3 packaging/verify_python_payload_windows.py \
  --payload "$TASK_ROOT/python-payload-win-x64-3.13.18.zip"
```

The focused synthetic Windows tests run on the host with temporary fixtures and no Windows host,
VM, Wine, game instance or retail data. From `launcher/`:

```bash
cargo test -p launcher-core --offline --test platform_parity_audit
cargo test -p launcher-core --offline --test platform_windows
cargo test -p launcher-core --offline --test incremental_overlay_migration
cargo test -p launcher-core --offline --test windows_update_invalidation
cargo test -p launcher-core --offline --test windows_xb1_startup
cargo test -p launcher-core --offline --test window_title_profiles
cargo test -p launcher-core --offline --test xbx_lifter_provenance
cargo test -p launcher-core --offline --test windows_xb3_quality
cargo test -p launcher-gui --offline --test windows_package_readiness
```

`platform_parity_audit` and `platform_windows` cover target layouts, host defaults and platform
seams; `incremental_overlay_migration` and `windows_update_invalidation` cover package moves,
legacy cache adoption and update invalidation; `windows_xb1_startup` and `window_title_profiles`
cover per-title launch facts and environment precedence; `windows_xb3_quality` covers XB3 shader
repair readiness and boot-source parity; `xbx_lifter_provenance` covers the XBX lifter correction,
stale import-cache refresh and lift identity reuse; `windows_package_readiness` covers the GUI
readiness and checklist predicates. These tests exercise synthetic fixtures and stub command
runners; they do not execute a Windows binary.

Production boot and overlay patch wiring is checked from the repository root.
`test_boot_patches.sh` applies both XC3 boot patches to the vendored source and runs
`test_windows_boot_source.py`, which checks the Windows CMake helper generates a build-tree copy in
the maintained patch order; `test_windows_nav_source.py` does the same for the XC2 navigation
overlay helper and checks that missing inputs or a missing Python interpreter fail configuration.
Both checks need `cmake` and Python 3 on `PATH`:

```bash
runtime-native/targets/xc3ns2/native/tests/test_boot_patches.sh
PYTHONDONTWRITEBYTECODE=1 python3 -B \
  runtime-native/targets/xc2ns2/native/tests/test_windows_nav_source.py
```

### Native Windows host validation

Actual Windows execution is validated on a Windows x64 host with tester-supplied game data. It
covers launching the packaged `xenoblade-launcher.exe`, Setup with the packaged Python payload,
Zig toolchain, win-x64 harness, runtime DLLs and runtime-native source closure, Play, and the
title-specific rendering and input checks. Host-side Rust tests, cross-compilation and package
verification do not run these paths. Release support status and remaining title-specific
validation are recorded in [KNOWN_LIMITATIONS.md](KNOWN_LIMITATIONS.md).

### Privacy validation

`packaging/build_windows_package.py --mode verify` performs structural, identity and path-pattern
checks and reports warnings and coverage limits; it is not the final release privacy check. The
separate release privacy verification runs against the final distributed artifact and archive, as
described in [BUILD.md](BUILD.md#release-privacy-verification). A package verification pass does
not establish release privacy status.

## Fixtures and negative coverage

Fixtures are synthetic or legally redistributable test data. The suite covers malformed archives,
path traversal, checksum mismatch, missing tools, insufficient disk space, corrupt metadata,
consent refusal, rollback and cancellation. `launcher-core/tests/negative_paths.rs` collects the
cross-cutting negative paths; module tests cover the rest.

Public fixtures do not contain game data, saves, keys, personal paths or other non-public
material. A test that needs such data belongs to an explicit external probe, not the public
suite.
