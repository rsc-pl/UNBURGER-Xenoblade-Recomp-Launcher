# Native lift, compile and link

This page describes how a player's lifted C++ becomes a native Linux executable. It covers both
title adapters and the shared runtime they link against. Setup owns the process; the scripts are
the executable contract.

## Inputs and outputs

| Input | Source |
|---|---|
| ExeFS modules | `<install>/build/exefs-patched` (IPS applied) or the vanilla dump |
| Lifted C++ | `<install>/build/lift/<module>/module_<module>.cpp` |
| Shared runtime archives | the managed runtime build directory (`NXRT_GFX_BUILD`, default `$XDG_CACHE_HOME/xenoblade-launcher/runtime-build`) |
| Upstream boot sources | `runtime-native/vendor/xc2/src` (XC2), the pinned payload tree (XB3) or `runtime-native/vendor/xc3` (XB1) |
| Managed Python | `<install>/work/python-venv/bin/python` |

| Output | Meaning |
|---|---|
| `<install>/xc2_boot` / `<install>/xc3_boot` / `<install>/xc1_boot` | monolithic ELF |
| `<install>/build/native/install-manifest.json` | link identity and ABI record |
| `<install>/build/native/lift/` | per-module static archives |
| `<install>/work/native/` | objects, depfiles, logs and the XC2 shim links |

The lift output is target-independent: it is C++ against the recompiler ABI. Only the object code
is rebuilt for ELF. The native build never re-lifts, never rewrites `build/lift`,
`build/exefs-patched`, `mods/`, `save/`, `nxrt.ini`, the shader cache or the Windows
`xc2_boot.exe` / `xc2_rt.dll`.

## Modules and bases

The seven ExeFS modules are lifted and linked independently. Bases are fixed by the title config,
not discovered at run time.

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
module list (`main`, `sdk`, `subsdk0`, `rtld`, `subsdk1`, `subsdk2`, `subsdk3`), which is what
`NX_IMPORT_ID` encodes. Do not derive one from the other. Only `main`'s base is the console
loader's; the other bases reuse the shared layout until a boot trace confirms them. Lifting is
base-relative, so a wrong base affects linking and run-time mapping, not the lifted text itself.

## Build script interface

Both adapters are invoked by Setup as `bash <script>` with the install root in an environment
variable:

```bash
XC2_INSTALL=<install> runtime-native/targets/xc2ns2/native/build_native_boot.sh
XC3_INSTALL=<install> runtime-native/targets/xc3ns2/native/build_native_boot.sh
```

The XC2 script also accepts `--check-runtime-inputs`, a read-only freshness verdict for the shared
runtime archives. Exit codes are `0` fresh/success, `1` stale and `2` missing archive or usage
error. The XC3 script exposes the equivalent checks through its lift-state logic.

Both scripts take the shared compile flags from one definition. The generated-code flags are
`-std=c++20 -O1 -w -fno-exceptions -fno-rtti -fno-stack-protector -fno-strict-aliasing
-ffp-contract=off -fno-math-errno -mcx16`; the executable link adds `-fno-pie -no-pie
-rdynamic -pthread` so the host image can sit low and leave `0x71_0000_0000` free for guest maps.

### Xenoblade 2

The XC2 adapter compiles the unchanged vendored `xc2_boot.cpp` and its overlay/voice sources, the
`xc2ns2` game module, and `boot_compat.cpp` against a small Windows shim. It applies one maintained
patch to a generated copy of `xc2_nav_overlay.cpp` (nav-overlay chrome language); the vendored copy
stays byte-identical. The boot opens ExeFS members with the literal Windows path `exefs\<module>`,
so the script creates one symlink per module under `work/native` and the backend runs the boot with
`--exefs exefs` from that directory. An absolute POSIX `--exefs` would make the boot look for a
single file and exit before the first frame.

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
payload, applies the maintained `nxrecomp` corrections, then compiles the boot from a patched copy
of `xc3_boot.cpp` (binding engine and mouse camera) and the same flags. A source that does not
match the patch byte for byte is a hard error; there is no fuzz and no line offset.

The XC3 link runs from the install root and takes an absolute `--exefs build/exefs-patched`
because the XB3 build does not create the literal `exefs\<module>` shims.

## Runtime archives and freshness

The shared runtime is built by CMake from `runtime-native/CMakeLists.txt`. Setup links one managed
tree shared by both title adapters: `NXRT_GFX_BUILD` when set, otherwise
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

`write_native_manifest.py` recomputes lift fingerprints from the patched ExeFS and refuses to write
unless they equal the Windows manifest's `lift` entry. It then writes
`build/native/install-manifest.json` with a string `link`, the native ABI signature
(`NXRECOMP_ABI_VERSION` plus the `nxrecomp` headers), the stub hash and the ELF identity. It never
reads a PE export table and never fabricates a `runtime_dlls` key. The native manifest is separate
from the Windows `build/install-manifest.json`: a Windows link never satisfies the native capability
check, and a native link never overwrites the Windows evidence.

A successful link is not a boot claim. Readiness additionally requires the ELF, the manifest `link`
and a workflow with no missing mandatory artifact.

## Current verification limits

The build scripts are exercised with controlled lifts and synthetic fixtures; a full native compile
and windowed boot on a retail dump remains the final verification. The graphics suite requires the
Vulkan validation layer and must run serially. See [`TESTING.md`](TESTING.md).
