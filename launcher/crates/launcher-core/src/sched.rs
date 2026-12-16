// SPDX-License-Identifier: GPL-3.0-or-later
//! CPU topology detection and the launcher's optional scheduling policy.
//!
//! The runtime owns the guest scheduling pool through `[sched] host_cpus` (environment
//! `NXRT_SCHED_HOST_CPUS`). This module reads the Linux CPU topology and turns one policy into
//! that mask. Default scheduling writes nothing and keeps the runtime's automatic pool.
//!
//! Detection reads sysfs only: online CPUs, physical package and core ids, SMT sibling lists and
//! L3 cache groups. Nothing is inferred from a processor model name. A cache-rich CCD is an L3
//! group larger than another; the standard CCD is an L3 group smaller than the largest. Asymmetric
//! selection is offered only on an AMD processor with at least two different L3 sizes, so a
//! symmetric dual-CCD or single-CCD processor reports the selection as unavailable.
//!
//! The launcher never pins its own process or the whole game process to one CCD. It only supplies
//! the pool the runtime applies to guest threads; the renderer and auxiliary workers keep the
//! process affinity they already had.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;

/// Production sysfs mount used to discover the topology.
pub const SYSFS_ROOT: &str = "/sys";
/// Environment variable the runtime reads for the host processor mask.
pub const HOST_CPUS_ENV: &str = "NXRT_SCHED_HOST_CPUS";
/// Every supported title is a Switch 2 edition; the runtime's console-core model uses six host
/// processors. A pool smaller than this disables that model, so it is reported as unsupported
/// instead of silently degrading scheduling.
pub const CONSOLE_CORES: usize = 6;

// ---------------------------------------------------------------------------------------------
// CPU sets
// ---------------------------------------------------------------------------------------------

/// A sparse set of logical CPU numbers. It is not limited to 64 CPUs: a mask that cannot be
/// represented by the runtime is rejected explicitly instead of being truncated.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuSet {
    words: Vec<u64>,
}

impl CpuSet {
    pub fn insert(&mut self, cpu: u32) {
        let index = (cpu / 64) as usize;
        if self.words.len() <= index {
            self.words.resize(index + 1, 0);
        }
        self.words[index] |= 1u64 << (cpu % 64);
    }

    pub fn remove(&mut self, cpu: u32) {
        let index = (cpu / 64) as usize;
        if let Some(word) = self.words.get_mut(index) {
            *word &= !(1u64 << (cpu % 64));
        }
        while self.words.last() == Some(&0) {
            self.words.pop();
        }
    }

    pub fn contains(&self, cpu: u32) -> bool {
        let index = (cpu / 64) as usize;
        self.words
            .get(index)
            .is_some_and(|word| word & (1u64 << (cpu % 64)) != 0)
    }

    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|word| *word == 0)
    }

    pub fn len(&self) -> usize {
        self.words
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.words.iter().enumerate().flat_map(|(index, word)| {
            let mut bits = *word;
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let bit = bits.trailing_zeros();
                bits &= bits - 1;
                Some(index as u32 * 64 + bit)
            })
        })
    }

    pub fn union(&self, other: &Self) -> Self {
        let mut out = self.clone();
        for (index, word) in other.words.iter().enumerate() {
            if *word == 0 {
                continue;
            }
            if out.words.len() <= index {
                out.words.resize(index + 1, 0);
            }
            out.words[index] |= *word;
        }
        out
    }

    pub fn intersection(&self, other: &Self) -> Self {
        let mut out = CpuSet::default();
        for (index, word) in self.words.iter().enumerate() {
            let other_word = other.words.get(index).copied().unwrap_or(0);
            let value = *word & other_word;
            if value != 0 {
                if out.words.len() <= index {
                    out.words.resize(index + 1, 0);
                }
                out.words[index] = value;
            }
        }
        out
    }

    pub fn difference(&self, other: &Self) -> Self {
        let mut out = self.clone();
        for (index, word) in other.words.iter().enumerate() {
            if let Some(target) = out.words.get_mut(index) {
                *target &= !*word;
            }
        }
        while out.words.last() == Some(&0) {
            out.words.pop();
        }
        out
    }

    /// Parse the kernel's CPU list syntax (`0-7,16-23`). An empty string is an empty set.
    pub fn from_list(text: &str) -> Result<Self, String> {
        let mut out = CpuSet::default();
        for token in text.trim().split(',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            match token.split_once('-') {
                Some((start, end)) => {
                    let start = start
                        .trim()
                        .parse::<u32>()
                        .map_err(|_| format!("invalid CPU range start {start:?}"))?;
                    let end = end
                        .trim()
                        .parse::<u32>()
                        .map_err(|_| format!("invalid CPU range end {end:?}"))?;
                    if start > end {
                        return Err(format!("CPU range {start}-{end} is reversed"));
                    }
                    if end - start > 1_000_000 {
                        return Err("CPU range is implausibly large".into());
                    }
                    for cpu in start..=end {
                        out.insert(cpu);
                    }
                }
                None => {
                    let cpu = token
                        .parse::<u32>()
                        .map_err(|_| format!("invalid CPU number {token:?}"))?;
                    out.insert(cpu);
                }
            }
        }
        Ok(out)
    }

    /// Render the set in the kernel's list syntax. Used for logs and the settings page.
    pub fn to_list(&self) -> String {
        let mut parts = Vec::new();
        let mut range_start: Option<u32> = None;
        let mut previous = 0u32;
        for cpu in self.iter() {
            match range_start {
                None => {
                    range_start = Some(cpu);
                }
                Some(_) if cpu == previous + 1 => {}
                Some(start) => {
                    parts.push(render_range(start, previous));
                    range_start = Some(cpu);
                }
            }
            previous = cpu;
        }
        if let Some(start) = range_start {
            parts.push(render_range(start, previous));
        }
        parts.join(",")
    }

    /// The hexadecimal mask the runtime accepts. `None` when any selected processor is 64 or
    /// above: the runtime mask is one `uint64_t`, and silently dropping high CPUs would change the
    /// requested pool.
    pub fn to_runtime_hex(&self) -> Option<String> {
        if self.words.len() > 1 {
            return None;
        }
        let value = self.words.first().copied().unwrap_or(0);
        Some(format!("{value:x}"))
    }

    fn first(&self) -> Option<u32> {
        self.iter().next()
    }
}

fn render_range(start: u32, end: u32) -> String {
    if start == end {
        start.to_string()
    } else {
        format!("{start}-{end}")
    }
}

/// Bytes as `KiB`/`MiB`/`GiB`, matching how sysfs cache sizes are shown.
pub fn format_cache_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    if bytes >= GIB {
        format!("{} GiB", bytes / GIB)
    } else if bytes >= MIB {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

// ---------------------------------------------------------------------------------------------
// Topology
// ---------------------------------------------------------------------------------------------

/// One physical core and the online logical CPUs that belong to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreInfo {
    pub package_id: i64,
    pub core_id: i64,
    pub cpus: CpuSet,
}

/// One L3 cache instance and the online CPUs that share it. On AMD this is one CCD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheGroup {
    pub size_bytes: u64,
    pub cpus: CpuSet,
}

/// The detected CPU topology. `allowed` is the intersection of online CPUs, the launcher's
/// process affinity and the cgroup CPU set, so a mask generated from it is usable by the child.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Topology {
    pub online: CpuSet,
    pub affinity: CpuSet,
    pub cpuset: Option<CpuSet>,
    pub allowed: CpuSet,
    pub cores: Vec<CoreInfo>,
    pub l3_groups: Vec<CacheGroup>,
    pub vendor: Option<String>,
    pub notes: Vec<String>,
}

impl Topology {
    pub fn physical_cores(&self) -> usize {
        self.cores.len()
    }

    /// True when the processor reports an AMD vendor id. It is only a wording gate for the
    /// "3D V-Cache" label; the decision itself comes from the L3 layout.
    pub fn is_amd(&self) -> bool {
        self.vendor
            .as_deref()
            .is_some_and(|vendor| vendor.to_ascii_lowercase().contains("amd"))
    }

    /// The L3 groups that contain at least one allowed CPU, with their original index.
    pub fn allowed_l3_groups(&self) -> Vec<(usize, CacheGroup)> {
        self.l3_groups
            .iter()
            .enumerate()
            .filter_map(|(index, group)| {
                let cpus = group.cpus.intersection(&self.allowed);
                if cpus.is_empty() {
                    None
                } else {
                    Some((
                        index,
                        CacheGroup {
                            size_bytes: group.size_bytes,
                            cpus,
                        },
                    ))
                }
            })
            .collect()
    }

    /// Describe the cache layout for logs and the settings page.
    pub fn l3_summary(&self) -> String {
        if self.l3_groups.is_empty() {
            return "no L3 cache information".into();
        }
        self.l3_groups
            .iter()
            .map(|group| {
                format!(
                    "{} L3 [{}]",
                    format_cache_size(group.size_bytes),
                    group.cpus.to_list()
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// A compact one-line topology record. It states facts only; no model name or frequency is
    /// inferred.
    pub fn summary(&self) -> String {
        let vendor = self.vendor.as_deref().unwrap_or("unknown vendor");
        let mut out = format!(
            "{vendor}, {} online CPUs [{}], allowed [{}], {} physical cores, {}",
            self.online.len(),
            self.online.to_list(),
            self.allowed.to_list(),
            self.physical_cores(),
            self.l3_summary()
        );
        for note in &self.notes {
            out.push_str("; ");
            out.push_str(note);
        }
        out
    }

    /// Count physical cores that still contain at least one CPU from `cpus`.
    fn cores_in(&self, cpus: &CpuSet) -> usize {
        self.cores
            .iter()
            .filter(|core| !core.cpus.intersection(cpus).is_empty())
            .count()
    }

    /// The physical core that contains processor 0, when processor 0 is online.
    fn cpu0_core(&self) -> Option<&CoreInfo> {
        self.cores.iter().find(|core| core.cpus.contains(0))
    }
}

/// Result of looking for an asymmetric cache layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheSelection {
    Supported(CacheChoice),
    Unsupported(String),
}

/// The two groups an asymmetric selection can address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheChoice {
    /// Index into [`Topology::l3_groups`].
    pub cache_rich: usize,
    /// Index into [`Topology::l3_groups`].
    pub standard: usize,
    pub cache_rich_bytes: u64,
    pub standard_bytes: u64,
}

impl Topology {
    /// Decide whether the cache-rich and standard selections are meaningful on this processor.
    ///
    /// The two groups are chosen deterministically from the allowed CPUs: the largest L3 group
    /// and the smallest L3 group, each taking the group with the lowest allowed CPU when several
    /// groups have that size. When the largest and smallest are equal, every group has the same
    /// size and the selection is reported as unavailable.
    pub fn cache_selection(&self) -> CacheSelection {
        if self.l3_groups.len() < 2 {
            return CacheSelection::Unsupported(
                "one L3 cache group was detected, so there is no separate CCD to select".into(),
            );
        }
        if !self.is_amd() {
            return CacheSelection::Unsupported(
                "the processor is not reported as AMD, so 3D V-Cache CCD selection is not offered"
                    .into(),
            );
        }
        let groups = self.allowed_l3_groups();
        if groups.len() < 2 {
            return CacheSelection::Unsupported(
                "fewer than two L3 cache groups contain an allowed CPU".into(),
            );
        }
        let max_bytes = groups
            .iter()
            .map(|(_, group)| group.size_bytes)
            .max()
            .unwrap_or(0);
        let min_bytes = groups
            .iter()
            .map(|(_, group)| group.size_bytes)
            .min()
            .unwrap_or(0);
        if max_bytes == min_bytes {
            return CacheSelection::Unsupported(
                "all allowed L3 cache groups have the same size".into(),
            );
        }
        let lowest = |size: u64| {
            groups
                .iter()
                .filter(|(_, group)| group.size_bytes == size)
                .min_by_key(|(_, group)| group.cpus.first().unwrap_or(u32::MAX))
                .map(|(index, _)| *index)
        };
        match (lowest(max_bytes), lowest(min_bytes)) {
            (Some(cache_rich), Some(standard)) => CacheSelection::Supported(CacheChoice {
                cache_rich,
                standard,
                cache_rich_bytes: max_bytes,
                standard_bytes: min_bytes,
            }),
            _ => CacheSelection::Unsupported("the cache groups could not be assigned".into()),
        }
    }
}

/// Detect the topology below `sysfs_root` with the launcher's process affinity and cgroup set.
pub fn detect_topology(sysfs_root: &Path) -> Topology {
    detect_topology_with(
        sysfs_root,
        process_affinity(),
        read_cgroup_cpuset(),
        read_vendor(),
    )
}

fn detect_topology_with(
    sysfs_root: &Path,
    affinity: Option<CpuSet>,
    cpuset: Option<CpuSet>,
    vendor: Option<String>,
) -> Topology {
    let cpu_root = sysfs_root.join("devices/system/cpu");
    let (online, mut notes) = read_online(&cpu_root);
    let affinity = affinity.unwrap_or_else(|| {
        notes.push("process affinity could not be read; the online CPU set was used".into());
        online.clone()
    });
    let mut allowed = online.intersection(&affinity);
    if let Some(cpuset) = &cpuset {
        allowed = allowed.intersection(cpuset);
    }
    if allowed.is_empty() {
        notes.push("no CPU is simultaneously online, in the process affinity and in the cgroup set; the online set was used".into());
        allowed = online.clone();
    }
    let cores = read_cores(&cpu_root, &online, &mut notes);
    let l3_groups = read_l3_groups(&cpu_root, &online, &mut notes);
    if cores.is_empty() {
        notes.push("physical core topology could not be read".into());
    }
    Topology {
        online,
        affinity,
        cpuset,
        allowed,
        cores,
        l3_groups,
        vendor,
        notes,
    }
}

fn read_online(cpu_root: &Path) -> (CpuSet, Vec<String>) {
    let mut notes = Vec::new();
    if let Ok(text) = fs::read_to_string(cpu_root.join("online")) {
        match CpuSet::from_list(&text) {
            Ok(set) if !set.is_empty() => return (set, notes),
            Ok(_) => notes.push("the online CPU list is empty".into()),
            Err(error) => notes.push(format!("the online CPU list is invalid ({error})")),
        }
    }
    let mut set = CpuSet::default();
    if let Ok(entries) = fs::read_dir(cpu_root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(number) = name.strip_prefix("cpu").and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            let online = entry.path().join("online");
            match fs::read_to_string(&online) {
                Ok(text) if text.trim() != "1" => continue,
                Ok(_) => {}
                Err(_) => {}
            }
            set.insert(number);
        }
    }
    if set.is_empty() {
        notes.push("the CPU directory could not be enumerated".into());
    }
    (set, notes)
}

fn read_cores(cpu_root: &Path, online: &CpuSet, notes: &mut Vec<String>) -> Vec<CoreInfo> {
    let mut grouped: BTreeMap<String, CoreInfo> = BTreeMap::new();
    for cpu in online.iter() {
        let dir = cpu_root.join(format!("cpu{cpu}"));
        let package_id = read_int(&dir.join("topology/physical_package_id"));
        let core_id = read_int(&dir.join("topology/core_id"));
        let siblings = read_cpu_list(&dir.join("topology/thread_siblings_list"));
        let (key, cpus) = match &siblings {
            Some(siblings) if !siblings.is_empty() => (
                format!("siblings:{}", siblings.intersection(online).to_list()),
                siblings.intersection(online),
            ),
            _ => {
                let package = package_id.unwrap_or(-1);
                let core = core_id.unwrap_or(cpu as i64);
                let mut cpus = CpuSet::default();
                cpus.insert(cpu);
                (format!("package:{package}:core:{core}"), cpus)
            }
        };
        let entry = grouped.entry(key).or_insert_with(|| CoreInfo {
            package_id: package_id.unwrap_or(-1),
            core_id: core_id.unwrap_or(-1),
            cpus: CpuSet::default(),
        });
        entry.cpus = entry.cpus.union(&cpus);
        entry.cpus.insert(cpu);
        if entry.package_id < 0 {
            entry.package_id = package_id.unwrap_or(-1);
        }
        if entry.core_id < 0 {
            entry.core_id = core_id.unwrap_or(-1);
        }
    }
    let mut cores: Vec<CoreInfo> = grouped.into_values().collect();
    cores.sort_by_key(|core| core.cpus.first().unwrap_or(u32::MAX));
    if cores.is_empty() {
        notes.push("no physical core was reported".into());
    }
    cores
}

fn read_l3_groups(cpu_root: &Path, online: &CpuSet, notes: &mut Vec<String>) -> Vec<CacheGroup> {
    let mut groups: BTreeMap<String, CacheGroup> = BTreeMap::new();
    let mut reported_missing = false;
    for cpu in online.iter() {
        let dir = cpu_root.join(format!("cpu{cpu}")).join("cache");
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if read_int(&path.join("level")) != Some(3) {
                continue;
            }
            let Some(size) = read_size(&path.join("size")) else {
                continue;
            };
            let Some(shared) = read_cpu_list(&path.join("shared_cpu_list")) else {
                if !reported_missing {
                    notes.push(format!(
                        "L3 sharing could not be read for CPU {cpu}; its cache is ignored"
                    ));
                    reported_missing = true;
                }
                continue;
            };
            let cpus = shared.intersection(online);
            if cpus.is_empty() {
                continue;
            }
            let key = cpus.to_list();
            groups
                .entry(key)
                .and_modify(|group| {
                    if size > group.size_bytes {
                        group.size_bytes = size;
                    }
                })
                .or_insert(CacheGroup {
                    size_bytes: size,
                    cpus,
                });
        }
    }
    let mut out: Vec<CacheGroup> = groups.into_values().collect();
    out.sort_by_key(|group| group.cpus.first().unwrap_or(u32::MAX));
    out
}

fn read_int(path: &Path) -> Option<i64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn read_list(path: &Path) -> Option<CpuSet> {
    let text = fs::read_to_string(path).ok()?;
    CpuSet::from_list(&text).ok()
}

fn read_cpu_list(path: &Path) -> Option<CpuSet> {
    read_list(path)
}

fn read_size(path: &Path) -> Option<u64> {
    let text = fs::read_to_string(path).ok()?;
    parse_size(text.trim())
}

fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let split = text
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let number = text[..split].trim();
    let unit = text[split..].trim().to_ascii_uppercase();
    let value = number.parse::<u64>().ok()?;
    let multiplier = match unit.as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1024,
        "M" | "MB" | "MIB" => 1024 * 1024,
        "G" | "GB" | "GIB" => 1024 * 1024 * 1024,
        _ => return None,
    };
    value.checked_mul(multiplier)
}

fn read_vendor() -> Option<String> {
    let text = fs::read_to_string("/proc/cpuinfo").ok()?;
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "vendor_id").then(|| value.trim().to_string())
    })
}

fn process_affinity() -> Option<CpuSet> {
    #[cfg(unix)]
    {
        // sched_getaffinity covers the effective affinity, including cgroup restrictions.
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        let result =
            unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) };
        if result == 0 {
            let mut out = CpuSet::default();
            for cpu in 0..libc::CPU_SETSIZE as u32 {
                if unsafe { libc::CPU_ISSET(cpu as usize, &set) } {
                    out.insert(cpu);
                }
            }
            if !out.is_empty() {
                return Some(out);
            }
        }
        read_proc_status_affinity()
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(unix)]
fn read_proc_status_affinity() -> Option<CpuSet> {
    let text = fs::read_to_string("/proc/self/status").ok()?;
    text.lines().find_map(|line| {
        let value = line.strip_prefix("Cpus_allowed_list:")?;
        CpuSet::from_list(value).ok()
    })
}

fn read_cgroup_cpuset() -> Option<CpuSet> {
    for path in [
        "/sys/fs/cgroup/cpuset.cpus.effective",
        "/sys/fs/cgroup/cpuset/cpuset.cpus.effective",
    ] {
        if let Ok(text) = fs::read_to_string(path) {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            if let Ok(set) = CpuSet::from_list(text) {
                return Some(set);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------------------------

/// The persisted scheduling choice. The value is stored per game in the launcher document; the
/// runtime configuration keeps its own `[sched] host_cpus` as an advanced override.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SchedPolicy {
    #[default]
    Default,
    CacheRich,
    Standard,
}

impl SchedPolicy {
    pub const ALL: [SchedPolicy; 3] = [
        SchedPolicy::Default,
        SchedPolicy::CacheRich,
        SchedPolicy::Standard,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            SchedPolicy::Default => "default",
            SchedPolicy::CacheRich => "vcache",
            SchedPolicy::Standard => "standard",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            SchedPolicy::Default => "Default scheduling",
            SchedPolicy::CacheRich => "3D V-Cache CCD",
            SchedPolicy::Standard => "Standard CCD",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            SchedPolicy::Default => {
                "Keep the runtime's existing automatic guest scheduling pool."
            }
            SchedPolicy::CacheRich => {
                "Restrict the guest scheduling pool to the detected L3 cache-rich CCD, with flexible scheduling inside it."
            }
            SchedPolicy::Standard => {
                "Restrict the guest scheduling pool to the detected smaller-cache CCD, with flexible scheduling inside it."
            }
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "vcache" | "v-cache" | "cache" | "cache-rich" => SchedPolicy::CacheRich,
            "standard" | "normal" => SchedPolicy::Standard,
            _ => SchedPolicy::Default,
        }
    }
}

impl fmt::Display for SchedPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// What the policy will do for one launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchedState {
    /// Default scheduling: no launcher-owned mask is applied.
    Default,
    /// A mask is generated and applied.
    Mask {
        cpus: CpuSet,
        hex: String,
        group_index: usize,
        group_bytes: u64,
    },
    /// The selection exists but this processor cannot satisfy it.
    Unsupported { reason: String },
    /// An advanced user override already supplies the pool.
    Overridden { reason: String },
}

/// Resolution of one policy against one detected topology.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchedResolution {
    pub policy: SchedPolicy,
    pub state: SchedState,
    pub notes: Vec<String>,
}

impl SchedResolution {
    pub fn mask(&self) -> Option<(&CpuSet, &str)> {
        match &self.state {
            SchedState::Mask { cpus, hex, .. } => Some((cpus, hex.as_str())),
            _ => None,
        }
    }
}

/// Resolve a policy against `topology`. `min_cpus` is the smallest pool the runtime can use; the
/// supported titles need six logical CPUs.
pub fn resolve(policy: SchedPolicy, topology: &Topology, min_cpus: usize) -> SchedResolution {
    let mut notes = vec![format!("detected {}", topology.summary())];
    notes.push(format!("policy {} ({})", policy.id(), policy.label()));
    if policy == SchedPolicy::Default {
        notes.push("no launcher-owned host_cpus mask is applied".into());
        return SchedResolution {
            policy,
            state: SchedState::Default,
            notes,
        };
    }

    let selection = topology.cache_selection();
    let choice = match selection {
        CacheSelection::Supported(choice) => choice,
        CacheSelection::Unsupported(reason) => {
            notes.push(format!("selection unavailable: {reason}"));
            return SchedResolution {
                policy,
                state: SchedState::Unsupported { reason },
                notes,
            };
        }
    };
    let (group_index, group_bytes) = match policy {
        SchedPolicy::CacheRich => (choice.cache_rich, choice.cache_rich_bytes),
        SchedPolicy::Standard => (choice.standard, choice.standard_bytes),
        SchedPolicy::Default => unreachable!(),
    };

    let mut cpus = topology.l3_groups[group_index]
        .cpus
        .intersection(&topology.allowed);
    if cpus.is_empty() {
        let reason = format!(
            "the {} cache group has no CPU in the allowed set",
            policy.label()
        );
        notes.push(format!("selection unavailable: {reason}"));
        return SchedResolution {
            policy,
            state: SchedState::Unsupported { reason },
            notes,
        };
    }

    // The runtime normally keeps the physical core of processor 0 out of a soft pool because
    // interrupt and DPC work lands there. Supplying host_cpus bypasses that rule, so reproduce it
    // when the processor-0 core is inside the selected group and enough physical cores remain.
    if let Some(core) = topology.cpu0_core() {
        let removed = core.cpus.intersection(&cpus);
        if !removed.is_empty() {
            let remaining = cpus.difference(&removed);
            if topology.cores_in(&remaining) >= CONSOLE_CORES {
                cpus = remaining;
                notes.push(format!(
                    "processor 0's physical core [{}] is left out of the pool",
                    removed.to_list()
                ));
            } else {
                notes.push(
                    "processor 0's physical core stays in the pool because fewer than six physical cores would remain"
                        .into(),
                );
            }
        }
    }

    if cpus.len() < min_cpus {
        let reason = format!(
            "the {} cache group has {} allowed logical CPU{}; the runtime needs at least {}",
            policy.label(),
            cpus.len(),
            if cpus.len() == 1 { "" } else { "s" },
            min_cpus
        );
        notes.push(format!("selection unavailable: {reason}"));
        return SchedResolution {
            policy,
            state: SchedState::Unsupported { reason },
            notes,
        };
    }

    let Some(hex) = cpus.to_runtime_hex() else {
        let first_high = cpus.iter().find(|cpu| *cpu >= 64).unwrap_or(0);
        let reason = format!(
            "the generated mask needs CPU {first_high}; the runtime host_cpus mask covers processors 0-63 and the mask is not truncated"
        );
        notes.push(format!("selection unavailable: {reason}"));
        return SchedResolution {
            policy,
            state: SchedState::Unsupported { reason },
            notes,
        };
    };

    notes.push(format!(
        "host_cpus {hex}: CPUs [{}], {} logical CPUs in the {} group ({} L3)",
        cpus.to_list(),
        cpus.len(),
        policy.label(),
        format_cache_size(group_bytes)
    ));
    SchedResolution {
        policy,
        state: SchedState::Mask {
            cpus,
            hex,
            group_index,
            group_bytes,
        },
        notes,
    }
}

/// Values read from `nxrt.ini` that affect whether the launcher mask applies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IniSched {
    pub host_cpus: Option<String>,
    pub affinity: Option<String>,
    pub console_cores: Option<bool>,
}

/// Read the `[sched]` values the launcher cares about. Missing or unreadable files yield defaults;
/// launch then reports the unreadable file and applies nothing.
pub fn read_ini_sched(path: &Path) -> Result<IniSched, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(IniSched::default())
        }
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let entries = crate::config::parse_ini(&text);
    let mut out = IniSched::default();
    for entry in entries {
        if entry.section != "sched" {
            continue;
        }
        match entry.key.as_str() {
            "host_cpus" if !entry.value.trim().is_empty() => {
                out.host_cpus = Some(entry.value.trim().to_string());
            }
            "affinity" if !entry.value.trim().is_empty() => {
                out.affinity = Some(entry.value.trim().to_ascii_lowercase());
            }
            "console_cores" => {
                out.console_cores = match entry.value.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "yes" | "on" => Some(true),
                    "0" | "false" | "no" | "off" => Some(false),
                    _ => None,
                };
            }
            _ => {}
        }
    }
    Ok(out)
}

fn effective_affinity(ini: &IniSched) -> &'static str {
    match ini.affinity.as_deref() {
        Some("strict") => "strict affinity",
        _ => "soft affinity",
    }
}

/// Apply the launcher policy to a launch plan in place.
///
/// `plan_env` is the environment the backend already resolved (including `launch.env` and runner
/// overrides). An explicit `NXRT_SCHED_HOST_CPUS` there, in `nxrt.ini` or in the launcher process
/// environment wins: the launcher then applies nothing, removes nothing and records why. Returning
/// the resolution makes the outcome available to diagnostics and tests.
pub fn apply_to_plan(
    plan_env: &mut BTreeMap<String, String>,
    plan_notes: &mut Vec<String>,
    nxrt_ini: &Path,
    policy: SchedPolicy,
) -> SchedResolution {
    let ini = match read_ini_sched(nxrt_ini) {
        Ok(ini) => ini,
        Err(error) => {
            let reason = format!("scheduling was not applied: {error}");
            plan_notes.push(format!("sched: {reason}"));
            return SchedResolution {
                policy,
                state: SchedState::Unsupported {
                    reason: reason.clone(),
                },
                notes: vec![format!("sched: {reason}")],
            };
        }
    };
    let topology = detect_topology(Path::new(SYSFS_ROOT));
    apply_to_plan_with(
        plan_env,
        plan_notes,
        &ini,
        policy,
        std::env::var_os(HOST_CPUS_ENV).is_some(),
        &topology,
    )
}

fn apply_to_plan_with(
    plan_env: &mut BTreeMap<String, String>,
    plan_notes: &mut Vec<String>,
    ini: &IniSched,
    policy: SchedPolicy,
    process_env_present: bool,
    topology: &Topology,
) -> SchedResolution {
    let mut resolution = resolve(policy, topology, CONSOLE_CORES);
    plan_notes.extend(resolution.notes.iter().map(|note| format!("sched: {note}")));

    if policy != SchedPolicy::Default && ini.console_cores == Some(false) {
        let reason =
            "the runtime console core model is disabled ([sched] console_cores = 0)".to_string();
        plan_notes.push(format!("sched: selection unavailable: {reason}"));
        resolution.state = SchedState::Unsupported { reason };
        return resolution;
    }

    if let Some(value) = ini.host_cpus.as_deref() {
        let reason = format!("nxrt.ini [sched] host_cpus = {value} is an advanced override");
        plan_notes.push(format!("sched: launcher policy not applied; {reason}"));
        resolution.state = SchedState::Overridden { reason };
        return resolution;
    }
    if plan_env.contains_key(HOST_CPUS_ENV) {
        let reason = format!("{HOST_CPUS_ENV} is set by launch.env or a runner override");
        plan_notes.push(format!("sched: launcher policy not applied; {reason}"));
        resolution.state = SchedState::Overridden { reason };
        return resolution;
    }
    if process_env_present {
        let reason = format!("{HOST_CPUS_ENV} is set in the launcher environment");
        plan_notes.push(format!("sched: launcher policy not applied; {reason}"));
        resolution.state = SchedState::Overridden { reason };
        return resolution;
    }

    match resolution.state.clone() {
        SchedState::Mask { hex, .. } => {
            plan_env.insert(HOST_CPUS_ENV.to_string(), hex);
            plan_notes.push(format!(
                "sched: effective runtime scheduling policy: {} confined to that host_cpus pool",
                effective_affinity(ini)
            ));
        }
        SchedState::Default => {
            plan_notes.push(format!(
                "sched: effective runtime scheduling policy: {} with the runtime's automatic pool",
                effective_affinity(ini)
            ));
        }
        SchedState::Unsupported { .. } | SchedState::Overridden { .. } => {}
    }
    resolution
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct FakeSys {
        root: PathBuf,
    }

    impl FakeSys {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "xc2-sched-{}-{tag}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("devices/system/cpu")).unwrap();
            Self { root }
        }

        fn cpu(&self) {
            fs::create_dir_all(self.root.join("devices/system/cpu")).unwrap();
        }

        fn set_online(&self, list: &str) {
            fs::write(
                self.root.join("devices/system/cpu/online"),
                format!("{list}\n"),
            )
            .unwrap();
        }

        fn cpu_dir(&self, cpu: u32) -> PathBuf {
            let path = self.root.join(format!("devices/system/cpu/cpu{cpu}"));
            fs::create_dir_all(&path).unwrap();
            path
        }

        fn topology(&self, cpu: u32, package: i64, core: i64, siblings: &str) {
            let dir = self.cpu_dir(cpu).join("topology");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("physical_package_id"), format!("{package}\n")).unwrap();
            fs::write(dir.join("core_id"), format!("{core}\n")).unwrap();
            fs::write(dir.join("thread_siblings_list"), format!("{siblings}\n")).unwrap();
        }

        fn l3(&self, cpu: u32, index: u32, size: &str, shared: &str) {
            let dir = self.cpu_dir(cpu).join(format!("cache/index{index}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("level"), "3\n").unwrap();
            fs::write(dir.join("size"), format!("{size}\n")).unwrap();
            fs::write(dir.join("shared_cpu_list"), format!("{shared}\n")).unwrap();
        }

        /// Two eight-core CCDs with two SMT threads per core: 0-7,16-23 and 8-15,24-31.
        fn x3d_like(&self) -> Topology {
            self.cpu();
            self.set_online("0-31");
            for cpu in 0..32u32 {
                let core = cpu % 16;
                let siblings = format!("{core},{}", core + 16);
                self.topology(cpu, 0, core as i64, &siblings);
            }
            for cpu in 0..8u32 {
                self.l3(cpu, 3, "96M", "0-7,16-23");
                self.l3(cpu + 8, 3, "32M", "8-15,24-31");
                self.l3(cpu + 16, 3, "96M", "0-7,16-23");
                self.l3(cpu + 24, 3, "32M", "8-15,24-31");
            }
            let all = CpuSet::from_list("0-31").unwrap();
            detect_topology_with(&self.root, Some(all), None, Some("AuthenticAMD".into()))
        }
    }

    impl Drop for FakeSys {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn group_bytes(topology: &Topology, index: usize) -> u64 {
        topology.l3_groups[index].size_bytes
    }

    #[test]
    fn cpu_lists_parse_ranges_and_odd_numbering() {
        let set = CpuSet::from_list("0-2,7,9-10").unwrap();
        assert!(set.contains(0));
        assert!(set.contains(2));
        assert!(set.contains(7));
        assert!(set.contains(9));
        assert!(!set.contains(8));
        assert_eq!(set.len(), 6);
        assert_eq!(set.to_list(), "0-2,7,9-10");
        assert!(CpuSet::from_list("5-3").is_err());
        assert!(CpuSet::from_list("x").is_err());
    }

    #[test]
    fn cache_selection_detects_asymmetry_without_a_model_name() {
        let sys = FakeSys::new("asym");
        let topology = sys.x3d_like();
        assert_eq!(topology.physical_cores(), 16);
        let CacheSelection::Supported(choice) = topology.cache_selection() else {
            panic!("asymmetric L3 must be supported");
        };
        assert_eq!(choice.cache_rich_bytes, 96 * 1024 * 1024);
        assert_eq!(choice.standard_bytes, 32 * 1024 * 1024);
        assert!(topology.l3_groups[choice.cache_rich].cpus.contains(0));
        assert!(topology.l3_groups[choice.standard].cpus.contains(8));
    }

    #[test]
    fn v_cache_mask_matches_the_accepted_narrow_soft_shape() {
        let sys = FakeSys::new("mask");
        let topology = sys.x3d_like();
        let resolution = resolve(SchedPolicy::CacheRich, &topology, 6);
        let (cpus, hex) = resolution.mask().expect("a mask is generated");
        assert_eq!(hex, "fe00fe");
        assert_eq!(cpus.to_list(), "1-7,17-23");
        assert_eq!(cpus.len(), 14);
    }

    #[test]
    fn the_cache_rich_selection_follows_the_l3_size_not_the_group_order() {
        let sys = FakeSys::new("swapped");
        sys.cpu();
        sys.set_online("0-31");
        for cpu in 0..32u32 {
            let core = cpu % 16;
            let siblings = format!("{core},{}", core + 16);
            sys.topology(cpu, 0, core as i64, &siblings);
        }
        for cpu in 0..8u32 {
            // Group 0 is the smaller cache and group 1 is the larger cache: no CCD0 assumption.
            sys.l3(cpu, 3, "32M", "0-7,16-23");
            sys.l3(cpu + 8, 3, "96M", "8-15,24-31");
            sys.l3(cpu + 16, 3, "32M", "0-7,16-23");
            sys.l3(cpu + 24, 3, "96M", "8-15,24-31");
        }
        let all = CpuSet::from_list("0-31").unwrap();
        let topology =
            detect_topology_with(&sys.root, Some(all), None, Some("AuthenticAMD".into()));
        let CacheSelection::Supported(choice) = topology.cache_selection() else {
            panic!("the swapped asymmetric layout must be supported");
        };
        assert_eq!(choice.cache_rich_bytes, 96 * 1024 * 1024);
        assert!(topology.l3_groups[choice.cache_rich].cpus.contains(8));
        let cache_rich = resolve(SchedPolicy::CacheRich, &topology, 6);
        assert_eq!(cache_rich.mask().unwrap().1, "ff00ff00");
        let standard = resolve(SchedPolicy::Standard, &topology, 6);
        assert_eq!(standard.mask().unwrap().1, "fe00fe");
    }

    #[test]
    fn standard_mask_targets_the_smaller_cache_group() {
        let sys = FakeSys::new("standard");
        let topology = sys.x3d_like();
        let resolution = resolve(SchedPolicy::Standard, &topology, 6);
        let (_, hex) = resolution.mask().expect("a mask is generated");
        assert_eq!(hex, "ff00ff00");
    }

    #[test]
    fn restricted_affinity_is_respected() {
        let sys = FakeSys::new("restricted");
        sys.cpu();
        sys.set_online("0-31");
        for cpu in 0..32u32 {
            let core = cpu % 16;
            let siblings = format!("{core},{}", core + 16);
            sys.topology(cpu, 0, core as i64, &siblings);
        }
        for cpu in 0..8u32 {
            sys.l3(cpu, 3, "96M", "0-7,16-23");
            sys.l3(cpu + 8, 3, "32M", "8-15,24-31");
            sys.l3(cpu + 16, 3, "96M", "0-7,16-23");
            sys.l3(cpu + 24, 3, "32M", "8-15,24-31");
        }
        let allowed = CpuSet::from_list("1-15").unwrap();
        let topology =
            detect_topology_with(&sys.root, Some(allowed), None, Some("AuthenticAMD".into()));
        let resolution = resolve(SchedPolicy::CacheRich, &topology, 6);
        let (_, hex) = resolution.mask().expect("a mask is generated");
        // CPU 0 is disallowed, CPU 16 is disallowed, and CPUs 1-7 remain.
        assert_eq!(hex, "fe");
    }

    #[test]
    fn an_offline_processor_is_not_selected_and_does_not_panic() {
        let sys = FakeSys::new("offline");
        sys.cpu();
        sys.set_online("1-31");
        for cpu in 0..32u32 {
            let core = cpu % 16;
            let siblings = format!("{core},{}", core + 16);
            sys.topology(cpu, 0, core as i64, &siblings);
        }
        for cpu in 0..8u32 {
            sys.l3(cpu, 3, "96M", "0-7,16-23");
            sys.l3(cpu + 8, 3, "32M", "8-15,24-31");
            sys.l3(cpu + 16, 3, "96M", "0-7,16-23");
            sys.l3(cpu + 24, 3, "32M", "8-15,24-31");
        }
        let all = CpuSet::from_list("1-31").unwrap();
        let topology =
            detect_topology_with(&sys.root, Some(all), None, Some("AuthenticAMD".into()));
        let resolution = resolve(SchedPolicy::CacheRich, &topology, 6);
        let (cpus, _) = resolution.mask().expect("a mask is generated");
        assert!(
            !cpus.contains(0),
            "the offline processor must not be selected"
        );
        assert!(cpus.contains(16), "the online sibling stays available");
        assert!(cpus.contains(1));
        assert!(cpus.contains(23));
    }

    #[test]
    fn single_cache_group_reports_unavailable() {
        let sys = FakeSys::new("single");
        sys.cpu();
        sys.set_online("0-7");
        for cpu in 0..8u32 {
            sys.topology(cpu, 0, cpu as i64, &format!("{cpu}"));
            sys.l3(cpu, 3, "32M", "0-7");
        }
        let all = CpuSet::from_list("0-7").unwrap();
        let topology =
            detect_topology_with(&sys.root, Some(all), None, Some("AuthenticAMD".into()));
        let resolution = resolve(SchedPolicy::CacheRich, &topology, 6);
        assert!(matches!(resolution.state, SchedState::Unsupported { .. }));
        assert!(resolution
            .notes
            .iter()
            .any(|note| note.contains("one L3 cache group")));
    }

    #[test]
    fn symmetric_groups_report_unavailable() {
        let sys = FakeSys::new("symmetric");
        sys.cpu();
        sys.set_online("0-15");
        for cpu in 0..16u32 {
            sys.topology(cpu, 0, cpu as i64, &format!("{cpu}"));
            let shared = if cpu < 8 { "0-7" } else { "8-15" };
            sys.l3(cpu, 3, "32M", shared);
        }
        let all = CpuSet::from_list("0-15").unwrap();
        let topology =
            detect_topology_with(&sys.root, Some(all), None, Some("AuthenticAMD".into()));
        let resolution = resolve(SchedPolicy::Standard, &topology, 6);
        assert!(matches!(resolution.state, SchedState::Unsupported { .. }));
        assert!(resolution
            .notes
            .iter()
            .any(|note| note.contains("same size")));
    }

    #[test]
    fn masks_above_cpu_63_are_rejected_instead_of_truncated() {
        let sys = FakeSys::new("high");
        sys.cpu();
        sys.set_online("64-71");
        for cpu in 64..72u32 {
            sys.topology(cpu, 0, cpu as i64, &format!("{cpu}"));
            if cpu < 68 {
                sys.l3(cpu, 3, "32M", "64-67");
            } else {
                sys.l3(cpu, 3, "96M", "68-71");
            }
        }
        let all = CpuSet::from_list("64-71").unwrap();
        let topology =
            detect_topology_with(&sys.root, Some(all), None, Some("AuthenticAMD".into()));
        let resolution = resolve(SchedPolicy::CacheRich, &topology, 2);
        assert!(matches!(resolution.state, SchedState::Unsupported { .. }));
        assert!(resolution
            .notes
            .iter()
            .any(|note| note.contains("not truncated")));
    }

    #[test]
    fn default_policy_generates_no_mask() {
        let sys = FakeSys::new("default");
        let topology = sys.x3d_like();
        let resolution = resolve(SchedPolicy::Default, &topology, 6);
        assert_eq!(resolution.state, SchedState::Default);
        assert!(resolution.mask().is_none());
    }

    #[test]
    fn ini_sched_reads_override_and_affinity() {
        let root = std::env::temp_dir().join(format!("xc2-sched-ini-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("nxrt.ini");
        fs::write(
            &path,
            "[sched]\nhost_cpus = fe00fe\naffinity = strict\nconsole_cores = 0\n",
        )
        .unwrap();
        let ini = read_ini_sched(&path).unwrap();
        assert_eq!(ini.host_cpus.as_deref(), Some("fe00fe"));
        assert_eq!(ini.affinity.as_deref(), Some("strict"));
        assert_eq!(ini.console_cores, Some(false));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn policy_ids_round_trip() {
        for policy in SchedPolicy::ALL {
            assert_eq!(SchedPolicy::parse(policy.id()), policy);
            assert!(!policy.label().is_empty());
            assert!(!policy.description().is_empty());
        }
        assert_eq!(SchedPolicy::parse("bogus"), SchedPolicy::Default);
    }

    #[test]
    fn cache_size_suffixes_parse() {
        assert_eq!(parse_size("96M"), Some(96 * 1024 * 1024));
        assert_eq!(parse_size("32768K"), Some(32768 * 1024));
        assert_eq!(parse_size("1G"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_size("512"), Some(512));
        assert_eq!(parse_size("bogus"), None);
    }

    #[test]
    fn plan_injection_is_the_generated_mask_and_names_the_effective_policy() {
        let sys = FakeSys::new("plan-inject");
        let topology = sys.x3d_like();
        let mut env = BTreeMap::new();
        let mut notes = Vec::new();
        let resolution = apply_to_plan_with(
            &mut env,
            &mut notes,
            &IniSched::default(),
            SchedPolicy::CacheRich,
            false,
            &topology,
        );
        assert!(matches!(resolution.state, SchedState::Mask { .. }));
        assert_eq!(env.get(HOST_CPUS_ENV).map(String::as_str), Some("fe00fe"));
        assert!(notes.iter().any(|note| note.contains("soft affinity")));
        assert!(notes.iter().any(|note| note.contains("host_cpus fe00fe")));
    }

    #[test]
    fn plan_injection_never_replaces_an_advanced_override() {
        let sys = FakeSys::new("plan-override");
        let topology = sys.x3d_like();
        let ini = IniSched {
            host_cpus: Some("5".into()),
            ..IniSched::default()
        };
        let mut env = BTreeMap::new();
        let mut notes = Vec::new();
        let resolution = apply_to_plan_with(
            &mut env,
            &mut notes,
            &ini,
            SchedPolicy::CacheRich,
            false,
            &topology,
        );
        assert!(matches!(resolution.state, SchedState::Overridden { .. }));
        assert!(!env.contains_key(HOST_CPUS_ENV));
        assert!(notes.iter().any(|note| note.contains("advanced override")));

        let mut env = BTreeMap::from([(HOST_CPUS_ENV.to_string(), "ff".to_string())]);
        let mut notes = Vec::new();
        let resolution = apply_to_plan_with(
            &mut env,
            &mut notes,
            &IniSched::default(),
            SchedPolicy::Standard,
            false,
            &topology,
        );
        assert!(matches!(resolution.state, SchedState::Overridden { .. }));
        assert_eq!(env.get(HOST_CPUS_ENV).map(String::as_str), Some("ff"));
    }

    #[test]
    fn default_policy_and_disabled_console_model_are_reported_without_a_mask() {
        let sys = FakeSys::new("plan-default");
        let topology = sys.x3d_like();
        let mut env = BTreeMap::new();
        let mut notes = Vec::new();
        let resolution = apply_to_plan_with(
            &mut env,
            &mut notes,
            &IniSched::default(),
            SchedPolicy::Default,
            false,
            &topology,
        );
        assert_eq!(resolution.state, SchedState::Default);
        assert!(!env.contains_key(HOST_CPUS_ENV));
        assert!(notes.iter().any(|note| note.contains("automatic pool")));

        let ini = IniSched {
            console_cores: Some(false),
            ..IniSched::default()
        };
        let resolution = apply_to_plan_with(
            &mut env,
            &mut notes,
            &ini,
            SchedPolicy::Default,
            false,
            &topology,
        );
        // Default scheduling does not depend on the console core model.
        assert_eq!(resolution.state, SchedState::Default);

        let resolution = apply_to_plan_with(
            &mut env,
            &mut notes,
            &ini,
            SchedPolicy::CacheRich,
            false,
            &topology,
        );
        assert!(matches!(resolution.state, SchedState::Unsupported { .. }));
        assert!(!env.contains_key(HOST_CPUS_ENV));
    }

    #[test]
    fn group_bytes_are_exposed_for_the_ui() {
        let sys = FakeSys::new("bytes");
        let topology = sys.x3d_like();
        assert!(group_bytes(&topology, 0) > group_bytes(&topology, 1));
    }
}
