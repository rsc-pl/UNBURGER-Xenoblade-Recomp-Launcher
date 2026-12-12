// SPDX-License-Identifier: GPL-3.0-or-later
//! The launcher product version.
//!
//! The product version is `UPSTREAM_MAJOR.UPSTREAM_MINOR.UPSTREAM_PATCH.LAUNCHER_REVISION`.
//! Increment the fourth component after a substantial change, fix or milestone, not for every
//! minor edit. Reset it to `1` when the upstream pin moves. About, diagnostics, the launcher
//! update comparison, packaging and release manifests derive from this constant. Cargo package
//! versions remain independent SemVer, as do the upstream, game, UNBURGER, harness and dependency
//! versions.

/// Current launcher product version.
pub const LAUNCHER_PRODUCT_VERSION: &str = "0.4.0.1";
