// SPDX-License-Identifier: GPL-3.0-or-later
//! Application-service boundary.
//!
//! This is the dedicated layer for spawning and owning the **game** process. The execution
//! backend (`crate::backend`) stays a *planner*: it resolves a [`LaunchPlan`] and must not spawn.
//! The service takes that plan, starts the process, streams its output and publishes immutable
//! snapshots for the view layer.
//!
//! The Iced shell (`launcher-gui`) contains no `std::process` construction. It asks a service
//! session to start/stop and polls the snapshot, like [`crate::setup::SetupSession`] and
//! [`crate::proton_manager::ProtonInstallSession`]. `launcher-gui/tests/no_process.rs` enforces
//! the GUI side; the spawn lives here, in `launcher-core`.

pub mod play;
pub mod restart;

pub use play::{PlayRunState, PlaySession, PlaySessionConfig, PlaySnapshot, PlayStartError};
pub use restart::{
    RestartBlockers, RestartConsent, RestartError, RestartLaunch, RestartManager, RestartOutcome,
};
