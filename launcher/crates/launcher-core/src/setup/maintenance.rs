// SPDX-License-Identifier: GPL-3.0-or-later
//! Direct maintenance actions derived from a failed readiness check.
//!
//! The Overview and Play pages offer the same decision Setup uses: reuse every artifact that is
//! still valid and run only the step the failure names. The mapping is title-independent; both
//! adapters share it, and a future adapter gets it by using the same check ids.
//!
//! The scopes are:
//!
//! * [`MaintenanceScope::ShaderCache`] discards the translated shader cache and its preparation,
//!   then rebuilds them from the archive; the ExeFS/voice translation, ingest, lift and link
//!   artifacts before it are reused. It is the one destructive scope, and only the shader cache
//!   is discarded.
//! * [`MaintenanceScope::Game`] forces only `link`; the translated shader cache, the lift and
//!   the runtime archives are reused.
//! * [`MaintenanceScope::Resume`] forces nothing; resume revalidates every step and runs exactly
//!   the missing or stale one.
//!
//! The shader rebuild is offered for a cache that cannot be repaired by translating the missing
//! blocks (for example, one written by an older translator or containing a stage-mismatched
//! module). The caller performs the reset only after the player chooses the action.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaintenanceScope {
    ShaderCache,
    Game,
    Resume,
}

impl MaintenanceScope {
    /// The completed step this action asks the orchestrator to re-evaluate even when its cheap
    /// artifact gate passes. `Resume` relies on the normal live revalidation instead.
    pub const fn force_step(self) -> Option<&'static str> {
        match self {
            Self::ShaderCache => Some("shaders"),
            Self::Game => Some("link"),
            Self::Resume => None,
        }
    }

    /// Which action to offer when more than one check fails. A restoration runs first, then a
    /// relink (which also invalidates the preparation the old executable needed), and a shader
    /// rebuild last, so one run fixes the most downstream work instead of two.
    pub const fn priority(self) -> u8 {
        match self {
            Self::Resume => 0,
            Self::Game => 1,
            Self::ShaderCache => 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaintenanceAction {
    pub scope: MaintenanceScope,
    pub label: &'static str,
    /// The failed readiness detail, shown next to the button.
    pub reason: String,
    /// What the action will and will not touch.
    pub detail: &'static str,
}

/// Map a failed readiness check to its direct action. Checks that describe consent, backend
/// capability or game support are not maintenance work and deliberately return `None`.
pub fn for_failure(check_id: &str, reason: &str) -> Option<MaintenanceAction> {
    let (scope, label, detail) = match check_id {
        "prefill" => (
            MaintenanceScope::ShaderCache,
            "Rebuild Shader Cache",
            "Discards the translated shaders and their pipeline preparation, then translates again from the archive. The installed game files, the lift and the executable are reused.",
        ),
        "rebuild" => (
            MaintenanceScope::Game,
            "Rebuild Game",
            "Relinks the game executable from the current lifted code. The shader cache is kept, and only a changed executable is prepared again.",
        ),        "executable" | "manifest" | "lift" => (
            MaintenanceScope::Resume,
            "Resume Setup",
            "Runs only the steps whose artifacts are missing or no longer current; every completed step is reused.",
        ),
        _ => return None,
    };
    Some(MaintenanceAction {
        scope,
        label,
        reason: reason.to_string(),
        detail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shader_failure_offers_a_shader_only_action() {
        let action = for_failure("prefill", "the translated shader cache is incomplete").unwrap();
        assert_eq!(action.scope, MaintenanceScope::ShaderCache);
        assert_eq!(action.label, "Rebuild Shader Cache");
        assert_eq!(action.scope.force_step(), Some("shaders"));
        assert!(action.detail.contains("Discards the translated shaders"));
        assert!(action.detail.contains("installed game files"));
    }

    #[test]
    fn a_pending_mod_rebuild_relinks_the_game_and_keeps_shaders() {
        let action = for_failure("rebuild", "mods are pending a rebuild").unwrap();
        assert_eq!(action.scope, MaintenanceScope::Game);
        assert_eq!(action.label, "Rebuild Game");
        assert_eq!(action.scope.force_step(), Some("link"));
        assert!(action.detail.contains("shader cache is kept"));
    }

    #[test]
    fn a_missing_link_lift_or_executable_resumes_without_forcing_a_step() {
        for id in ["executable", "manifest", "lift"] {
            let action = for_failure(id, "missing").unwrap();
            assert_eq!(action.scope, MaintenanceScope::Resume, "{id}");
            assert_eq!(action.label, "Resume Setup");
            assert_eq!(action.scope.force_step(), None);
            assert!(action.detail.contains("completed step is reused"));
        }
    }

    #[test]
    fn capability_and_consent_failures_are_not_maintenance() {
        for id in ["consent", "game", "backend", "install"] {
            assert!(for_failure(id, "not available").is_none(), "{id}");
        }
    }

    #[test]
    fn the_most_upstream_failure_is_fixed_first() {
        // A relink rewrites the executable, which invalidates the shader preparation, so offering
        // the relink first lets one run finish both steps. A missing executable outranks both
        // because the link cannot be reused without it.
        assert!(MaintenanceScope::Resume.priority() < MaintenanceScope::Game.priority());
        assert!(MaintenanceScope::Game.priority() < MaintenanceScope::ShaderCache.priority());
    }
}
