# Portability and host assumptions

Linux x86_64 is the supported host. A native Windows host is not supported; the Proton/UMU
backend runs Windows-target code on Linux. No Windows installer or native distribution is
implemented. This page records the host assumptions a contributor must keep when changing code so a
future port does not inherit hidden Linux reads.

## Runtime requirements

- Linux x86_64 with X11 or Wayland. Both are used through the desktop stack; neither is claimed to
  have identical verified behaviour.
- A Vulkan-capable GPU and driver. The graphics test suite additionally needs the Khronos
  validation layer.
- A native Linux Python 3 for Setup, and a native Linux ELF Zig for the Proton (Windows-target)
  link. The launcher rejects a PE `python.exe` or `zig.exe` rather than running it under Proton.
- Roughly 2 GiB free on the data and cache filesystems for Setup.
- A distribution whose GLIBC provides the symbols the release binary imports. The official AppImage
  is built against the configured `XC2_RELEASE_GLIBC` ceiling; a host-toolchain build can import a
  newer GLIBC and is not the release floor. Setup-built title executables run on the player's host
  and need that host's compiler and media libraries, so they are not part of the image's floor.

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
- Process-group creation and `kill(-pid)` are `cfg(unix)`; the non-Unix path is an explicit no-op
  or documented error. The launcher never kills by process name.
- The UMU/Proton shells (`#!/bin/sh`) and the native build's `bash` invocation are Linux runtime
  concepts. A different host needs a different runner or build tool, not a patched shebang.
- The managed Python environment and the shader harness are validated as ELF artifacts. A port
  needs a matching native format rather than a relaxed check.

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

The repository has no Windows-specific build gate. A non-Linux build is expected to fail for the
documented backend reasons until a port exists.
