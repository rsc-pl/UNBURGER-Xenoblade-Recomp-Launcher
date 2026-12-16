// SPDX-License-Identifier: GPL-3.0-or-later
//! Host CPU topology probing and Windows scheduler resolution.
//!
//! The shared [`crate::sched`] types and AMD asymmetric-L3 selection logic are reused unchanged.
//! Windows feeds `GetLogicalProcessorInformationEx` cores, L3 caches and processor groups into the
//! same [`Topology`]; a host with more than one active processor group, or a selected mask that
//! needs CPU 64 or above, is reported as explicitly unsupported and never truncated.

#[cfg(not(windows))]
use std::path::Path;

use crate::sched::{self, SchedPolicy, SchedResolution, SchedState, Topology};

/// Resolve a scheduling policy with Windows host constraints applied.
///
/// `processor_groups` is the number of active Windows processor groups (1 on Linux). A
/// non-default policy on a multi-group host is unsupported because the runtime mask covers only
/// group 0 and processors 0-63.
pub fn resolve_for_host(
    policy: SchedPolicy,
    topology: &Topology,
    min_cpus: usize,
    processor_groups: u32,
) -> SchedResolution {
    if policy != SchedPolicy::Default && processor_groups > 1 {
        let reason = format!(
            "multiple processor groups are present ({processor_groups}); the single host_cpus mask covers group 0 only"
        );
        return SchedResolution {
            policy,
            state: SchedState::Unsupported {
                reason: reason.clone(),
            },
            notes: vec![format!("selection unavailable: {reason}")],
        };
    }
    sched::resolve(policy, topology, min_cpus)
}

/// Probe the current host topology.
pub fn probe_host() -> Topology {
    #[cfg(windows)]
    {
        windows_probe::probe()
    }
    #[cfg(not(windows))]
    {
        sched::detect_topology(Path::new(sched::SYSFS_ROOT))
    }
}

/// Number of active processor groups on the host (1 on Linux).
pub fn active_processor_groups() -> u32 {
    #[cfg(windows)]
    {
        windows_probe::active_groups()
    }
    #[cfg(not(windows))]
    {
        1
    }
}

#[cfg(windows)]
mod windows_probe {
    use super::Topology;
    use crate::sched::{CacheGroup, CoreInfo, CpuSet};

    const RELATION_PROCESSOR_CORE: u32 = 0;
    const RELATION_CACHE: u32 = 2;
    const RELATION_PROCESSOR_GROUP: u32 = 4;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLogicalProcessorInformationEx(
            relationship: u32,
            buffer: *mut u8,
            returned_length: *mut u32,
        ) -> i32;
        fn GetProcessAffinityMask(
            process: isize,
            process_affinity: *mut usize,
            system_affinity: *mut usize,
        ) -> i32;
        fn GetCurrentProcess() -> isize;
    }

    fn logical_info(relationship: u32) -> Option<Vec<u8>> {
        let mut length = 0_u32;
        unsafe {
            GetLogicalProcessorInformationEx(relationship, std::ptr::null_mut(), &mut length);
        }
        if length == 0 {
            return None;
        }
        let mut buffer = vec![0_u8; length as usize];
        let ok = unsafe {
            GetLogicalProcessorInformationEx(relationship, buffer.as_mut_ptr(), &mut length)
        };
        if ok == 0 {
            return None;
        }
        buffer.truncate(length as usize);
        Some(buffer)
    }

    fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
        let slice = bytes.get(offset..offset + 2)?;
        Some(u16::from_le_bytes([slice[0], slice[1]]))
    }

    fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
        let slice = bytes.get(offset..offset + 4)?;
        Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn read_usize(bytes: &[u8], offset: usize) -> Option<usize> {
        let slice = bytes.get(offset..offset + 8)?;
        Some(usize::from_le_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ]))
    }

    fn add_mask(cpus: &mut CpuSet, mask: usize, group: u16) {
        for bit in 0..64_u32 {
            if mask & (1_usize << bit) != 0 {
                let cpu = group as u32 * 64 + bit;
                if cpu < 1024 {
                    cpus.insert(cpu);
                }
            }
        }
    }

    fn cpu_vendor() -> Option<String> {
        #[cfg(target_arch = "x86_64")]
        {
            // CPUID leaf 0 is available on every x86-64 processor.
            let result = core::arch::x86_64::__cpuid(0);
            let mut bytes = Vec::with_capacity(12);
            bytes.extend_from_slice(&result.ebx.to_le_bytes());
            bytes.extend_from_slice(&result.edx.to_le_bytes());
            bytes.extend_from_slice(&result.ecx.to_le_bytes());
            return Some(String::from_utf8_lossy(&bytes).trim().to_string());
        }
        #[allow(unreachable_code)]
        None
    }

    fn records(bytes: &[u8], relationship: u32) -> Vec<&[u8]> {
        let mut out = Vec::new();
        let mut offset = 0_usize;
        while offset + 8 <= bytes.len() {
            let kind = read_u32(bytes, offset).unwrap_or(0);
            let size = read_u32(bytes, offset + 4).unwrap_or(0) as usize;
            if size < 8 || offset + size > bytes.len() {
                break;
            }
            if kind == relationship {
                out.push(&bytes[offset + 8..offset + size]);
            }
            offset += size;
        }
        out
    }

    pub(super) fn active_groups() -> u32 {
        let Some(groups) = logical_info(RELATION_PROCESSOR_GROUP) else {
            return 1;
        };
        for record in records(&groups, RELATION_PROCESSOR_GROUP) {
            if let Some(count) = read_u16(record, 2) {
                return count.max(1) as u32;
            }
        }
        1
    }

    pub(super) fn probe() -> Topology {
        let mut notes = Vec::new();
        let groups = active_groups();
        if groups > 1 {
            notes.push(format!(
                "{groups} active processor groups are present; the host_cpus mask covers group 0 CPUs 0-63 only"
            ));
        }
        let mut online = CpuSet::default();
        let mut cores = Vec::new();
        if let Some(core_info) = logical_info(RELATION_PROCESSOR_CORE) {
            for (index, record) in records(&core_info, RELATION_PROCESSOR_CORE)
                .into_iter()
                .enumerate()
            {
                let group_count = read_u16(record, 22).unwrap_or(0);
                let mut core_cpus = CpuSet::default();
                for group_index in 0..group_count as usize {
                    let base = 24 + group_index * 16;
                    let Some(mask) = read_usize(record, base) else {
                        break;
                    };
                    let group = read_u16(record, base + 8).unwrap_or(0);
                    add_mask(&mut core_cpus, mask, group);
                    add_mask(&mut online, mask, group);
                }
                if !core_cpus.is_empty() {
                    cores.push(CoreInfo {
                        package_id: 0,
                        core_id: index as i64,
                        cpus: core_cpus,
                    });
                }
            }
        }
        let mut l3_groups = Vec::new();
        if let Some(cache_info) = logical_info(RELATION_CACHE) {
            for record in records(&cache_info, RELATION_CACHE) {
                let level = record.first().copied().unwrap_or(0);
                let cache_type = read_u32(record, 8).unwrap_or(0);
                if level != 3 || cache_type != 3 {
                    continue;
                }
                let size = read_u32(record, 4).unwrap_or(0) as u64;
                let mut cpus = CpuSet::default();
                if let Some(mask) = read_usize(record, 32) {
                    let group = read_u16(record, 40).unwrap_or(0);
                    add_mask(&mut cpus, mask, group);
                }
                if !cpus.is_empty() {
                    l3_groups.push(CacheGroup {
                        size_bytes: size,
                        cpus,
                    });
                }
            }
        }
        let mut process_mask = 0_usize;
        let mut system_mask = 0_usize;
        let mut affinity = CpuSet::default();
        let ok = unsafe {
            GetProcessAffinityMask(GetCurrentProcess(), &mut process_mask, &mut system_mask)
        };
        if ok != 0 {
            add_mask(&mut affinity, process_mask, 0);
        } else {
            affinity = online.clone();
            notes.push("process affinity could not be read; the online CPU set was used".into());
        }
        let allowed = online.intersection(&affinity);
        Topology {
            online,
            affinity,
            cpuset: None,
            allowed,
            cores,
            l3_groups,
            vendor: cpu_vendor(),
            notes,
        }
    }
}
