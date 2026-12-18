# Native lift, compile and link

This page describes how a player's lifted C++ becomes a native Linux executable. It covers the four
title adapters and the shared runtime they link against. Setup owns the process; the scripts are
the executable contract.

## Inputs and outputs

| Input | Source |
|---|---|
| ExeFS modules | the resolved input: `<install>/build/exefs-patched` while an ExeFS code patch is active, otherwise the original `<install>/exefs` |
| Lifted C++ | `<install>/build/lift/<module>/module_<module>.cpp` |
| Shared runtime archives | the managed runtime build directory (`NXRT_GFX_BUILD`, default `$XDG_CACHE_HOME/xenoblade-launcher/runtime-build`) |
| Upstream boot sources | `runtime-native/vendor/xc2/src` (XB2); `runtime-native/vendor/xc3/src` (XB3 by default, override `XC3_UPSTREAM`; XB1; XBX by default, override `XCX_UPSTREAM`) |
| Managed Python | `<install>/work/python-venv/bin/python` by default; each build script accepts its title-specific interpreter override (`XC2_PYTHON`, `XC3_PYTHON`, `XC1_PYTHON`, `XCX_PYTHON`) |

| Output | Meaning |
|---|---|
| `<install>/xc2_boot` / `<install>/xc3_boot` / `<install>/xc1_boot` / `<install>/xcx_boot` | monolithic ELF |
| `<install>/build/native/install-manifest.json` | link identity and ABI record |
| `<install>/build/native/lift/` | per-module static archives |
| `<install>/work/native/` | objects, depfiles, logs and the XC2 shim links |

The lift output is target-independent: it is C++ against the recompiler ABI. Only the object code
is rebuilt for ELF. The Xenoblade 2 build script compiles the lifted C++ and never lifts. The
Xenoblade 1 Definitive Edition, Xenoblade 3 and Xenoblade X Definitive Edition scripts lift a
module inside the same script when its output is missing or its inputs changed, then compile and
link it. No script rewrites `build/exefs-patched`, `mods/`, `save/`, `nxrt.ini`, the shader cache,
`build/lift/` for a module it reused, or the Windows `xc2_boot.exe` / `xc2_rt.dll`.

## Modules and bases

Xenoblade 2, Xenoblade 3 and Xenoblade 1 Definitive Edition lift the seven ExeFS modules
independently. Bases are fixed by the title config, not discovered at run time.

| Module | Base | Loader position | Module index |
|---|---:|---:|---:|
| `rtld` | `0x7700000000` | 0 | 3 |
| `main` | `0x7100000000` | 1 | 0 |
| `subsdk0` | `0x7600000000` | 2 | 2 |
| `subsdk1` | `0x7640000000` | 3 | 4 |
| `subsdk2` | `0x7680000000` | 4 | 5 |
| `subsdk3` | `0x76C0000000` | 5 | 6 |
| `sdk` | `0x7500000000` | 6 | 1 |

Loader position and module index are different: the index is the position in the game config's
module list (`main`, `sdk`, `subsdk0`, `rtld` for Xenoblade X; the seven-module order above for the
other titles), which is what `NX_IMPORT_ID` encodes. Do not derive one from the other. Only
`main`'s base is the console loader's; the other bases reuse the shared layout until a boot trace
confirms them. Lifting is base-relative, so a wrong base affects linking and run-time mapping, not
the lifted text itself.

Xenoblade X Definitive Edition ships four modules: `main`, `sdk`, `subsdk0` and `rtld`, with the
same bases and the same loader positions 1, 3, 2 and 0. Its module indices are `main` 0, `sdk` 1,
`subsdk0` 2 and `rtld` 3. There is no `subsdk1`..`subsdk3` in that ExeFS, and its ingest refuses a
set that mixes it with the Switch 1 modules.

## Build script interface

Every adapter is invoked by Setup as `bash <script>` with the install root in an environment
variable:

```bash
XC2_INSTALL=<install> XC2_EXEFS=<tree> runtime-native/targets/xc2ns2/native/build_native_boot.sh
XC3_INSTALL=<install> XC3_EXEFS=<tree> runtime-native/targets/xc3ns2/native/build_native_boot.sh
XC1_INSTALL=<install> runtime-native/targets/xc1de/native/build_native_boot.sh
XCX_INSTALL=<install> runtime-native/targets/xcxns2/native/build_native_boot.sh
```

`XC2_EXEFS` and `XC3_EXEFS` name the ExeFS tree the lift consumed: the staging copy while a code
patch is active, otherwise the original dump. Setup resolves it from the patch state and passes it
to the script and to `write_native_manifest.py`, so the lift, link and manifest cannot disagree
about which modules they describe.

The XC2 script also accepts `--check-boot-inputs`, `--check-runtime-inputs` and
`--check-codegen-signature`; XC3 accepts those plus `--check-lift-inputs`; XB1 and XBX accept
`--check-boot-inputs` and `--check-codegen-signature`. The checks are read-only freshness verdicts
for the shared runtime archives, boot/adapter objects, lift state or code-generation signature.
Exit codes are `0` fresh/success, `1` stale and `2` missing input or usage error.

All four scripts take the shared compile flags from one definition. The generated-code flags are
`-std=c++20 -O1 -w -fno-exceptions -fno-rtti -fno-stack-protector -fno-strict-aliasing
-ffp-contract=off -fno-math-errno -mcx16`; the executable link adds `-fno-pie -no-pie
-rdynamic -pthread` so the host image can sit low and leave `0x71_0000_0000` free for guest maps.

### Xenoblade 2

The XC2 adapter compiles the unchanged vendored `xc2_boot.cpp` and its overlay/voice sources, the
`xc2ns2` game module, and `boot_compat.cpp` against a small Windows shim. It applies one maintained
patch to a generated copy of `xc2_nav_overlay.cpp` (nav-overlay chrome language); the vendored copy
stays byte-identical. Each boot object has a recorded compile-action identity under
`work/native/obj/boot`: compiler, target, ordered flags, defines, include paths, the object's
`-MMD -MP` dependency closure with file digests, and a per-object identity marker. The build
reuses an object only when that recorded identity, the dependency closure and the marker match
the current inputs; a changed source, header or flag or a missing dependency file marks it stale.
The boot opens ExeFS members with the literal Windows path `exefs\<module>`, so the script creates
one symlink per module under `work/native` and the backend runs the boot with `--exefs exefs` from
that directory. An absolute
POSIX `--exefs` would make the boot look for a single file and exit before the first frame. Each
symlink points at `XC2_EXEFS`, the same tree the lift and the manifest fingerprint read.

The link is:

```text
clang++ -o <install>/xc2_boot -no-pie -rdynamic -pthread -Wl,-Map=build/native/xc2_boot.map \
  <boot objects> -Wl,--start-group <lift archives> -Wl,--end-group <runtime archives> \
  -lm -ldl -lopus -lvpx -lvorbis -ldav1d
```

`--start-group/--end-group` resolves the circular references between lifted modules. Runtime
archives are listed before the system libraries. The link consumes exactly the names in
`RUNTIME_ARCHIVES`; a missing one is a hard error.

### Xenoblade 3

The XC3 adapter is also the lifter: `lift_native.py` reads the patched ExeFS and the installed
site lists, re-lifts a module only when the lifter or its inputs changed, and writes
`build/lift`. The script installs the XB3 site lists and `games/xc3ns2/config.py` beside the
payload, applies the maintained `nxrecomp` corrections, then compiles the boot from a generated
copy of `xc3_boot.cpp` with two maintained patches applied in order:
`xc3_boot-shared-screenshot.diff` then `xc3_boot-binding-engine-mouse.diff` (binding engine and
mouse camera), using the same flags. Each old hunk must match at its declared line; there is no
fuzz or offset search. The applier rejects CRLF input and reports the input, patch and output
SHA-256 hashes.

The XC3 link runs from the install root and takes an absolute `--exefs` path because the XB3
build does not create the literal `exefs\<module>` shims. The path is the resolved input
(`build/exefs-patched` while a code patch is active, otherwise `exefs`), the same tree
`lift_native.py` lifted and the manifest recomputes.

### Xenoblade 1 Definitive Edition

The XB1 adapter also lifts inside its build script: `lift_native.py` reads the staged
`build/exefs-patched`, stages the XB1 site lists and `games/xc1de/config.py` beside the payload,
and re-lifts a module only when the lifter or its inputs changed. The boot is
`runtime-native/targets/xc1de/native/xc1_boot.cpp`, compiled with the shared flags and the
XB2-sdk audio and Opus shims from `vendor/xc3`. The build script writes the native manifest
through its `write_native_manifest.py` wrapper; the launcher re-verifies the per-module lift
records and writes the same document through `setup::xb1`.

### Xenoblade X Definitive Edition

The XBX adapter applies one maintained discovery correction to the installed `nxrecomp` package
before lifting (`patch_nxrecomp.py`, pinned source, patch and result hashes), stages its own site
lists and game config beside the payload, and `lift_native.py` lifts the four modules. The boot is
`runtime-native/targets/xcxns2/native/xcx_boot.cpp`, linked into one monolithic `xcx_boot` from the
lifted archives, the shared runtime and the `vendor/xc3` audio and Opus shims. The build script
writes the native manifest through its `write_native_manifest.py` wrapper; the launcher
re-verifies the per-module lift records and writes the same document through `setup::xcx`.

## Runtime archives and freshness

The shared runtime is built by CMake from `runtime-native/CMakeLists.txt`. Setup links one managed
tree shared by every title adapter: `NXRT_GFX_BUILD` when set, otherwise
`$XDG_CACHE_HOME/xenoblade-launcher/runtime-build` (or `$HOME/.cache/...`). The boot script prepares
that tree before compiling anything: it configures the CMake project with the pinned dependencies
when the tree is absent or does not match the project, builds the production archives, and verifies
every header and archive the link consumes. A prepared tree is left to Ninja and reused. Before
linking, the script asks Ninja which objects each archive consumes and which compiler prerequisites
produced them. An object older than a recorded prerequisite, or an archive older than one of its
objects, is stale and is rebuilt in place; the link is refused if the rebuild does not refresh the
archives.

The named input set is also fingerprinted so an added, removed or renamed runtime source invalidates
the archives. The script digests every archive before the link and re-checks the digests after the
link and after the manifest write. A concurrent replacement therefore fails the stage instead of
producing a manifest that describes libraries the executable does not contain. A single advisory
lock serialises the check/link/manifest section across installs.

## Manifest and evidence

All four title build scripts invoke their own thin `write_native_manifest.py` wrapper around the
canonical `runtime-native/targets/shared/native_manifest_lib.py` writer. The writer recomputes the
lift fingerprints from the resolved ExeFS input and the title's lift records (the shared lift
entry or per-module records) and refuses to write when they do not match. The launcher passes the
same tree through `XC2_EXEFS`/`XC3_EXEFS`, so a staging copy left by an earlier install is never
hashed while the patch state says Original. It then writes
`<install>/build/native/install-manifest.json` with the link identity, the native ABI signature
(`NXRECOMP_ABI_VERSION` plus the `nxrecomp` headers), the stub hash, the runtime closure, the
compiler identity and the ELF artifact identity. The Rust writers in `launcher-core::setup`
(`native_build`, `xb1`, `xb3` and `xcx`) compute and write the same native ELF document, and the
launcher re-verifies the lift before publishing it.

The shared legacy `build/install-manifest.json` remains the upstream/Proton lift and link record;
native Linux writes `build/native/install-manifest.json` and native Windows writes
`build/native-windows/install-manifest.json`. The Linux ELF manifest writer does not read a PE export table or write a `runtime_dlls` key. Link reuse compares the recorded artifact and the current source,
closure, compiler and lift identities; a mismatch reruns the link instead of trusting status
files. A Windows link never satisfies the native capability check, and a native link never
overwrites the Windows manifest.

A successful link is not a boot claim. Readiness additionally requires the ELF, the manifest `link`
and a workflow with no missing mandatory artifact.

## Current verification limits

The build scripts are exercised with controlled lifts and synthetic fixtures; a full native compile
and windowed boot on a retail dump remains the final verification. The graphics suite requires the
Vulkan validation layer and must run serially. See [`TESTING.md`](TESTING.md).
