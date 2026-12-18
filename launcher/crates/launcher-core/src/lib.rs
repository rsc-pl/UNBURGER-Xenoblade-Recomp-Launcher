// SPDX-License-Identifier: GPL-3.0-or-later
//! Core types for the Xenoblade launcher.
//!
//! The crate draws the boundary the architecture requires: the GUI never constructs a game process,
//! never chooses a compiler target and never decides where build output lives. It asks the
//! execution layer for a plan, the storage layer for paths and the setup layer for steps.
//!
//! - [`backend`]: game execution through the Proton/UMU/Wine and native ELF backends.
//! - [`runtime`]: compile target and installed-runtime description.
//! - [`storage`]: shared game data versus backend/target-specific artifacts.
//! - [`config`]: shared runtime configuration versus platform settings.
//! - [`mods`], [`voice`]: shared, runtime-neutral player content.
//! - [`setup`]: setup-engine contract; build artifacts stay platform-specific.
//! - [`updates`]: installed-payload boundary and the managed launcher-release channel.
//! - [`diagnostics`]: log locations, split the same way as the rest.
//! - [`app_service`]: the only layer allowed to spawn and own the game process.
//!
//! The execution backends are planners: they resolve a [`backend::LaunchPlan`] and must not
//! spawn. Process creation is confined to [`app_service`]. The update and Proton manager
//! services own their network downloads.

pub mod app_service;
pub mod backend;
pub mod character_prefs;
pub mod config;
pub mod diagnostics;
pub mod game;
pub mod locale;
pub mod mods;
pub mod platform;
pub mod proton_manager;
pub mod runtime;
pub mod sched;
pub mod setup;
pub mod shell;
pub mod storage;
pub mod texture_packs;
pub mod toolchain;
pub mod updates;
pub mod upscaler;
pub mod version;
pub mod voice;
pub mod xcx_character;
