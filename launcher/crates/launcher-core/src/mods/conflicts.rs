// SPDX-License-Identifier: GPL-3.0-or-later
//! Conflict detection for enabled mods.
//!
//! Two conflict kinds are reported, matching the upstream snapshot:
//!
//! * **RomFS path overlap**: two enabled mods provide the same logical RomFS path. The mod
//!   earlier in `[mods] order` wins; the later mod loses for that path.
//! * **ExeFS Build ID collision**: two enabled mods target the same ExeFS module (the module is
//!   selected by the Build ID in the IPS/PCHTXT name). Patches are applied in priority order.
//!
//! There is no automatic merge. The winner is the highest-priority owner; every other owner is
//! reported as a loser.

use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictGroup {
    pub path: String,
    pub winner: String,
    pub losers: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModConflict {
    pub path: String,
    /// `wins` or `loses`.
    pub role: String,
    pub peer: String,
}

pub fn compute_conflicts(
    path_owners: &BTreeMap<String, Vec<String>>,
    module_owners: &BTreeMap<String, Vec<String>>,
) -> (Vec<ConflictGroup>, BTreeMap<String, Vec<ModConflict>>) {
    let mut groups = Vec::new();
    let mut per_mod: BTreeMap<String, Vec<ModConflict>> = BTreeMap::new();

    let mut collect = |path: String, owners: &Vec<String>| {
        let mut seen = std::collections::BTreeSet::new();
        let unique: Vec<String> = owners
            .iter()
            .filter(|owner| seen.insert((*owner).clone()))
            .cloned()
            .collect();
        if unique.len() < 2 {
            return;
        }
        let winner = unique[0].clone();
        let losers = unique[1..].to_vec();
        for loser in &losers {
            per_mod
                .entry(winner.clone())
                .or_default()
                .push(ModConflict {
                    path: path.clone(),
                    role: "wins".into(),
                    peer: loser.clone(),
                });
            per_mod.entry(loser.clone()).or_default().push(ModConflict {
                path: path.clone(),
                role: "loses".into(),
                peer: winner.clone(),
            });
        }
        groups.push(ConflictGroup {
            path,
            winner,
            losers,
        });
    };

    for (path, owners) in path_owners {
        collect(path.clone(), owners);
    }
    for (module, owners) in module_owners {
        collect(format!("exefs/{module}"), owners);
    }

    groups.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then_with(|| left.winner.cmp(&right.winner))
    });
    for conflicts in per_mod.values_mut() {
        conflicts.sort_by(|left, right| {
            left.path
                .cmp(&right.path)
                .then_with(|| left.peer.cmp(&right.peer))
        });
    }
    (groups, per_mod)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earlier_mod_wins_and_both_sides_are_reported() {
        let path_owners = BTreeMap::from([
            (
                "menu/a.bin".to_string(),
                vec!["Top".to_string(), "Bottom".to_string()],
            ),
            ("only/b.bin".to_string(), vec!["Top".to_string()]),
        ]);
        let module_owners = BTreeMap::from([(
            "main".to_string(),
            vec!["Top".to_string(), "Other".to_string()],
        )]);
        let (groups, per_mod) = compute_conflicts(&path_owners, &module_owners);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].path, "exefs/main");
        assert_eq!(groups[0].winner, "Top");
        assert_eq!(groups[0].losers, vec!["Other"]);
        assert_eq!(groups[1].path, "menu/a.bin");
        assert!(per_mod["Top"]
            .iter()
            .any(|conflict| conflict.role == "wins"));
        assert!(per_mod["Bottom"]
            .iter()
            .any(|conflict| conflict.role == "loses" && conflict.peer == "Top"));
    }

    #[test]
    fn duplicate_owners_do_not_create_a_conflict() {
        let path_owners =
            BTreeMap::from([("a".to_string(), vec!["One".to_string(), "One".to_string()])]);
        let (groups, _) = compute_conflicts(&path_owners, &BTreeMap::new());
        assert!(groups.is_empty());
    }
}
