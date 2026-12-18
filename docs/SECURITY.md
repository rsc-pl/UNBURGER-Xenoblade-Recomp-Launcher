# Security Model

Scope: the native launcher (`launcher-core`, `launcher-unburger`, `launcher-gui`). The game,
Proton, UMU, Python, Zig, the packaged Windows toolchain and the upstream payload are external
programs; the launcher does not audit them.

The design goal is **least authority**: read files that are already present, write only after an
explicit user action, validate downloads and archives under each component's contract, and never
turn a report or an archive into a code path.

---

## 1. Trust boundaries

| Boundary | Trust |
|---|---|
| Repository source and build scripts | trusted |
| User-selected install root | trusted only after explicit user selection |
| Game dump / `.nup` / ExeFS / RomFS | untrusted **data**; the launcher parses it and Setup derives artifacts from it. Its lifted code runs only when the player starts the game. |
| Mod ZIP/folder and voice packs | untrusted input; validated and confined |
| Downloaded Proton, Setup, UNBURGER, upscaler and launcher-release assets | untrusted until the component checks pass |
| Release metadata JSON | untrusted; parsed defensively |
| Existing install contents | untrusted input to readers |
| Logs and manifests included in reports | user data; minimised and consent-gated |

## 2. Network

- `cargo test` performs **no network I/O**. HTTP is behind `HttpTransport` in `launcher-core` and
  `HttpClient` in `launcher-unburger`; tests inject fake transports that return recorded text or a
  hard failure.
- Network access is used by these components:
  - **Proton manager:** reads the GE-Proton release catalog and downloads the selected archive and
    matching `.sha512sum` asset. The archive is verified with SHA-512 before installation or
    activation, and a release without a matching checksum asset is not offered. Catalog checks are
    read-only; the install session requires explicit consent, switching to a runner requires
    separate explicit consent, and a running game blocks every mutation.
  - **Setup package bootstrap:** downloads the pinned upstream package
    (`XC2-package-dist-0.4.0.zip`) and `SHA256SUMS.txt` from the official release, verifies the
    package against the pinned SHA-256, bounds ZIP entries and uncompressed size, and extracts
    only into staging before a transactional switch. A local archive can be supplied instead. A
    verified current payload is reused; normal Linux Setup migrates a missing, incomplete,
    supported older or unknown payload.
  - **Launcher release updater:** reads the official GitHub Releases API at startup and on an
    explicit check; downloading or replacing requires user action. It requires an advertised
    SHA-256 digest, verifies the downloaded image against it and verifies the AppImage structure,
    and replaces only a managed Linux AppImage. `XC2_LAUNCHER_RELEASE_INDEX` replaces discovery
    with a local JSON file or an HTTPS index.
  - **UNBURGER provider:** reads the per-title official GitHub release lists and downloads the
    selected translation archive from an official release URL, or the standalone voice-subtitle
    JSON from the project repository. When the release metadata publishes an asset size or SHA-256
    digest, the download is checked against both; every accepted archive is also inspected for
    Switch 2 structure and IPS Build ID compatibility and inspected again from disk before
    installation. Installs and updates require explicit consent and are blocked while a game is
    running. The standalone voice-subtitle download is a separate user action and its JSON is
    validated before installation.
  - **Upscaler downloads:** DLSS, FSR and NGX files come from pinned vendor URLs with fixed size
    and SHA-256 values. Each asset is checked before installation, a download requires explicit
    consent and is blocked while the game is running, and cancellation removes the partial file.
- **Managed Setup environments:** when no verified bundled or upstream Python payload is available
  on Linux, the managed venv runs pip against PyPI for the pinned binary wheels, and a source
  checkout graphics configure can fetch pinned CMake dependency archives on first use. These are
  external tools invoked by Setup; they are separate from the launcher's own download paths.
- Downloads are written to staging, verified, then atomically installed where the component owns
  the destination. A failed checksum aborts without replacing the active runner, payload, upscaler
  file or launcher image.
- Fixed endpoints are HTTPS constants. The launcher-release index validates HTTPS asset and page
  URLs, the Xenoblade 2 UNBURGER provider requires its official GitHub release URL prefix, and
  upscaler URLs are pinned HTTPS constants. The other UNBURGER providers and Proton release
  selection use the download URL returned by their GitHub API response without a separate host or
  scheme check. Redirect handling is delegated to the HTTP client's default policy; the transport
  does not restrict redirects to HTTPS.
- Local path names are checked by the component that owns them: launcher-release asset names must
  be plain relative filenames, Proton versions become guarded directory names, and archive
  extraction rejects unsafe member paths before writing. UNBURGER and Proton release downloads use
  the asset filename returned by GitHub under the component's download directory.

## 3. Filesystem and path safety

- Archive entry names are validated component-by-component. Absolute paths, `..`, drive prefixes,
  NUL bytes, backslashes on Unix, duplicate or case-colliding names, and links that escape or dangle
  are rejected according to the archive format.
- Mods are installed only below `<install>/mods/<validated-name>/`; the display name cannot escape
  the root even when it contains spaces or Unicode.
- Voice packs are confined to the voice directory; unsafe targets, symlinks and oversized entries
  are refused.
- Setup reads the selected dump and writes the derived payload and title artifacts under the
  install. The package bootstrap writes only `<install>/app` and `work/updates/` staging, replaces
  a missing, incomplete, supported older or unknown payload through a validated staged switch, and
  reuses a verified current payload. Setup does not overwrite the source dump or saves. Mod,
  voice-subtitle and translation (UNBURGER) installations are separate actions that write only
  their validated destination under `mods/`, `voice_subtitles/` or the staged patch tree
  (`build/exefs-patched`); they do not modify the source dump or saves. Texture-pack settings write
  only `_order.json` under the configured texture folder.
- A launcher release changes only the managed AppImage and its own state, download and backup files
  under the launcher release state root after checksum and payload verification, keeps the previous
  image for rollback, and touches no game, save, configuration or UNBURGER path. A development,
  extracted or Windows executable is not replaced in place and is offered the official release
  entry instead; a Windows portable package is replaced from the official release archive.
- Proton runners install under the managed XDG data root; staging and backup paths are siblings of
  the final directory so renames stay on one filesystem. Native Windows Setup reads its portable
  package without modifying it and writes only the managed payload, tools, artifacts and state
  under the chosen install root.
- The launcher never uses `sudo`, never modifies system directories, and never requires root.
- File writes create parent directories deliberately and preserve unknown keys/comments in config
  files they edit.

## 4. Process execution

- `launcher-gui` contains no process construction. Building a `std::process::Command` or spawning
  a game from GUI code is a test failure (`tests/no_process.rs`).
- `launcher-core` builds launch plans as **data** (program, argv, cwd, environment, removals) and
  uses explicit argv, not a shell string. There is no shell interpolation of paths or user text.
- Child processes inherit the launcher's environment. The launch plan removes the platform
  incompatible variables in `env_remove`, filters Proton, Wine, UMU and `STEAM_COMPAT_*`
  assignments from native plans, and applies the selected runtime settings and explicit overrides.
  The native Windows plan also removes inherited `LD_LIBRARY_PATH` and `LD_PRELOAD`. The launcher
  does not clear the environment or perform general secret filtering.
- Setup and launcher-release workers are owned by core services; the GUI only requests them.
- On Linux, a Windows `python.exe` or `zig.exe` is reported as unusable rather than executed
  through Proton. A bundled managed Python payload is used only after its pinned manifest, file
  hashes, architecture, ABI, GLIBC baseline, licences and imports verify; it runs in place with no
  network access.
- On native Windows, Setup verifies the portable package's `manifest.json`, the managed CPython
  archive size and SHA-256, the payload manifest and tree digest, the pinned Zig archive size and
  SHA-256, the harness manifest and the per-title runtime DLL identity before running the packaged
  `python.exe`, `zig.exe` and win-x64 harness directly on the Windows host.
- A Windows `spirv_harness.exe` is never spawned directly on Linux. The effective Linux harness
  must be an ELF; the only fallback is a player-selected managed-Proton wrapper
  (`umu-run <exe> "$@"`). Likewise `xc2_boot.exe` runs headless only through
  `XC2_PROTON_RUNNER`. `launcher-gui` still constructs no process; it passes paths and the explicit
  install-root selection to the core.
- The Linux managed toolchain never runs `sudo`, installs a system package or pipes a script into a
  shell. The Zig plan names a pinned official URL and SHA-256. A shader-harness archive is checked
  against a sibling SHA-256 when present, extracted into a fresh temporary directory, verified
  against its generated manifest, and renamed only after verification. A conflicting existing
  install is reported, never overwritten.

## 5. Downloads and archives

- Archive extraction validates every entry before writing, rejects traversal and unsafe links
  where the format requires it, and applies size ceilings.
- ZIP and tar writers used for diagnostics create new archives; they do not extract untrusted
  archives.
- A corrupt ZIP or tar is an error that names the archive; staged extraction does not leave a
  partial install in place.
- Disk-space checks run before Proton runner downloads and launcher-release updates and report
  required and available bytes on refusal. Linux Setup's doctor requires roughly 2 GiB free on the
  data and cache filesystems before Setup starts.
- Cancellation behavior depends on the component: Proton, package bootstrap and launcher-release
  downloads keep a partial file for explicit resume; upscaler and standalone voice-subtitle
  downloads discard their temporary download; UNBURGER checks cancellation at stage checkpoints.
  No cancellation marks an install complete.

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

## 7. Input validation summary

| Input | Validation |
|---|---|
| Release metadata | JSON shape and tag/version parse; launcher-release index also validates safe asset names and HTTPS |
| Proton archive | SHA-512 checksum, entry paths and link checks, size, disk space, atomic rename |
| Pinned Setup package | pinned SHA-256, ZIP entry and size limits, safe extraction, payload identity, `app/`-only write |
| UNBURGER archive | official repository metadata; asset size and digest when published; archive limits; Switch 2 structure; IPS Build ID; re-inspection from disk before install |
| Upscaler assets | pinned URL, fixed size and SHA-256, archive extraction bounds |
| Launcher release | stable numeric tag, compatible asset name, advertised SHA-256, downloaded image hash and structure |
| Mod ZIP/folder | traversal, absolute paths, duplicates, size, name |
| Voice JSON/ZIP | schema version, required fields, path/symlink/size |
| Config files | typed parse; unknown keys/comments preserved |
| Log tail | line cap, level/search filter, read-only |
| Export destination | overwrite consent, safe entry names |
| Save inclusion | explicit `include_saves` consent |

## 8. Privileges and packaging

- No `sudo`, setuid helper, system service, kernel module or firewall change is used.
- The Linux AppImage contains the launcher, a desktop entry, an icon, the shader harness with its
  generated manifest, the verified managed Linux Python payload and the `runtime-native` source
  closure that Setup needs. It does not bundle game data, Proton, UMU, Zig or the upstream setup
  payload.
- The Windows portable package contains the launcher, its package manifest, the `runtime-native`
  source closure, prebuilt per-title runtime DLL, import library and map sets, the win-x64 shader
  harness, the verified managed Windows Python payload, the pinned Zig toolchain and the licence
  notices. It does not bundle game data or the upstream setup service payload.
- The packaged Python payload on each host is the verified project payload, not a developer-specific
  installation or system Python.
- The Linux release build checks every packaged ELF for the selected GLIBC, GLIBCXX and CXXABI
  ceilings, dependency closure, RPATH and RUNPATH restrictions, and unexpected core or host
  libraries before the image is written and again after extraction. The Windows package verifier
  checks manifest identities, PE32+ x86-64 and CRT rules for the launcher and runtime DLLs, nested
  payload, toolchain and harness identities, the runtime source closure and archive path rules.
- The launcher uses Iced with the host graphics stack. It needs no GPU device or extra driver
  privileges to start; a game run needs a working Vulkan driver.
- A Linux packager should build in a clean chroot without `-C target-cpu=native`.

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
