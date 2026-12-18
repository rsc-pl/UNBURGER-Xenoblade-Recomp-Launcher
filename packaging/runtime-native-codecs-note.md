# Runtime-native codec and C++ runtime notices

The native runtime source closure in `share/runtime-native` carries the following licence
obligations for the host media decoders and for C++ exception handling. `THIRD_PARTY_NOTICES.md`
beside this note records the provenance and the complete licence texts.

- dav1d 1.5.1: BSD-2-Clause. The x86inc assembly macros are ISC.
- libvpx 1.16.0: BSD-3-Clause. The x86inc assembly macros are ISC.
- libogg 1.3.5 and libvorbis 1.3.7: BSD-3-Clause.
- libopus 1.5.2: BSD-3-Clause.
- LLVM libc++abi: Apache-2.0 WITH LLVM-exception, where the build uses it for C++ exception
  handling.

The launcher executable and the per-title runtime DLLs link the Microsoft C++ runtime statically.
They do not import `vcruntime*.dll`, `msvcp*.dll`, `msvcr*.dll`, `ucrtbase.dll` or
`api-ms-win-crt-*.dll`. The managed CPython payload contains the Microsoft VC runtime DLLs that the
interpreter loads, and the NumPy wheel bundles its own private `msvcp140` DLL; they remain inside
the payload archive and are covered by the payload's `licenses/VCRUNTIME-NOTICE.txt`.

NVIDIA DLSS, NVIDIA Streamline and Intel XeSS binaries are not part of this package. The launcher
can obtain them only after the user accepts the vendor licence.

The fonts under `runtime-native/assets/fonts` are not part of this package. A package that ships
them adds the SIL Open Font License 1.1 text for Source Han Sans SC and the DejaVu licence.
