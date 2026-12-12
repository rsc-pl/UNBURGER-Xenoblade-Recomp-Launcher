# Vendored setup engine (exact-compatibility fixture)

`setup/xc2_setup.py` is the unmodified upstream `tools/setup/xc2_setup.py` from
`weile10000/xc2-ns2-recomp` v0.3.6, commit
`8f73e6044b2832d6418ec7a3a1552434c9d80c08`. SHA-256:
`4996010a062395c9ec16a8b6e580d38ded086a45b36304fbcf58201411c9a9d1`.

The launcher applies three embedded unified diffs to a copy of this file
(`launcher-core/src/setup/native_link.rs`). The constant `BASE_SHA256` in that file is this
hash, so the unit and integration tests that exercise `prepare_adapter` run against the exact
upstream baseline rather than a mock.

This fixture is test data only. Production packages receive the engine from the user's own
upstream-derived game payload, and the launcher verifies the base hash before patching it.

The v0.4.0 engine is not duplicated here. The rebased adapter reads it from the installed package,
and `launcher-core/tests/upstream_package.rs` prepares the v0.4.0 stack from the real release
archive, so the tested bytes are always the engine the player has. This file remains the exact
v0.3.6 base of the retained adapter.

The file is GPL-3.0 like the rest of the upstream project; `vendor/xc2/LICENSE` is the full text.
