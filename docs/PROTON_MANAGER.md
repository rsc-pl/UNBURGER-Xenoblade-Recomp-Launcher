# Proton manager

`launcher-core/src/proton_manager` manages an owned GE-Proton runner so the launcher does not need
an externally installed Proton. It is optional: the native Linux backend never uses it, the native
Windows backend does not use Proton, UMU or a Wine prefix, and a compatible external runner can
still be selected explicitly.

Official source: <https://github.com/GloriousEggroll/proton-ge-custom>.

## Module map

| File | Responsibility |
|---|---|
| `mod.rs` | XDG roots, update policy, consent, errors |
| `release.rs` | release parsing, stable selection, architecture asset selection, SHA-512 |
| `http.rs` | `HttpTransport` trait, streaming `ureq` client, progress, cancel, resume |
| `archive.rs` | gzip+tar extraction, path and link validation, payload validation, disk space |
| `manager.rs` | staging, atomic install/update/remove, manifest, active/previous, rollback |
| `session.rs` | `ProtonInstallSession`: worker thread, snapshot, consent, cancel |
| `external.rs` | read-only discovery of external Proton builds |

## Release and asset selection

A release is usable only when it is neither draft nor prerelease, has at least one `.tar.gz`
archive for the host architecture and publishes the matching `.sha512sum`. A missing or ambiguous
pair is a visible error, never a guess.

`select_asset_for` behaviour:

1. Exactly one archive whose suffix matches the host architecture (`-x86_64` on x86_64) wins.
2. Otherwise, exactly one legacy archive without an architecture suffix is used as fallback.
3. Two or more archives with the same architecture are ambiguous and are rejected.
4. A release that publishes only another architecture is `UnsupportedArch`.

The downloader recognises both architectures so a future ARM build does not need a selector
rewrite, but the launcher itself targets x86_64 hosts only.

Version ordering is numeric (`GE-Proton10-1` > `GE-Proton9-25` > `GE-Proton9-9`), not lexical.
`ReleaseCatalog::latest_stable()` returns the newest usable stable release, and `versions()` returns
the newest-first list for the GUI. The release note body is shown read-only.

## Download and install sequence

`install_release` performs these steps in order:

1. Select the release asset and verify the release is stable and the version is a safe folder name.
2. Check free space in the managed root: `3 × archive_size + 64 MiB` (archive, extraction and
   reserve). Failure aborts before any network request or file is created.
3. Ensure the managed directory layout exists.
4. Fetch the matching `.sha512sum` and require a 128-hex SHA-512 line.
5. If the complete archive already exists in the download cache, rehash it; when it matches the
   published SHA-512, reuse it without downloading it again.
6. Otherwise download to `<cache>/xenoblade-launcher/proton/downloads/<asset>.part`, resuming an
   existing partial file with `Range: bytes=<offset>-`. A server that ignores `Range` (HTTP 200)
   restarts the file instead of appending a duplicate. Progress is
   `DownloadProgress { downloaded, total, resumed }`; the callback returns `Continue` or `Cancel`,
   and cancellation keeps the partial file and returns `Cancelled`.
7. Verify the SHA-512 of the completed `.part`. On mismatch, delete the partial file and return
   `ChecksumMismatch { expected, actual }`; the manifest and every installed runner stay untouched.
8. Move the verified archive into the download cache, extract it through staging and commit the
   runner.

## Staging and atomic install

Extraction supports regular files, directories, GNU long names, PAX `path` and link records and
validated internal links. Absolute or escaping paths, unsupported entry types and unsafe links are
rejected. Before installation, the extracted tree is checked for dangling or out-of-root symlink
targets. The payload root must contain `proton` and a non-empty `version`; `proton` is made
executable. The validated payload is renamed to `runners/<version>`. When the same version is
replaced, the old
directory is moved aside first and restored if the rename or manifest write fails. The manifest is
written to a temporary file in the same directory and renamed. Removal stages the directory to
`.trash-*` and restores it if the manifest write fails.

Managed layout:

```text
$XDG_DATA_HOME/xenoblade-launcher/proton/     # or $XC2_PROTON_ROOT
  manifest.json
  runners/GE-Proton9-25/{proton,version,files/...}
  .staging/<version>-<pid>-<n>/
$XDG_CACHE_HOME/xenoblade-launcher/proton/downloads/<asset>.part
$XDG_STATE_HOME/xenoblade-launcher/log/proton.log
```

A manifest entry records the GE-Proton tag, safe folder name, official URL, verified SHA-512,
RFC 3339 install time, source, actual archive size, asset name and optional release notes.
`active` and `previous` are manifest fields; `previous` is the rollback target.

## Update policy and consent

| Mode | Behaviour |
|---|---|
| `Manual` | no automatic decision; the user selects a version |
| `Notify` (default) | report a newer stable version; never install or switch |
| `Automatic` | may install a newer version into a new directory while idle; activation stays separate |

`update_decision(mode, active, available, game_running)` returns `UpToDate`, `Notify`,
`BlockedByGame` or `AutoInstall`. Switching always needs `SwitchConsent { granted, game_running }`
and records `previous`, so rollback can return to the prior version. Active versions cannot be
removed; `prune_unused` keeps the active and rollback versions. No install, switch or removal is
allowed while a game is running.

## External Proton (read-only)

`discover_external` scans GE-Proton, Proton-CachyOS and UMU-Proton under `compatibilitytools.d/`
and UMU directories, Steam Proton under every Steam library root, and an explicit custom folder
containing `proton` or a `proton` executable. Each `ExternalProton::use_plan(data_path,
wine_prefix)` returns `PROTONPATH`, `STEAM_COMPAT_DATA_PATH` and `WINEPREFIX` suggestions plus
`read_only: true`. Discovery never writes or launches anything.

## Backend integration

`backend::selection::resolve` is the single selection used by `ProtonBackend::discover`, the
shader/prefill wrappers, Setup and the GUI. Priority:

1. the runner marked `active` in the managed manifest (otherwise the newest managed version);
2. an explicit `runner` command line or explicit `PROTON_DIR`;
3. `umu-run` with an explicit `PROTONPATH`, otherwise UMU's own default;
4. Steam Proton only when the player explicitly selected the Steam backend;
5. a plain `wine` fallback.

Steam Proton is selected only when requested explicitly. A missing managed runner does not
trigger a fallback to Steam Proton. Without `umu-run`, the managed GE-Proton is used directly
through its `proton` script.

The prefix is per install and lives inside it: `WINEPREFIX=<install>/compatdata/pfx` and
`STEAM_COMPAT_DATA_PATH=<install>/compatdata`. An explicit advanced `WINEPREFIX` overrides the
prefix and its parent becomes the compat-data root. Nothing is written to a global Proton or UMU
path. Runners and tools are shared; each game install gets its own prefix. `ProtonBackend::prepare`
creates both directories and copies a legacy `<install>/prefix` once, recording the copy in
`prefix-migration.json`; the save tree is never touched. The first real Proton or UMU run
initialises the Wine registry.

XDG roots: config `$XDG_CONFIG_HOME`, data `$XDG_DATA_HOME`, cache `$XDG_CACHE_HOME`, logs
`$XDG_STATE_HOME/xenoblade-launcher/log`. The game location is a user choice; the disk-space check
runs at the managed root before a download.

## GUI session

`ProtonManagerView::load` reads the manifest and external directories; `ProtonInstallSession` owns
the network worker. The GUI sends `Message::ProtonCheck/ProtonInstall/ProtonCancel` and polls
`Message::ProtonTick` every 200 ms. The production transport is constructed inside the worker, and
the GUI source contains no `std::process` and opens no socket.

The Compatibility page shows the managed root, active/previous versions, SHA-512 prefix, size,
date, source, URL, release-note preview, external runners and the effective selection used by
Play/Setup/prefill, plus a managed GE-Proton download card with progress and one button per stable
release. The managed-runner card reports the update mode, policy decision, available version and
manifest path.

Checking and installing releases require a selected installation, network access (`XC2_OFFLINE`
unset) and no active game or Proton operation. Installation also requires a fetched catalog with
a selected release. Cancel is available during an active operation; cancellation is handled at
the supported checkpoints. Every disabled state names its cause. Switching, rollback and pruning
remain policy-gated APIs; the page does not add buttons for them.

`install_with_consent` refuses without granted consent or while a game is running. The snapshot
exposes running, state, message, releases, selected version, installed runner, manifest and error.
On success the manifest is written atomically and the view refreshes; on cancel the partial
download and the previous manifest and installed tree are unchanged.

## Current limits

- The session and manager tests use an injected transport and a fake archive. A real download,
  extraction and game launch through a managed runner are not part of the automated evidence.
- External discovery classifies the builds it finds. It does not inspect Wine prefixes or validate
  a build beyond `proton`/`version` presence.
- The direct managed-runner fallback without `umu-run` is a plan path; it is not exercised by an
  automated test.
