# Security Model

Scope: the native launcher (`launcher-core`, `launcher-unburger`, `launcher-gui`). The game,
Proton, UMU, Python, Zig and the upstream payload are external programs; the launcher does not
audit them.

The design goal is **least authority**: read files that are already present, write only after
explicit consent, verify every download, and never turn a report or an archive into a code path.

---

## 1. Trust boundaries

| Boundary | Trust |
|---|---|
| Repository source and build scripts | trusted (reviewed) |
| User-selected install root | trusted only after explicit consent |
| Game dump / `.nup` / ExeFS / RomFS | untrusted **data**; the launcher parses it and Setup derives artifacts from it. Its lifted code runs only when the player starts the game. |
| Mod ZIP/folder and voice packs | untrusted input; validated and confined |
| Downloaded GE-Proton / upstream assets | untrusted until checksum-verified |
| Release metadata JSON | untrusted; parsed defensively |
| Existing install contents | untrusted input to readers |
| Logs and manifests included in reports | user data; minimised and consent-gated |

## 2. Network

- `cargo test` performs **no network I/O**. HTTP is behind `HttpTransport`; tests inject fake
  transports that return recorded text or a hard failure.
- Real network access exists only in the Proton manager, the Setup package bootstrap and the
  launcher-release updater. The updater reads the official GitHub Releases API once at startup and
  on an explicit check; a download or a replacement still requires the user's action. A local-file
  or HTTPS index selected with `XC2_LAUNCHER_RELEASE_INDEX` replaces that discovery source.
- Downloads are written to staging, verified, then atomically installed. A failed checksum aborts
  without replacing the active runner, payload or launcher image.
- GE-Proton assets are verified with SHA-512 where the release metadata provides it; the pinned
  Setup package uses SHA-256 plus a size ceiling and safe extraction. A missing checksum is a
  refusal, not a warning.
- Redirects are followed only to HTTPS hosts by the downloader; asset names are validated before
  they become paths.

## 3. Filesystem and path safety

- Archive entry names are validated component-by-component. Absolute paths, `..`, drive prefixes,
  NUL bytes, backslashes on Unix and duplicate/case-colliding names are rejected.
- Mods are installed only below `<install>/mods/<validated-name>/`; the display name cannot escape
  the root even when it contains spaces or Unicode.
- Voice packs are confined to the voice directory; unsafe targets, symlinks and oversized entries
  are refused.
- Setup writes the pinned package only into `<install>/app`, and only when that payload is missing
  or incomplete; a complete payload is used as it is. Setup reads the selected dump and writes the
  derived payload and title artifacts under the install. It never overwrites the source dump,
  saves, mods or voice packs, and a launcher update replaces only the managed launcher image.
- A launcher release replaces only the managed AppImage file after checksum and payload
  verification, keeps the previous image for rollback, and touches no game, save, configuration or
  UNBURGER path. A development or extracted executable is refused an in-place replacement and is
  offered the official release download instead.
- Proton runners install under the managed XDG data root; staging and backup paths are siblings of
  the final directory so renames stay on one filesystem.
- The launcher never uses `sudo`, never modifies system directories, and never requires root.
- File writes create parent directories deliberately and preserve unknown keys/comments in config
  files they edit.

## 4. Process execution

- `launcher-gui` contains no process construction. Building a `std::process::Command` or spawning
  a game from GUI code is a test failure (`tests/no_process.rs`).
- `launcher-core` builds launch plans as **data** (program, argv, cwd, environment, removals) and
  uses explicit argv, not a shell string. There is no shell interpolation of paths or user text.
- The plan removes known AppImage leakage (`APPDIR`, `ARGV0`, `OWD`, `APPIMAGE`) and passes only
  the variables the backend contract names. Secrets are not inherited by default.
- Setup and launcher-release workers are owned by core services; the GUI only requests them.
- A Windows `python.exe`/`zig.exe` is reported as unusable rather than executed under Proton.
  A bundled managed Python payload is used only after its pinned manifest, file hashes,
  architecture, ABI, GLIBC baseline, licences and imports verify; it runs in place with no
  network access.
- A Windows `spirv_harness.exe` is never spawned directly on Linux. The effective harness must
  be an ELF; the only fallback is a player-selected managed-Proton wrapper
  (`umu-run <exe> "$@"`). Likewise `xc2_boot.exe` runs headless only through
  `XC2_PROTON_RUNNER`. `launcher-gui` still constructs no process; it passes paths and the
  explicit consent flag to the core.
- The managed toolchain never runs `sudo`, installs a system package or pipes a script into a
  shell. The Zig plan is a pinned official URL and SHA-256; the shader harness is a project-built
  artifact verified by its published manifest and executable checksum. Extraction verifies the
  archive before unpacking, uses a fresh temporary directory and renames only after the apphost
  hash matches. A conflicting existing install is reported, never overwritten.

## 5. Downloads and archives

- Archive extraction validates every entry before writing, rejects traversal/symlinks where the
  format requires it, and applies size ceilings.
- ZIP and tar writers used for diagnostics create new archives; they do not extract untrusted
  archives.
- A corrupt ZIP/tar is an error that names the archive; it does not leave a partial install.
- Disk-space is checked before large downloads; an insufficient-space refusal reports required and
  available bytes.
- Cancellation keeps a partial download for explicit resume and never marks the install complete.

## 6. Diagnostics and privacy

- Diagnostics collection is **read-only and process-free**. It does not run `lspci`, `vulkaninfo`,
  Proton, Python or a game, and it does not read arbitrary files.
- The report adds no credentials, environment dumps, save contents or game data. Log tails and
  manifests are included verbatim and can contain local paths or names from the install, so review
  an export before sharing it.
- Log tails are capped (200 lines in the UI, 5000 per log in an export). Filtering is in memory;
  the original log is not modified.
- Export includes the report, log tails and raw manifests. `save/` requires explicit
  `include_saves` consent. `romfs`, `exefs`, game dumps and executables are **never** exported.
- An existing destination archive is not overwritten unless `overwrite` is set. The exporter
  refuses to clobber a file outside the install by default.
- There is no telemetry, analytics, crash uploader or automatic report submission. A user shares a
  report only by saving it and sending it themselves.
- Reports may still contain local paths and log text. Review an export before sharing it.

## 7. Input validation summary

| Input | Validation |
|---|---|
| Release metadata | JSON shape, tag/version parse, safe asset names, HTTPS |
| Proton archive | checksum, entry paths, size, disk space, atomic rename |
| Pinned Setup package | SHA-256, safe extraction, `app/`-only write |
| Mod ZIP/folder | traversal, absolute paths, duplicates, size, name |
| Voice JSON/ZIP | schema version, required fields, path/symlink/size |
| Config files | typed parse; unknown keys/comments preserved |
| Log tail | line cap, level/search filter, read-only |
| Export destination | overwrite consent, safe entry names |
| Save inclusion | explicit `include_saves` consent |

## 8. Privileges and packaging

- No `sudo`, setuid helper, system service, kernel module or firewall change is used.
- The package plan installs only launcher-owned files under `/usr`; it never owns `$HOME` or
  `$XDG_*`, and never bundles game data, Proton, Zig or the upstream setup payload. The packaged
  Python is the verified project Python payload, not a developer-specific installation or system Python.
- The release build checks every packaged ELF for the selected GLIBC, GLIBCXX and CXXABI
  ceilings, dependency closure, RPATH and RUNPATH restrictions, and unexpected core or host
  libraries before the image is written and again after extraction.
- The launcher uses Iced with the host graphics stack. It needs no GPU device or extra driver privileges to start; a game run needs a working Vulkan driver.
- A packager should build in a clean chroot without `-C target-cpu=native`.

## 9. Reporting a vulnerability

Do not open a public issue containing a working exploit, a game dump, save data, credentials or a
full diagnostic export. Report privately to the maintainers with:

- affected version and commit;
- the smallest reproduction (paths can be redacted);
- whether the issue requires a malicious archive, a malicious release feed or local write access;
- the expected and observed behaviour.

The maintainers will acknowledge, assess and coordinate disclosure. There is no bug bounty.

## 10. Non-goals

- Protecting a user who intentionally runs an untrusted binary as themselves.
- Sandboxing the game or Proton beyond the environment the launcher constructs.
- Guaranteeing that a third-party Proton build, Python, Zig or upstream payload is vulnerability-free.
- Hiding the install root or log paths from a report the user explicitly exports.
