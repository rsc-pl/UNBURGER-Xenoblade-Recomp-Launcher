# Provenance and licences

The XC3 native boot, fixes and audio adapters are copied unchanged from
[`leitoga/XC3-PC-PORT`](https://github.com/leitoga/XC3-PC-PORT) v1.0.3, commit
`e25c12c1c7f0fbf98f9b8224419447e228e2e3a0`.

| File | Role |
|---|---|
| `src/xc3_boot.cpp` | XC3 boot / native entry point |
| `src/xc3_fixes.cpp` | XC3 runtime corrections used by the boot |
| `src/xc2_modules.h` | shared module table |
| `src/x2_audio301.cpp`, `src/x2_opus301.cpp` | XC3 audio adapters |
| `src/xc3ns2/xc3ns2_game.cpp`, `.h` | XC3 game bindings |

The upstream project is GPL-3.0; the full text is in `LICENSE`. The Opus adapter also carries the
MIT notice from `seedds/nxnative` in `LICENSE.nxnative.MIT`.

Only these seven translation units/headers are copied. The upstream repository's launcher,
installer, docs, licenses directory, runtime sources, tools and generated files are not part of
this tree. `build_native_boot.sh` defaults `XC3_UPSTREAM` to this directory and applies the
project's own small patches to generated copies; it never edits this snapshot.
