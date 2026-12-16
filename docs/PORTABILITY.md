# Portability and host assumptions

Linux x86_64 is the supported release host. Native Windows x64 support is in development; the
launcher includes platform-specific path, process, manifest, toolchain and launch-planning code,
but native Windows Setup, packaging and retail gameplay are not yet release-validated. The
Proton/UMU backend runs Windows-target code on Linux and is separate from the native Windows port.

## Runtime requirements

- Linux x86_64 with X11 or Wayland. Both are used through the desktop stack; neither is claimed to
  have identical verified behaviour.
- A Vulkan-capable GPU and driver. The graphics test suite additionally needs the Khronos
  validation layer.
- The packaged launcher's verified managed Python payload (portable CPython 3.13.18, GLIBC 2.17
  requirement, within the 2.35 baseline) for Setup; a source build or a host without the payload
  needs a native Linux Python 3.10 through 3.14, or a verified native interpreter in an upstream
  Linux payload. A native Linux ELF Zig is required for the Proton (Windows-target) link. The
  launcher rejects a PE `python.exe` or `zig.exe` rather than running it under Proton.
- Roughly 2 GiB free on the data and cache filesystems for Setup.
- A distribution whose GLIBC provides the symbols the release binary imports. The official AppImage
  is built against the configured `XC2_RELEASE_GLIBC` ceiling (2.35 by default); a host-toolchain
  build can import a newer GLIBC and is not the release floor. The bundled .NET shader harness
  imports up to GLIBC 2.27 and libstdc++ symbols up to GLIBCXX 3.4.22 and CXXABI 1.3.7, within the
  default baseline. The bundled managed Python payload's ELF files require GLIBC 2.17 or older,
  well within the default baseline. Setup-built title executables run on the player's host and
  need that host's compiler and media libraries, so they are not part of the image's floor.

## The portability seams

Host-specific behaviour is concentrated in named modules rather than spread through game logic:

- XDG and home resolution live in the Proton manager roots and the setup orchestrator. An explicit
  configuration value wins, then `XDG_*`, then `$HOME`. A caller must be able to supply an
  absolute root; a future port should route all call sites through one resolver.
- Steam paths, managed Proton roots and compatibility-tool directories are confined to
  `backend/proton.rs`, `backend/selection.rs` and `proton_manager/external.rs`.
- Linux-only reads in diagnostics and the Setup doctor (os-release, kernel release, DRM sysfs,
  cgroup memory, `/proc/meminfo`, `statvfs`) have a non-Linux fallback that reports "not detected"
  or `None` instead of reading a foreign file or inventing a value.
- Process-group creation and `kill(-pid)` are Unix-specific. `platform/process.rs` provides a
  Windows process-tree implementation using Job Objects and direct process creation. Existing
  backend call sites must use the appropriate host implementation.
- The UMU/Proton shells (`#!/bin/sh`) and the native build's `bash` invocation are Linux runtime
  concepts. A different host needs a different runner or build tool, not a patched shebang.
- The Linux managed Python environment and shader harness are validated as ELF artifacts. The
  Windows platform code validates native PE artifacts and Windows-specific manifests; the
  complete Windows provisioning path still needs integration.

## Rules for changes

1. Keep the Linux branch byte-for-byte behaviour when adding a `cfg` gate. On non-Linux, return an
   empty value, `None` or an explicit unsupported error; report the actual status instead of
   assuming a syscall succeeded.
2. Do not add speculative non-Linux branches to working Linux code unless they can be compiled and
   tested. Record a real seam instead.
3. Do not advertise Windows or macOS support, or claim equivalent X11 and Wayland verification,
   without evidence.
4. A new host implements `ExecutionBackend` and keeps host paths inside these seams. It does not
   add game code to `launcher-core` or process construction to `launcher-gui`.

A successful Windows launcher build or launch-plan test does not establish that the full
Windows Setup and Play path works. Validate the packaged runtime and real Setup on Windows
before advertising support.
