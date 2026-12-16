# Testing

The project has four test layers: the hermetic Rust workspace, the native runtime CTest suite, the
shader-harness tests, and external integration against pinned release assets. A required Rust gate
does not pass when its input is missing: an external probe is ignored by default and fails when
selected without its input, and the acceptance runner enforces a minimum executed-case count. The
native C++ framework prints executed, failed and skipped cases separately. A CTest entry is one
group, and its exit code is success when no case failed, so an all-skipped group still exits 0; use
the printed case counts, not the group total, to tell a skipped case from a passed one.

`scripts/run-acceptance.sh` is the canonical runner for the Rust layers, the mandatory external
Cargo targets and the isolated runtime-preparation check
(`runtime-native/tests/native_runtime_prepare.sh`). It does not run CTest, the full native graphics
suite, the shader-harness build or the AppImage build; run those separately as described below.
`scripts/verify-public.sh` is the shorter Rust-only gate.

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
recorded in `scripts/test-fixtures.lock.json`. Acquire them into an isolated directory outside the
source tree. The examples use `TASK_ROOT` for that directory; create it first:

```bash
export TASK_ROOT="${TASK_ROOT:-$HOME/xc2-builds}"
mkdir -p "$TASK_ROOT"
```

```bash
scripts/prepare-test-fixtures.sh
# or choose the directory and a subset:
scripts/prepare-test-fixtures.sh --dest "$TASK_ROOT/xc2-fixtures" upstream-package unburger-switch2
```

The canonical runner enables the external Cargo features, supplies the fixtures, and fails when a
required target is missing. It also rejects a feature-disabled zero-case binary instead of
reporting it as a pass:

```bash
XC2_TEST_FIXTURES="$TASK_ROOT/xc2-fixtures" scripts/run-acceptance.sh
```

The runner also needs an explicit managed install for the orchestration probe and explicit harness
archives when those targets are included:

```bash
export XC2_ORCHESTRATION_INSTALL="$TASK_ROOT/upstream-install"  # has work/python-venv/bin/python
export XC2_HARNESS_ARCHIVE="$TASK_ROOT/spirv-harness-linux-x64-0.3.6-p18.tar.xz"
export XC2_TEST_HARNESS="$TASK_ROOT/harness/dist/spirv_harness"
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

These read a game dump owned by the tester and are never part of the default run. They write only
inside the isolated test install root and never touch an existing installation:

```bash
XB3_LIVE_INSTALL="$TASK_ROOT/install" \
XB3_LIVE_ZIP="$TASK_ROOT/Xenoblade-3-Unburger-Switch2-0.5.0.zip" \
XB3_LIVE_PAYLOAD="$TASK_ROOT/payload" \
cargo test -p launcher-unburger --offline --test xb3_live -- --ignored

XC2_SHADER_VARIANT_INSTALL="$TASK_ROOT/install" \
XC2_SHADER_VARIANT_OUT="$TASK_ROOT/output" \
cargo test -p launcher-core --offline shader_census::tests::inventories_real_control_variants_when_provided -- --ignored
```

Every probe writes only under its own output directory. It never modifies the input archive or the
source tree.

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

`tests/lift` is configured only when `../recomp` and `../tools/.venv` exist (or
`NXRT_RECOMP_INCLUDE` points at the recompiler headers); without them CTest omits the `lift_*`
entries. The `gfx` group's `table_matches_the_reference_header` cross-checks the NVN entry table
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
refused by the manifest. The bundle is produced by `shader-harness/build.sh` from the current
source; there is no separate accepted artifact and no historical archive hash to compare. See
[`BUILD.md`](BUILD.md) for the manifest fields and the cache identity.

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

## Fixtures and negative coverage

Fixtures are synthetic or legally redistributable test data. The suite covers malformed archives,
path traversal, checksum mismatch, missing tools, insufficient disk space, corrupt metadata,
consent refusal, rollback and cancellation. `launcher-core/tests/negative_paths.rs` collects the
cross-cutting negative paths; module tests cover the rest.

Never add a fixture that contains game data, saves, keys, personal paths or other non-public
material. A fixture that needs such data belongs to an explicit external probe, not the public
suite.
