// SPDX-License-Identifier: GPL-3.0-or-later
//! Upscaler acquisition and the native Linux DLSS state.
//!
//! The backend decides what is useful:
//!
//! * Proton DLSS: one official NVIDIA Streamline SDK ZIP, SHA-256 verified, only the runtime DLLs
//!   and licence texts are kept in `<game>/upscalers/streamline/`.
//! * Proton FSR: five official GPUOpen FidelityFX files, each SHA-256 verified, installed flat
//!   into `<game>/upscalers/fsr3/`.
//! * Native Linux DLSS: the official NVIDIA NGX Vulkan runtime library goes to
//!   `<game>/upscalers/ngx/`, and the matching headers plus loader archive go to the managed
//!   per-user SDK directory the runtime build reads.
//! * Native Linux FSR: the runtime already contains the FidelityFX SPIR-V shaders; there is
//!   nothing to download and the Windows DLLs do not apply.
//!
//! Downloads go through [`HttpTransport`], so `cargo test` never opens a socket. The background
//! [`UpscalerSession`] owns progress and cancel; the GUI only polls its snapshot. A running game
//! blocks a download. Nothing is installed before its SHA-256 matches. NVIDIA and AMD publish the
//! files and their licences; the launcher neither bundles nor redistributes them.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use sha2::{Digest, Sha256};

use crate::backend::BackendId;
use crate::proton_manager::http::{DownloadControl, DownloadOutcome, HttpTransport};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpscalerKind {
    /// Windows/Proton DLSS: the NVIDIA Streamline runtime DLLs.
    Dlss,
    /// Windows/Proton FSR: the AMD FidelityFX runtime DLLs.
    Fsr,
    /// Native Linux DLSS: the NVIDIA NGX Vulkan runtime library.
    Ngx,
    /// Native Linux DLSS build input: NGX headers and the loader archive.
    NgxSdk,
}

impl UpscalerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            UpscalerKind::Dlss => "dlss",
            UpscalerKind::Fsr => "fsr",
            UpscalerKind::Ngx => "ngx",
            UpscalerKind::NgxSdk => "ngx-sdk",
        }
    }

    pub fn destination(self, game_dir: &Path) -> PathBuf {
        match self {
            UpscalerKind::Dlss => game_dir.join("upscalers").join("streamline"),
            UpscalerKind::Fsr => game_dir.join("upscalers").join("fsr3"),
            UpscalerKind::Ngx => game_dir.join("upscalers").join("ngx"),
            UpscalerKind::NgxSdk => {
                ngx_sdk_dir().unwrap_or_else(|| game_dir.join("upscalers").join("ngx-sdk"))
            }
        }
    }
}

/// What a backend can use. Native Linux runs NGX and the embedded FSR shaders; Proton runs the
/// Windows Streamline and FidelityFX DLLs. The two sets are not interchangeable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpscalerRoute {
    pub windows_dlss: bool,
    pub windows_fsr: bool,
    pub native_ngx: bool,
    pub native_fsr_embedded: bool,
}

pub fn route(backend: BackendId) -> UpscalerRoute {
    match backend {
        BackendId::NativeLinux => UpscalerRoute {
            windows_dlss: false,
            windows_fsr: false,
            native_ngx: true,
            native_fsr_embedded: true,
        },
        BackendId::Proton => UpscalerRoute {
            windows_dlss: true,
            windows_fsr: true,
            native_ngx: false,
            native_fsr_embedded: false,
        },
        // The native Windows PE runs on a Windows host, so it uses the Windows Streamline and
        // FidelityFX DLLs rather than the Linux NGX path.
        BackendId::NativeWindows => UpscalerRoute {
            windows_dlss: true,
            windows_fsr: true,
            native_ngx: false,
            native_fsr_embedded: false,
        },
    }
}

/// The per-user directory the native build reads the NGX SDK from. It lives outside the checkout
/// and the AppImage mount, so a read-only package can still build and relink the runtime.
pub fn managed_ngx_sdk_dir() -> Option<PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        })?;
    Some(cache.join("xenoblade-launcher").join("ngx-sdk"))
}

/// The SDK directory in the order the build script uses it: an explicit `NXRT_NGX_SDK_DIR`, then
/// the managed per-user cache.
pub fn ngx_sdk_dir() -> Option<PathBuf> {
    std::env::var_os("NXRT_NGX_SDK_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(managed_ngx_sdk_dir)
}

/// True when both files the build needs (the Vulkan header and the loader archive) are present.
pub fn ngx_sdk_ready() -> bool {
    ngx_sdk_dir().is_some_and(|dir| {
        dir.join("include").join("nvsdk_ngx_vk.h").is_file()
            && dir.join("lib").join("libnvsdk_ngx.a").is_file()
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadAsset {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadManifest {
    pub kind: String,
    pub version: String,
    pub repo_url: String,
    pub total_bytes: u64,
    pub license: String,
    pub assets: Vec<DownloadAsset>,
}

fn asset(name: &str, url: &str, size: u64, sha256: &str) -> DownloadAsset {
    DownloadAsset {
        name: name.into(),
        url: url.into(),
        size,
        sha256: sha256.into(),
    }
}

/// Official manifests, byte-for-byte from upstream v0.3.6 (`streamline.rs`, `fsr.rs`).
pub fn manifest(kind: UpscalerKind) -> DownloadManifest {
    match kind {
        UpscalerKind::Dlss => DownloadManifest {
            kind: "dlss".into(),
            version: "2.14.16".into(),
            repo_url: "https://github.com/NVIDIA-RTX/Streamline/releases/tag/v2.14.16".into(),
            total_bytes: 276_016_170,
            license: "NVIDIA RTX SDKs License + MIT".into(),
            assets: vec![asset(
                "streamline-sdk-v2.14.16.zip",
                "https://github.com/NVIDIA-RTX/Streamline/releases/download/v2.14.16/streamline-sdk-v2.14.16.zip",
                276_016_170,
                "32041e51db0cab709a271b72a352281b690c2abbd669a827809401a5dd23956b",
            )],
        },
        UpscalerKind::Fsr => DownloadManifest {
            kind: "fsr".into(),
            version: "2.4.0 / 1.1.4".into(),
            repo_url: "https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK".into(),
            total_bytes: 45_574_197,
            license: "AMD FidelityFX SDK Binary EULA (v2.4.0) + MIT (v1.1.4)".into(),
            assets: vec![
                asset(
                    "amd_fidelityfx_loader_vk.dll",
                    "https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/v2.4.0/Kits/FidelityFX/signedbin/amd_fidelityfx_loader_vk.dll",
                    39_184,
                    "38a56a01fb3565c0757d9f5c1e4e69de4b65e5f2e5769b323b200dc1f142bab9",
                ),
                asset(
                    "amd_fidelityfx_upscaler_vk.dll",
                    "https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/v2.4.0/Kits/FidelityFX/signedbin/amd_fidelityfx_upscaler_vk.dll",
                    36_135_696,
                    "4a7e895af6e0b615d40a84d59eb8c2b1054ad91cdd0c739567940270d51bdab7",
                ),
                asset(
                    "license-FidelityFX-v2.4.0.md",
                    "https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/v2.4.0/Kits/FidelityFX/docs/license.md",
                    65_770,
                    "32357259b965d6a8001e9e508ba60eda6034027c5923a7d226ffbaff813c2bfb",
                ),
                asset(
                    "amd_fidelityfx_vk.dll",
                    "https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/v1.1.4/PrebuiltSignedDLL/amd_fidelityfx_vk.dll",
                    9_332_432,
                    "a1624cc4238fef046f30c4d80ce3f47be63fc5f5373f49e3ee9edb9960f54c78",
                ),
                asset(
                    "LICENSE-FidelityFX-v1.1.4.txt",
                    "https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/v1.1.4/LICENSE.txt",
                    1_115,
                    "82cf74fc23885107c7f69249ac3f1dac55898ff68320eb2c753984cae6b2d78a",
                ),
            ],
        },
        UpscalerKind::Ngx => DownloadManifest {
            kind: "ngx".into(),
            version: "310.9.16".into(),
            repo_url: "https://github.com/NVIDIA/DLSS/releases/tag/v310.9.16".into(),
            total_bytes: 59_508_564,
            license: "NVIDIA RTX SDKs License".into(),
            assets: vec![
                asset(
                    "libnvidia-ngx-dlss.so.310.9.16",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/lib/Linux_x86_64/rel/libnvidia-ngx-dlss.so.310.9.16",
                    59_481_944,
                    "30982c937afed85c96b8d313323de9a650a2eec6de1bb0f714b21750f4ce98f6",
                ),
                asset(
                    "LICENSE-NVIDIA-RTX-SDKs.txt",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/LICENSE.txt",
                    26_620,
                    "d4216e39ebef5f9b50a6712ebb37beeb5379862a67733a9999c651f21592aaf0",
                ),
            ],
        },
        UpscalerKind::NgxSdk => DownloadManifest {
            kind: "ngx-sdk".into(),
            version: "310.9.16".into(),
            repo_url: "https://github.com/NVIDIA/DLSS/releases/tag/v310.9.16".into(),
            total_bytes: 568_698,
            license: "NVIDIA RTX SDKs License".into(),
            assets: vec![
                asset(
                    "nvsdk_ngx.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx.h",
                    40_289,
                    "dc38e7467cf415379c9d12ae1b6e4a494c453ed92720fb53e92aecb523e7b848",
                ),
                asset(
                    "nvsdk_ngx_defs.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_defs.h",
                    44_313,
                    "ea23f33497cd274860d1c25a97644fce807dcb0037c594547203343103fad03e",
                ),
                asset(
                    "nvsdk_ngx_defs_dlssd.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_defs_dlssd.h",
                    14_693,
                    "2e97fe1595b1334f71b51724f2cb67496e8c296a7a2eec5606da53055882e716",
                ),
                asset(
                    "nvsdk_ngx_defs_dlssg.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_defs_dlssg.h",
                    23_208,
                    "c29765ab9e0125f9d724ae9811cc2abe03738d17486ec8eee80d78a1504549e1",
                ),
                asset(
                    "nvsdk_ngx_defs_vk.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_defs_vk.h",
                    3_196,
                    "0a24d0861ace7d6b9362a67b7f08bea1b33ea123c5ce730b19133de8a891d031",
                ),
                asset(
                    "nvsdk_ngx_helpers.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_helpers.h",
                    5_317,
                    "5bcbadfe7478b802cf6d3aca4dc5ddd7d0889b99726e69c63f9e9bd555f44471",
                ),
                asset(
                    "nvsdk_ngx_helpers_cuda.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_helpers_cuda.h",
                    3_593,
                    "f2851a76107bdf4fbcb7b261f3c35573c312d8ecb4bc18fb02d9e2cec7705042",
                ),
                asset(
                    "nvsdk_ngx_helpers_d3d.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_helpers_d3d.h",
                    31_976,
                    "ec75224f36ed6580baaf250fa83620405ad81a1d98c2c436654a0c9cf6a6b8ba",
                ),
                asset(
                    "nvsdk_ngx_helpers_dlssd.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_helpers_dlssd.h",
                    732,
                    "a25fdda925b479dfe869593aeba311ef08793da54e0391f2fe2fe756cbef5532",
                ),
                asset(
                    "nvsdk_ngx_helpers_dlssd_cuda.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_helpers_dlssd_cuda.h",
                    29_175,
                    "7e35cde214d905346a487b9a28c05d35e1c55b480e237fe3de69580a7e332730",
                ),
                asset(
                    "nvsdk_ngx_helpers_dlssd_d3d.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_helpers_dlssd_d3d.h",
                    72_668,
                    "6df9d02c6f47feee3afc8d12340a9f554a7ddce4ddacb1b6a13a42b26c2c6293",
                ),
                asset(
                    "nvsdk_ngx_helpers_dlssd_vk.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_helpers_dlssd_vk.h",
                    38_337,
                    "11df8fbda532a97fe867c8ef2b40058b49b7898183710f3468e55b1eedb8f40b",
                ),
                asset(
                    "nvsdk_ngx_helpers_dlssg.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_helpers_dlssg.h",
                    732,
                    "6881d21419c40c78ec948b326902ece09fc112b0223144d51c4905f3fced7a1f",
                ),
                asset(
                    "nvsdk_ngx_helpers_dlssg_d3d.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_helpers_dlssg_d3d.h",
                    17_445,
                    "6335ebcb95de39a361e87fe0257d6ce0723e5d8deaa15db3b35afacf2b3f4220",
                ),
                asset(
                    "nvsdk_ngx_helpers_dlssg_vk.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_helpers_dlssg_vk.h",
                    17_077,
                    "b371d90b9f4372b9a415e68a0afbdc2f31b7b552e219a9637d848749bc965316",
                ),
                asset(
                    "nvsdk_ngx_helpers_vk.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_helpers_vk.h",
                    19_720,
                    "c192bff72138f12f770db48e12c1d8f712dfc81ea0e8e055ebb27d8dd1b31623",
                ),
                asset(
                    "nvsdk_ngx_loader.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_loader.h",
                    13_252,
                    "abdf5f66a692620538357d29fdf78e3e2a677ee8140b7a638962ecb766585e75",
                ),
                asset(
                    "nvsdk_ngx_params.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_params.h",
                    7_744,
                    "943bc8cc5cdae03b6303016fbad3183636f2335ae27a2d18776798c3b4efabbc",
                ),
                asset(
                    "nvsdk_ngx_params_dlssd.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_params_dlssd.h",
                    1_199,
                    "d41e3ba8f1d72583b55273092c99bf426dc4a0d46de827229e25d5b1325a370e",
                ),
                asset(
                    "nvsdk_ngx_params_dlssg.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_params_dlssg.h",
                    6_137,
                    "c24fa5aa68ffa2808c828b75cfa32843f1606f80a145f84055ac450d7e6c74ad",
                ),
                asset(
                    "nvsdk_ngx_standalone_common.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_standalone_common.h",
                    12_985,
                    "38413c3338b0aea0202c07da95d426bfee7080a42913823fa2d9dd585b087b53",
                ),
                asset(
                    "nvsdk_ngx_standalone_cuda.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_standalone_cuda.h",
                    10_906,
                    "b23436ed5040051ac8e81554c9af080f2463c941435bbc3b82222e5431a09499",
                ),
                asset(
                    "nvsdk_ngx_vk.h",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/include/nvsdk_ngx_vk.h",
                    38_382,
                    "2d364ce7132881eb669e9498fd570d74cba563b1fbebc82c235f8e1ad2dd8b6d",
                ),
                asset(
                    "libnvsdk_ngx.a",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/lib/Linux_x86_64/libnvsdk_ngx.a",
                    89_002,
                    "d3c50bb0d9624fc35e502a8e929b8fc1e2b505017ebdb84c0d5b627e11a235df",
                ),
                asset(
                    "LICENSE-NVIDIA-RTX-SDKs.txt",
                    "https://raw.githubusercontent.com/NVIDIA/DLSS/9981c6350dc58c0ce21f024fd65e31e851c31689/LICENSE.txt",
                    26_620,
                    "d4216e39ebef5f9b50a6712ebb37beeb5379862a67733a9999c651f21592aaf0",
                ),
            ],
        },
    }
}

/// Files taken from the Streamline ZIP (flat into `upscalers/streamline/`).
pub const DLSS_FILES: [&str; 13] = [
    "bin/x64/sl.interposer.dll",
    "bin/x64/sl.common.dll",
    "bin/x64/sl.dlss.dll",
    "bin/x64/nvngx_dlss.dll",
    "bin/x64/sl.dlss_g.dll",
    "bin/x64/nvngx_dlssg.dll",
    "bin/x64/sl.reflex.dll",
    "bin/x64/sl.pcl.dll",
    "bin/x64/NvLowLatencyVk.dll",
    "bin/x64/nvngx_dlss.license.txt",
    "bin/x64/reflex.license.txt",
    "license.txt",
    "3rd-party-licenses.md",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeatureFiles {
    pub found: bool,
    /// The folder that makes the feature usable, or which files are missing and where.
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpscalerFiles {
    pub fsr_upscaling: FeatureFiles,
    pub fsr_framegen: FeatureFiles,
    pub dlss: FeatureFiles,
    pub dlss_framegen: FeatureFiles,
}

fn upscaler_dirs(setting: &Path, sub: &str, game_dir: &Path, exe_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !setting.as_os_str().is_empty() {
        out.push(if setting.is_file() {
            setting
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| setting.to_path_buf())
        } else {
            setting.to_path_buf()
        });
    }
    for base in [exe_dir.to_path_buf(), game_dir.to_path_buf()] {
        let dir = base.join("upscalers").join(sub);
        if !out.contains(&dir) {
            out.push(dir);
        }
    }
    out
}

fn files_in(dirs: &[PathBuf], sets: &[&[&str]], what: &str) -> FeatureFiles {
    for dir in dirs {
        for set in sets {
            if set.iter().all(|name| dir.join(name).is_file()) {
                return FeatureFiles {
                    found: true,
                    detail: dir.display().to_string(),
                };
            }
        }
    }
    for dir in dirs {
        let set = sets[0];
        let have: Vec<&str> = set
            .iter()
            .copied()
            .filter(|name| dir.join(name).is_file())
            .collect();
        if !have.is_empty() {
            let missing: Vec<&str> = set
                .iter()
                .copied()
                .filter(|name| !dir.join(name).is_file())
                .collect();
            return FeatureFiles {
                found: false,
                detail: format!("{} lacks {}", dir.display(), missing.join(", ")),
            };
        }
    }
    FeatureFiles {
        found: false,
        detail: format!(
            "{what} not found in {}",
            dirs.iter()
                .map(|dir| dir.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

const DLSS_SET: [&str; 4] = [
    "sl.interposer.dll",
    "sl.common.dll",
    "sl.dlss.dll",
    "nvngx_dlss.dll",
];
const DLSS_G_SET: [&str; 9] = [
    "sl.interposer.dll",
    "sl.common.dll",
    "sl.dlss.dll",
    "nvngx_dlss.dll",
    "sl.dlss_g.dll",
    "sl.reflex.dll",
    "sl.pcl.dll",
    "nvngx_dlssg.dll",
    "NvLowLatencyVk.dll",
];

/// Read-only "files found" status, mirroring upstream `upscaler_files`.
pub fn files_status(
    game_dir: &Path,
    exe_dir: &Path,
    fsr_setting: &Path,
    dlss_setting: &Path,
) -> UpscalerFiles {
    let mut fsr = upscaler_dirs(fsr_setting, "fsr3", game_dir, exe_dir);
    for dir in upscaler_dirs(fsr_setting, "fsr", game_dir, exe_dir) {
        if !fsr.contains(&dir) {
            fsr.push(dir);
        }
    }
    let streamline = upscaler_dirs(dlss_setting, "streamline", game_dir, exe_dir);
    let dlss_dirs = if !dlss_setting.as_os_str().is_empty() {
        streamline[..1].to_vec()
    } else {
        streamline
            .iter()
            .find(|dir| dir.join("sl.interposer.dll").is_file())
            .cloned()
            .map(|dir| vec![dir])
            .unwrap_or_else(|| streamline.clone())
    };
    UpscalerFiles {
        fsr_upscaling: files_in(
            &fsr,
            &[&["amd_fidelityfx_upscaler_vk.dll"]],
            "amd_fidelityfx_upscaler_vk.dll",
        ),
        fsr_framegen: files_in(
            &fsr,
            &[&["amd_fidelityfx_vk.dll"]],
            "amd_fidelityfx_vk.dll (FidelityFX SDK v1.1.4)",
        ),
        dlss: files_in(&dlss_dirs, &[&DLSS_SET], "the Streamline files"),
        dlss_framegen: files_in(
            &dlss_dirs,
            &[&DLSS_FRAMEGEN_SET],
            "the Streamline frame generation files",
        ),
    }
}

const DLSS_FRAMEGEN_SET: [&str; 9] = DLSS_G_SET;

/// Whether the prepared native runtime was compiled with the NGX Vulkan path. A downloaded
/// library alone does not enable DLSS: the graphics archive has to contain the NGX implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NgxBuildState {
    /// No runtime build tree exists yet; Setup has not prepared one.
    NotBuilt,
    /// A build exists, but its graphics archive was compiled without `NXRT_HAVE_NGX_LINUX`.
    WithoutNgx,
    /// The graphics archive was compiled with the NGX path.
    WithNgx,
}

pub fn ngx_build_state(build_dir: Option<&Path>) -> NgxBuildState {
    let Some(build) = build_dir else {
        return NgxBuildState::NotBuilt;
    };
    let ninja = build.join("build.ninja");
    if !ninja.is_file() {
        return NgxBuildState::NotBuilt;
    }
    match fs::read_to_string(&ninja) {
        Ok(text) if text.contains("NXRT_HAVE_NGX_LINUX=1") => NgxBuildState::WithNgx,
        _ => NgxBuildState::WithoutNgx,
    }
}

/// Whether a prepared runtime has to be rebuilt before it can reuse its executable. Installing
/// the SDK after the last link leaves the archives configured without NGX; the closure alone
/// would still match, so the link step has to run again. It reuses the lift and shader cache.
pub fn ngx_rebuild_required(build_dir: Option<&Path>) -> bool {
    let sdk_ready = ngx_sdk_ready();
    let build = ngx_build_state(build_dir);
    ngx_rebuild_required_from(sdk_ready, build)
        // A configure marker newer than the graphics archive means the build that was supposed
        // to consume the SDK did not finish. Reusing the executable would claim a capability it
        // does not contain, so the retry runs the link step instead of skipping it.
        || (sdk_ready
            && build == NgxBuildState::WithNgx
            && build_dir.is_some_and(ngx_build_incomplete))
}

fn ngx_build_incomplete(build: &Path) -> bool {
    let modified = |path: &Path| fs::metadata(path).and_then(|meta| meta.modified()).ok();
    ngx_build_incomplete_at(
        modified(&build.join(".nxrt-ngx-sdk")),
        modified(&build.join("libnxrt_gfx.a")),
    )
}

fn ngx_build_incomplete_at(
    stamp: Option<std::time::SystemTime>,
    archive: Option<std::time::SystemTime>,
) -> bool {
    match (stamp, archive) {
        (Some(stamp), Some(archive)) => archive < stamp,
        (Some(_), None) => true,
        _ => false,
    }
}

/// The static NGX archive the boot link consumes. Present only when the prepared build has the
/// NGX path and the SDK is installed; the link closure hashes it so a changed SDK forces one
/// relink instead of leaving an executable linked against an older loader.
pub fn ngx_link_archive(build_dir: Option<&Path>) -> Option<PathBuf> {
    ngx_link_archive_in(build_dir, ngx_sdk_dir().as_deref())
}

/// [`ngx_link_archive`] with the SDK directory explicit, so the rule can be tested without
/// reading the host's environment.
pub fn ngx_link_archive_in(build_dir: Option<&Path>, sdk_dir: Option<&Path>) -> Option<PathBuf> {
    if ngx_build_state(build_dir) != NgxBuildState::WithNgx {
        return None;
    }
    let archive = sdk_dir?.join("lib").join("libnvsdk_ngx.a");
    archive.is_file().then_some(archive)
}

/// [`ngx_rebuild_required`] rule for the two inputs that decide an unavailable-to-available
/// change, so a test does not depend on the host's environment or managed cache.
pub fn ngx_rebuild_required_from(sdk_ready: bool, build: NgxBuildState) -> bool {
    sdk_ready && build == NgxBuildState::WithoutNgx
}

/// Model fields from `ngx-status.txt`: requested and effective hints are separate from the runtime line
/// captured as `actual_model`, which stays `unconfirmed` when no runtime line was observed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DlssRuntimeModelReport {
    pub requested_model: String,
    pub effective_model: String,
    pub mode: String,
    pub runtime: String,
    pub actual_model: String,
    pub overridden: String,
}

/// The state the runtime last reported. It is written next to the log at start-up, so the launcher
/// can separate a real driver or device refusal from files that merely exist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DlssRuntimeReport {
    Active { model: DlssRuntimeModelReport },
    Unsupported(String),
    DriverFailure(String),
}

/// Read `<install>/work/ngx-status.txt`. The runtime writes `state=`, optional `detail=` and the
/// requested/effective/actual model fields. Older files without the model fields remain valid.
pub fn read_dlss_runtime_report(path: &Path) -> Option<DlssRuntimeReport> {
    let text = fs::read_to_string(path).ok()?;
    let mut state = None;
    let mut detail = String::new();
    let mut model = DlssRuntimeModelReport::default();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("state=") {
            state = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("detail=") {
            detail = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("requested_model=") {
            model.requested_model = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("effective_model=") {
            model.effective_model = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("mode=") {
            model.mode = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("runtime=") {
            model.runtime = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("actual_model=") {
            model.actual_model = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("overridden=") {
            model.overridden = value.trim().to_string();
        }
    }
    match state.as_deref()? {
        "active" => Some(DlssRuntimeReport::Active { model }),
        "unsupported" => Some(DlssRuntimeReport::Unsupported(detail)),
        "driver_failure" => Some(DlssRuntimeReport::DriverFailure(detail)),
        _ => None,
    }
}

/// The status of native Linux DLSS. `Active` comes from the runtime, never from a file listing or
/// from the selected setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DlssSupport {
    /// The GPU or driver cannot run DLSS.
    Unsupported { detail: String },
    /// The runtime has no NGX implementation; installing a library now does not enable it.
    NotCompiled,
    /// The runtime can use NGX, but the runtime library is not installed.
    MissingFiles { searched: Vec<PathBuf> },
    /// NGX was present, but initialisation failed.
    DriverFailure { detail: String },
    /// Ready to use, but DLSS is not the selected upscaler.
    AvailableInactive { library: PathBuf },
    /// Ready and selected; the runtime initialises it at the next start.
    Selected { library: PathBuf },
    /// The runtime reported that DLSS is running.
    Active { library: Option<PathBuf> },
}

impl DlssSupport {
    pub fn label(&self) -> &'static str {
        match self {
            DlssSupport::Unsupported { .. } => "Unsupported on this GPU or driver",
            DlssSupport::NotCompiled => "Not compiled into the runtime",
            DlssSupport::MissingFiles { .. } => "Runtime library missing",
            DlssSupport::DriverFailure { .. } => "Driver initialisation failed",
            DlssSupport::AvailableInactive { .. } => "Available, not selected",
            DlssSupport::Selected { .. } => "Selected, applies at the next start",
            DlssSupport::Active { .. } => "Active",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            DlssSupport::Unsupported { detail } => detail.clone(),
            DlssSupport::NotCompiled => {
                "The prepared runtime was built without NVIDIA NGX, or no runtime has been prepared yet. Install the NGX SDK under Graphics, Upscaling, then build the runtime: Setup does this, and Rebuild runtime and relink updates an existing one without lifting the game again."
                    .into()
            }
            DlssSupport::MissingFiles { searched } => format!(
                "The runtime was built with NGX, but no libnvidia-ngx-dlss.so was found in {}.",
                searched
                    .iter()
                    .map(|dir| dir.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            DlssSupport::DriverFailure { detail } => detail.clone(),
            DlssSupport::AvailableInactive { library } => format!(
                "NGX is ready at {}. Select DLSS as the upscaler to use it. The runtime reports an unsupported GPU or a driver failure if it cannot initialise.",
                library.display()
            ),
            DlssSupport::Selected { library } => format!(
                "NGX is ready at {}. DLSS is selected and loads at the next start; the runtime reports an unsupported GPU or a driver failure if it cannot initialise.",
                library.display()
            ),
            DlssSupport::Active { library } => match library {
                Some(library) => format!("The runtime reported DLSS active with {}.", library.display()),
                None => "The runtime reported DLSS active.".into(),
            },
        }
    }

    pub fn is_usable(&self) -> bool {
        matches!(
            self,
            DlssSupport::Selected { .. } | DlssSupport::Active { .. }
        )
    }
}

fn ngx_library_in(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if name.starts_with("libnvidia-ngx-dlss.so") && path.is_file() {
            return Some(path);
        }
    }
    None
}

/// Read one `key = value` from an INI section. The launcher reads `[dlss] ngx_dir` exactly as the
/// runtime does, so a manually supplied SDK is reported instead of ignored.
fn ini_setting(path: &Path, section: &str, key: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let mut in_section = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            in_section = name.trim().eq_ignore_ascii_case(section);
            continue;
        }
        if !in_section || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case(key) {
            let value = value.trim().trim_matches('"');
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn push_unique(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if !dirs.contains(&dir) {
        dirs.push(dir);
    }
}

/// Directories searched for the NGX runtime library, in the same order the runtime uses.
pub fn ngx_runtime_dirs(game_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = ini_setting(&game_dir.join("nxrt.ini"), "dlss", "ngx_dir") {
        push_unique(&mut dirs, PathBuf::from(dir));
    }
    push_unique(&mut dirs, game_dir.join("upscalers").join("ngx"));
    if let Ok(value) = std::env::var("NXRT_NGX_RUNTIME_DIR") {
        if !value.is_empty() {
            push_unique(&mut dirs, PathBuf::from(value));
        }
    }
    if let Ok(value) = std::env::var("NXRT_NGX_SDK_DIR") {
        if !value.is_empty() {
            push_unique(&mut dirs, PathBuf::from(value).join("runtime"));
        }
    }
    // The managed SDK directory holds the headers and the static archive; no download installs a
    // DLSS runtime library there. Listing a `runtime` folder under it would report availability in
    // a directory the runtime only reads when NXRT_NGX_SDK_DIR points at it.
    dirs
}

pub fn find_ngx_library(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter().find_map(|dir| ngx_library_in(dir))
}

/// Combine the evidence instead of equating a present file with a working feature. The runtime
/// report describes the last run with DLSS selected, so it is only used while DLSS is selected;
/// otherwise switching away would keep claiming `Active` from an old process.
pub fn dlss_support_from(
    build: NgxBuildState,
    library: Option<&Path>,
    selected: bool,
    report: Option<DlssRuntimeReport>,
    searched: &[PathBuf],
) -> DlssSupport {
    // A library on disk cannot enable a runtime that was compiled without NGX, and a report from
    // an earlier run cannot outlive the library it described. Both are checked before the report
    // so the label always matches the files and the build that exist now.
    if build != NgxBuildState::WithNgx {
        return DlssSupport::NotCompiled;
    }
    let Some(library) = library else {
        return DlssSupport::MissingFiles {
            searched: searched.to_vec(),
        };
    };
    if selected {
        match report {
            Some(DlssRuntimeReport::Active { .. }) => {
                return DlssSupport::Active {
                    library: Some(library.to_path_buf()),
                }
            }
            Some(DlssRuntimeReport::Unsupported(detail)) => {
                return DlssSupport::Unsupported { detail }
            }
            Some(DlssRuntimeReport::DriverFailure(detail)) => {
                return DlssSupport::DriverFailure { detail }
            }
            None => {}
        }
        DlssSupport::Selected {
            library: library.to_path_buf(),
        }
    } else {
        DlssSupport::AvailableInactive {
            library: library.to_path_buf(),
        }
    }
}

/// The two NVIDIA components native Linux DLSS needs, and how far the current tree has got.
/// Presence here decides what the card offers; the installer re-checks every byte before it
/// skips a component.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DlssComponents {
    /// The runtime library found in a directory the runtime searches.
    pub runtime: Option<PathBuf>,
    /// The build SDK directory, when the host resolves one.
    pub sdk_dir: Option<PathBuf>,
    /// Both files the build links against are present in the SDK directory.
    pub sdk_ready: bool,
    /// What the prepared runtime archive was compiled with.
    pub build: NgxBuildState,
    /// A prepared runtime that predates the installed SDK has to be rebuilt and relinked.
    pub rebuild_required: bool,
}

impl DlssComponents {
    /// Both components are present. The primary install action still verifies their bytes.
    pub fn both_present(&self) -> bool {
        self.runtime.is_some() && self.sdk_ready
    }
}

/// Read the component and build state for an installation.
pub fn dlss_components(game_dir: &Path, build_dir: Option<&Path>) -> DlssComponents {
    DlssComponents {
        runtime: find_ngx_library(&ngx_runtime_dirs(game_dir)),
        sdk_dir: ngx_sdk_dir(),
        sdk_ready: ngx_sdk_ready(),
        build: ngx_build_state(build_dir),
        rebuild_required: ngx_rebuild_required(build_dir),
    }
}

/// Read the current native Linux DLSS state for an installation.
pub fn dlss_support(game_dir: &Path, build_dir: Option<&Path>, selected: bool) -> DlssSupport {
    let dirs = ngx_runtime_dirs(game_dir);
    let library = find_ngx_library(&dirs);
    let report = read_dlss_runtime_report(&game_dir.join("work").join("ngx-status.txt"));
    let build = ngx_build_state(build_dir);
    dlss_support_from(build, library.as_deref(), selected, report, &dirs)
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        fs::File::open(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1 << 20];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Extract the allow-listed runtime files from a Streamline ZIP. Only names that appear in
/// [`DLSS_FILES`] are written; every path is flat (`file_name`), so a crafted ZIP cannot escape.
pub fn extract_dlss_files(zip_path: &Path, destination: &Path) -> Result<usize, String> {
    let file = fs::File::open(zip_path)
        .map_err(|error| format!("cannot open {}: {error}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|error| format!("{} is not a valid ZIP: {error}", zip_path.display()))?;
    fs::create_dir_all(destination)
        .map_err(|error| format!("cannot create {}: {error}", destination.display()))?;
    let mut copied = 0;
    for name in DLSS_FILES {
        let Ok(mut entry) = archive.by_name(name) else {
            // Upstream tolerates an archive that lacks a licence/optional file; a missing runtime
            // DLL is caught by the files-found check afterwards.
            continue;
        };
        if entry.is_dir() {
            continue;
        }
        let Some(file_name) = Path::new(name).file_name() else {
            continue;
        };
        let target = destination.join(file_name);
        let mut out = fs::File::create(&target)
            .map_err(|error| format!("cannot write {}: {error}", target.display()))?;
        std::io::copy(&mut entry, &mut out)
            .map_err(|error| format!("cannot extract {name}: {error}"))?;
        copied += 1;
    }
    Ok(copied)
}

/// Download, verify and install one manifest. Used by the session and by tests with a synthetic
/// manifest/transport. Returns the number of installed files.
pub fn install_manifest(
    manifest: &DownloadManifest,
    game_dir: &Path,
    http: &dyn HttpTransport,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64, &str),
) -> Result<usize, String> {
    let destination = manifest_destination(&manifest.kind, game_dir)?;
    install_manifest_at(manifest, &destination, http, cancel, progress)
}

fn manifest_destination(kind: &str, game_dir: &Path) -> Result<PathBuf, String> {
    Ok(match kind {
        "dlss" => UpscalerKind::Dlss.destination(game_dir),
        "fsr" => UpscalerKind::Fsr.destination(game_dir),
        "ngx" => UpscalerKind::Ngx.destination(game_dir),
        "ngx-sdk" => UpscalerKind::NgxSdk.destination(game_dir),
        other => return Err(format!("unknown upscaler manifest kind {other}")),
    })
}

/// Where one manifest asset lands under an install destination. The SDK keeps headers in
/// `include/` and the static archive in `lib/`; every other component installs flat files.
fn asset_target(kind: &str, destination: &Path, name: &str) -> PathBuf {
    if kind == "ngx-sdk" && name.ends_with(".h") {
        destination.join("include").join(name)
    } else if kind == "ngx-sdk" && name.ends_with(".a") {
        destination.join("lib").join(name)
    } else {
        destination.join(name)
    }
}

/// True when every pinned asset is present with the recorded size and SHA-256. A file that
/// exists but does not match counts as not installed, so the installer fetches it again.
fn manifest_installed_at(manifest: &DownloadManifest, destination: &Path) -> bool {
    manifest.assets.iter().all(|asset| {
        let target = asset_target(&manifest.kind, destination, &asset.name);
        let size_matches = fs::metadata(&target)
            .map(|meta| asset.size == 0 || meta.len() == asset.size)
            .unwrap_or(false);
        size_matches
            && sha256_file(&target)
                .map(|actual| actual.eq_ignore_ascii_case(&asset.sha256))
                .unwrap_or(false)
    })
}

fn component_destination_in(
    kind: UpscalerKind,
    game_dir: &Path,
    sdk_dir: Option<&Path>,
) -> Option<PathBuf> {
    match kind {
        // Without a cache directory the build script cannot use an SDK, so a leftover copy in
        // the game folder does not count as installed.
        UpscalerKind::NgxSdk => sdk_dir.map(Path::to_path_buf),
        other => Some(other.destination(game_dir)),
    }
}

/// True when `kind` is installed under `game_dir` and every file matches its pinned manifest.
pub fn component_installed_in(kind: UpscalerKind, game_dir: &Path, sdk_dir: Option<&Path>) -> bool {
    component_destination_in(kind, game_dir, sdk_dir)
        .is_some_and(|destination| manifest_installed_at(&manifest(kind), &destination))
}

/// [`component_installed_in`] with the SDK directory resolved the way the build script resolves
/// it.
pub fn component_installed(kind: UpscalerKind, game_dir: &Path) -> bool {
    component_installed_in(kind, game_dir, ngx_sdk_dir().as_deref())
}

/// The components the primary `Install DLSS` action still has to fetch, runtime first. A
/// component that is installed and matches its pinned manifest is skipped.
pub fn dlss_install_plan_in(game_dir: &Path, sdk_dir: Option<&Path>) -> Vec<UpscalerKind> {
    [UpscalerKind::Ngx, UpscalerKind::NgxSdk]
        .into_iter()
        .filter(|kind| !component_installed_in(*kind, game_dir, sdk_dir))
        .collect()
}

/// [`dlss_install_plan_in`] with the SDK directory resolved from the environment.
pub fn dlss_install_plan(game_dir: &Path) -> Vec<UpscalerKind> {
    dlss_install_plan_in(game_dir, ngx_sdk_dir().as_deref())
}

/// [`install_manifest`] with an explicit destination. Tests use it so synthetic downloads never
/// land in the user's managed SDK directory.
fn install_manifest_at(
    manifest: &DownloadManifest,
    destination: &Path,
    http: &dyn HttpTransport,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64, &str),
) -> Result<usize, String> {
    let destination = destination.to_path_buf();
    let work = destination.join(".download");
    fs::create_dir_all(&work)
        .map_err(|error| format!("cannot create {}: {error}", work.display()))?;
    let total = manifest
        .total_bytes
        .max(manifest.assets.iter().map(|asset| asset.size).sum::<u64>());
    let mut base = 0_u64;
    let result = (|| -> Result<usize, String> {
        for (index, asset) in manifest.assets.iter().enumerate() {
            if cancel.load(Ordering::SeqCst) {
                return Err("Download cancelled.".into());
            }
            let part = work.join(format!("{}.part", asset.name));
            let _ = fs::remove_file(&part);
            let outcome = http.download(&asset.url, 0, &part, &mut |state| {
                if cancel.load(Ordering::SeqCst) {
                    return DownloadControl::Cancel;
                }
                progress(
                    base + state.downloaded,
                    total,
                    &format!(
                        "Downloading {} ({}/{}), {} bytes",
                        asset.name,
                        index + 1,
                        manifest.assets.len(),
                        state.downloaded
                    ),
                );
                DownloadControl::Continue
            })?;
            match outcome {
                DownloadOutcome::Cancelled(_) => {
                    let _ = fs::remove_file(&part);
                    return Err("Download cancelled.".into());
                }
                DownloadOutcome::Complete(report) => {
                    if asset.size > 0 && report.bytes_written != asset.size {
                        let _ = fs::remove_file(&part);
                        return Err(format!(
                            "{} has {} bytes, expected {}",
                            asset.name, report.bytes_written, asset.size
                        ));
                    }
                }
            }
            let actual = sha256_file(&part)?;
            if !actual.eq_ignore_ascii_case(&asset.sha256) {
                let _ = fs::remove_file(&part);
                return Err(format!(
                    "{} failed SHA-256 verification (got {actual})",
                    asset.name
                ));
            }
            // Give the verified download its final name so installation below can find it.
            fs::rename(&part, work.join(&asset.name))
                .map_err(|error| format!("cannot store verified {}: {error}", asset.name))?;
            base += asset.size;
        }
        if cancel.load(Ordering::SeqCst) {
            return Err("Download cancelled.".into());
        }
        fs::create_dir_all(&destination)
            .map_err(|error| format!("cannot create {}: {error}", destination.display()))?;
        if manifest.kind == "dlss" {
            let zip = work.join(&manifest.assets[0].name);
            let copied = extract_dlss_files(&zip, &destination)?;
            if copied == 0 {
                return Err("the Streamline archive did not contain any known files".into());
            }
            Ok(copied)
        } else if manifest.kind == "ngx-sdk" {
            // The native build expects include/ and lib/ under NXRT_NGX_SDK_DIR. The licence stays
            // at the root so the notice travels with the SDK.
            let mut copied = 0;
            for asset in &manifest.assets {
                let from = work.join(&asset.name);
                let target = asset_target(&manifest.kind, &destination, &asset.name);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
                }
                fs::copy(&from, &target)
                    .map_err(|error| format!("cannot install {}: {error}", asset.name))?;
                copied += 1;
            }
            Ok(copied)
        } else {
            let mut copied = 0;
            for asset in &manifest.assets {
                let from = work.join(&asset.name);
                let Some(name) = Path::new(&asset.name).file_name() else {
                    continue;
                };
                fs::copy(&from, destination.join(name))
                    .map_err(|error| format!("cannot install {}: {error}", asset.name))?;
                copied += 1;
            }
            Ok(copied)
        }
    })();
    let _ = fs::remove_dir_all(&work);
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpscalerRunState {
    Idle,
    Downloading,
    Verifying,
    Installing,
    Done,
    Failed,
    Cancelled,
}

impl UpscalerRunState {
    pub fn is_busy(self) -> bool {
        matches!(
            self,
            UpscalerRunState::Downloading
                | UpscalerRunState::Verifying
                | UpscalerRunState::Installing
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            UpscalerRunState::Idle => "idle",
            UpscalerRunState::Downloading => "downloading",
            UpscalerRunState::Verifying => "verifying",
            UpscalerRunState::Installing => "installing",
            UpscalerRunState::Done => "done",
            UpscalerRunState::Failed => "failed",
            UpscalerRunState::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpscalerSnapshot {
    pub kind: Option<UpscalerKind>,
    pub running: bool,
    pub state: UpscalerRunState,
    pub downloaded: u64,
    pub total: u64,
    pub message: String,
    pub installed_files: usize,
    pub error: Option<String>,
}

impl UpscalerSnapshot {
    fn idle() -> Self {
        Self {
            kind: None,
            running: false,
            state: UpscalerRunState::Idle,
            downloaded: 0,
            total: 0,
            message: "No upscaler download has run in this session.".into(),
            installed_files: 0,
            error: None,
        }
    }

    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            (self.downloaded.min(self.total) as f32 / self.total as f32).clamp(0.0, 1.0)
        }
    }

    pub fn progress_label(&self) -> String {
        format!(
            "{} · {} / {} bytes",
            self.state.as_str(),
            self.downloaded,
            self.total
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpscalerConsent {
    granted: bool,
    pub game_running: bool,
}

impl UpscalerConsent {
    pub const fn granted() -> Self {
        Self {
            granted: true,
            game_running: false,
        }
    }

    pub const fn denied() -> Self {
        Self {
            granted: false,
            game_running: false,
        }
    }

    pub const fn during_game() -> Self {
        Self {
            granted: false,
            game_running: true,
        }
    }

    pub const fn is_granted(self) -> bool {
        self.granted
    }
}

struct SessionInner {
    snapshot: Mutex<UpscalerSnapshot>,
    cancel: Arc<AtomicBool>,
}

impl SessionInner {
    fn lock(&self) -> MutexGuard<'_, UpscalerSnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

enum Transport {
    Production,
    Injected(Arc<dyn HttpTransport>),
}

/// Background DLSS/FSR download worker. Dropping it detaches the thread.
pub struct UpscalerSession {
    inner: Arc<SessionInner>,
    handle: Mutex<Option<JoinHandle<()>>>,
    transport: Transport,
}

impl UpscalerSession {
    pub fn new() -> Self {
        Self::with_transport(Transport::Production)
    }

    pub fn with_injected_transport(http: Box<dyn HttpTransport>) -> Self {
        Self::with_transport(Transport::Injected(Arc::from(http)))
    }

    fn with_transport(transport: Transport) -> Self {
        Self {
            inner: Arc::new(SessionInner {
                snapshot: Mutex::new(UpscalerSnapshot::idle()),
                cancel: Arc::new(AtomicBool::new(false)),
            }),
            handle: Mutex::new(None),
            transport,
        }
    }

    pub fn snapshot(&self) -> UpscalerSnapshot {
        self.inner.lock().clone()
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().running
    }

    pub fn cancel(&self) {
        self.inner.cancel.store(true, Ordering::SeqCst);
    }

    /// Start a download of one component.
    pub fn start(
        &self,
        kind: UpscalerKind,
        game_dir: PathBuf,
        consent: UpscalerConsent,
    ) -> Result<(), String> {
        self.start_all(&[kind], game_dir, consent)
    }

    /// Start one download that installs every component in `kinds` in order. Consent and the
    /// running-game gate are checked before a thread exists. The caller passes only the
    /// components that are missing or do not match their pinned manifest; an installed component
    /// is not fetched again.
    pub fn start_all(
        &self,
        kinds: &[UpscalerKind],
        game_dir: PathBuf,
        consent: UpscalerConsent,
    ) -> Result<(), String> {
        let Some(first) = kinds.first().copied() else {
            return Err("no upscaler component needs an install".into());
        };
        if !consent.is_granted() {
            return Err("an upscaler download needs explicit consent".into());
        }
        if consent.game_running {
            return Err("an upscaler download is blocked while the game is running".into());
        }
        if self.is_running() {
            return Err("an upscaler download is already running".into());
        }
        if kinds.contains(&UpscalerKind::NgxSdk) && ngx_sdk_dir().is_none() {
            // The build script resolves the SDK from the same directory; installing it somewhere
            // else would leave a tree that Setup can never find.
            return Err(
                "the NGX SDK needs a per-user cache directory; set XDG_CACHE_HOME, HOME or NXRT_NGX_SDK_DIR"
                    .into(),
            );
        }
        let components: Vec<(UpscalerKind, DownloadManifest)> = kinds
            .iter()
            .copied()
            .map(|kind| (kind, manifest(kind)))
            .collect();
        let total = components
            .iter()
            .map(|(_, manifest)| manifest.total_bytes)
            .sum::<u64>();
        let message = match components.as_slice() {
            [(kind, manifest)] => format!("Starting {} {}", kind.as_str(), manifest.version),
            many => format!(
                "Starting {} components: {}",
                many.len(),
                many.iter()
                    .map(|(kind, manifest)| format!("{} {}", kind.as_str(), manifest.version))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        self.inner.cancel.store(false, Ordering::SeqCst);
        {
            let mut snapshot = self.inner.lock();
            *snapshot = UpscalerSnapshot {
                kind: Some(first),
                running: true,
                state: UpscalerRunState::Downloading,
                downloaded: 0,
                total,
                message,
                installed_files: 0,
                error: None,
            };
        }
        let inner = Arc::clone(&self.inner);
        let transport = match &self.transport {
            Transport::Production => Transport::Production,
            Transport::Injected(http) => Transport::Injected(Arc::clone(http)),
        };
        let handle = thread::spawn(move || {
            let http: Arc<dyn HttpTransport> = match transport {
                Transport::Production => Arc::new(crate::proton_manager::http::UreqTransport),
                Transport::Injected(http) => http,
            };
            let mut installed: Vec<String> = Vec::new();
            let mut installed_files = 0usize;
            let mut base = 0u64;
            let mut failure: Option<(UpscalerKind, String)> = None;
            for (kind, manifest) in &components {
                {
                    let mut snapshot = inner.lock();
                    snapshot.message = format!("Installing {} {}", kind.as_str(), manifest.version);
                }
                let offset = base;
                let mut progress = |downloaded: u64, _total: u64, message: &str| {
                    let mut snapshot = inner.lock();
                    snapshot.downloaded = offset + downloaded;
                    snapshot.message = message.to_string();
                };
                match install_manifest(
                    manifest,
                    &game_dir,
                    http.as_ref(),
                    &inner.cancel,
                    &mut progress,
                ) {
                    Ok(files) => {
                        installed_files += files;
                        installed.push(format!("{} {}", kind.as_str(), manifest.version));
                        base += manifest.total_bytes;
                    }
                    Err(error) => {
                        failure = Some((*kind, error));
                        break;
                    }
                }
            }
            let mut snapshot = inner.lock();
            snapshot.running = false;
            snapshot.downloaded = snapshot.total;
            match failure {
                Some((kind, error)) => {
                    let cancelled = error.contains("cancelled");
                    snapshot.state = if cancelled {
                        UpscalerRunState::Cancelled
                    } else {
                        UpscalerRunState::Failed
                    };
                    snapshot.message = if cancelled {
                        format!("{} download cancelled.", kind.as_str())
                    } else {
                        format!("{}: {error}", kind.as_str())
                    };
                    snapshot.error = Some(snapshot.message.clone());
                }
                None => {
                    snapshot.state = UpscalerRunState::Done;
                    snapshot.installed_files = installed_files;
                    snapshot.message = format!(
                        "Installed {} ({} files)",
                        installed.join(", "),
                        installed_files
                    );
                }
            }
        });
        *self
            .handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
        Ok(())
    }
}

impl Default for UpscalerSession {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proton_manager::http::{DownloadProgress, DownloadReport};
    use std::io::Write;

    fn noop_progress(_: u64, _: u64, _: &str) {}

    fn temp(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xc2-upscaler-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn sha(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    struct FakeHttp {
        bytes: Vec<u8>,
    }

    impl HttpTransport for FakeHttp {
        fn get_text(&self, _url: &str) -> Result<String, String> {
            Err("not used".into())
        }

        fn download(
            &self,
            _url: &str,
            _resume_from: u64,
            destination: &Path,
            progress: &mut dyn FnMut(DownloadProgress) -> DownloadControl,
        ) -> Result<DownloadOutcome, String> {
            fs::write(destination, &self.bytes).unwrap();
            progress(DownloadProgress {
                downloaded: self.bytes.len() as u64,
                total: Some(self.bytes.len() as u64),
                resumed: false,
            });
            Ok(DownloadOutcome::Complete(DownloadReport {
                bytes_written: self.bytes.len() as u64,
                total: Some(self.bytes.len() as u64),
                resumed: false,
            }))
        }
    }

    #[test]
    fn official_manifests_match_asset_sizes_and_sha256() {
        for kind in [
            UpscalerKind::Dlss,
            UpscalerKind::Fsr,
            UpscalerKind::Ngx,
            UpscalerKind::NgxSdk,
        ] {
            let manifest = manifest(kind);
            assert_eq!(
                manifest.total_bytes,
                manifest.assets.iter().map(|asset| asset.size).sum::<u64>()
            );
            assert!(manifest
                .assets
                .iter()
                .all(|asset| asset.url.starts_with("https://")));
            assert!(manifest.assets.iter().all(|asset| {
                asset.sha256.len() == 64
                    && asset.sha256.chars().all(|character| {
                        character.is_ascii_hexdigit() && !character.is_ascii_uppercase()
                    })
            }));
        }
    }

    #[test]
    fn native_route_offers_ngx_and_embedded_fsr_only() {
        let native = route(BackendId::NativeLinux);
        assert!(native.native_ngx);
        assert!(native.native_fsr_embedded);
        assert!(!native.windows_dlss);
        assert!(!native.windows_fsr);
        let proton = route(BackendId::Proton);
        assert!(proton.windows_dlss);
        assert!(proton.windows_fsr);
        assert!(!proton.native_ngx);
        assert!(!proton.native_fsr_embedded);
    }

    #[test]
    fn dlss_support_separates_missing_build_files_and_selection() {
        let root = temp("dlss-support");
        let dirs = vec![root.join("upscalers/ngx")];
        let library = dirs[0].join("libnvidia-ngx-dlss.so.310.9.16");

        assert_eq!(
            dlss_support_from(NgxBuildState::NotBuilt, None, false, None, &dirs),
            DlssSupport::NotCompiled
        );
        assert_eq!(
            dlss_support_from(NgxBuildState::WithoutNgx, Some(&library), true, None, &dirs),
            DlssSupport::NotCompiled
        );
        assert_eq!(
            dlss_support_from(NgxBuildState::WithNgx, None, false, None, &dirs),
            DlssSupport::MissingFiles {
                searched: dirs.clone()
            }
        );
        assert_eq!(
            dlss_support_from(NgxBuildState::WithNgx, Some(&library), false, None, &dirs),
            DlssSupport::AvailableInactive {
                library: library.clone()
            }
        );
        assert_eq!(
            dlss_support_from(NgxBuildState::WithNgx, Some(&library), true, None, &dirs),
            DlssSupport::Selected {
                library: library.clone()
            }
        );
        assert_eq!(
            dlss_support_from(
                NgxBuildState::WithNgx,
                Some(&library),
                true,
                Some(DlssRuntimeReport::DriverFailure("init failed".into())),
                &dirs
            ),
            DlssSupport::DriverFailure {
                detail: "init failed".into()
            }
        );
        assert_eq!(
            dlss_support_from(
                NgxBuildState::WithNgx,
                Some(&library),
                true,
                Some(DlssRuntimeReport::Active {
                    model: DlssRuntimeModelReport::default()
                }),
                &dirs
            ),
            DlssSupport::Active {
                library: Some(library.clone())
            }
        );
        assert_eq!(
            dlss_support_from(
                NgxBuildState::WithNgx,
                Some(&library),
                false,
                Some(DlssRuntimeReport::Active {
                    model: DlssRuntimeModelReport::default()
                }),
                &dirs
            ),
            DlssSupport::AvailableInactive {
                library: library.clone()
            },
            "a report from a previous DLSS run must not claim Active after switching away"
        );
        assert_eq!(
            dlss_support_from(
                NgxBuildState::WithoutNgx,
                Some(&library),
                true,
                Some(DlssRuntimeReport::Active {
                    model: DlssRuntimeModelReport::default()
                }),
                &dirs
            ),
            DlssSupport::NotCompiled,
            "a stale active report cannot outlive a runtime without NGX"
        );
        assert_eq!(
            dlss_support_from(
                NgxBuildState::WithNgx,
                None,
                true,
                Some(DlssRuntimeReport::Active {
                    model: DlssRuntimeModelReport::default()
                }),
                &dirs
            ),
            DlssSupport::MissingFiles {
                searched: dirs.clone()
            },
            "a stale active report cannot outlive the library it described"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn ngx_search_reads_the_runtime_ini_section() {
        let root = temp("ngx-ini");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("nxrt.ini"),
            "[upscale]\nupscaler = dlss\n\n[dlss]\nngx_dir = \"/opt/ngx/runtime\"\n",
        )
        .unwrap();
        let dirs = ngx_runtime_dirs(&root);
        assert_eq!(dirs[0], PathBuf::from("/opt/ngx/runtime"));
        assert!(dirs.contains(&root.join("upscalers").join("ngx")));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn ngx_build_state_reads_the_configured_build() {
        let root = temp("ngx-build");
        assert_eq!(ngx_build_state(None), NgxBuildState::NotBuilt);
        assert_eq!(
            ngx_build_state(Some(&root)),
            NgxBuildState::NotBuilt,
            "an empty directory is not a prepared build"
        );
        fs::write(
            root.join("build.ninja"),
            "FLAGS = -DNXRT_HAVE_NGX_LINUX=1\n",
        )
        .unwrap();
        assert_eq!(ngx_build_state(Some(&root)), NgxBuildState::WithNgx);
        fs::write(root.join("build.ninja"), "FLAGS = -O2\n").unwrap();
        assert_eq!(ngx_build_state(Some(&root)), NgxBuildState::WithoutNgx);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn installing_the_sdk_forces_one_targeted_rebuild() {
        use NgxBuildState::{NotBuilt, WithNgx, WithoutNgx};
        assert!(ngx_rebuild_required_from(true, WithoutNgx));
        assert!(!ngx_rebuild_required_from(true, WithNgx));
        assert!(!ngx_rebuild_required_from(false, WithNgx));
        assert!(
            !ngx_rebuild_required_from(false, NotBuilt),
            "a host without the SDK must not force a relink"
        );
        assert!(
            !ngx_rebuild_required_from(false, WithoutNgx),
            "a normal install without the SDK stays reusable"
        );
        let now = std::time::SystemTime::now();
        let older = now - std::time::Duration::from_secs(60);
        let newer = now + std::time::Duration::from_secs(60);
        assert!(
            ngx_build_incomplete_at(Some(now), Some(older)),
            "an archive older than the NGX configure marker is an unfinished build"
        );
        assert!(
            ngx_build_incomplete_at(Some(now), None),
            "a configured tree without the graphics archive is unfinished"
        );
        assert!(!ngx_build_incomplete_at(Some(now), Some(newer)));
        assert!(!ngx_build_incomplete_at(None, Some(newer)));
    }

    #[test]
    fn the_link_closure_takes_the_ngx_archive_only_when_the_build_has_ngx() {
        let root = temp("ngx-link-archive");
        let sdk = root.join("sdk");
        fs::create_dir_all(sdk.join("lib")).unwrap();
        fs::write(sdk.join("lib").join("libnvsdk_ngx.a"), b"loader").unwrap();
        let build = root.join("build");
        fs::create_dir_all(&build).unwrap();
        assert_eq!(ngx_link_archive_in(Some(&build), Some(&sdk)), None);
        fs::write(build.join("build.ninja"), "FLAGS = -O2\n").unwrap();
        assert_eq!(ngx_link_archive_in(Some(&build), Some(&sdk)), None);
        fs::write(
            build.join("build.ninja"),
            "FLAGS = -DNXRT_HAVE_NGX_LINUX=1\n",
        )
        .unwrap();
        assert_eq!(
            ngx_link_archive_in(Some(&build), Some(&sdk)),
            Some(sdk.join("lib").join("libnvsdk_ngx.a"))
        );
        assert_eq!(
            ngx_link_archive_in(Some(&build), None),
            None,
            "a build with NGX and no SDK has no archive to hash"
        );
        fs::remove_file(sdk.join("lib").join("libnvsdk_ngx.a")).unwrap();
        assert_eq!(ngx_link_archive_in(Some(&build), Some(&sdk)), None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn runtime_report_is_parsed_instead_of_inferred() {
        let root = temp("ngx-report");
        let path = root.join("ngx-status.txt");
        assert_eq!(read_dlss_runtime_report(&path), None);
        fs::write(&path, "state=active\n").unwrap();
        assert_eq!(
            read_dlss_runtime_report(&path),
            Some(DlssRuntimeReport::Active {
                model: DlssRuntimeModelReport::default()
            })
        );
        fs::write(
            &path,
            "state=active\ndetail=/runtime\nrequested_model=L\neffective_model=default\nmode=Performance\nruntime=310.9.16\nactual_model=Preset_K\noverridden=drs\n",
        )
        .unwrap();
        assert_eq!(
            read_dlss_runtime_report(&path),
            Some(DlssRuntimeReport::Active {
                model: DlssRuntimeModelReport {
                    requested_model: "L".into(),
                    effective_model: "default".into(),
                    mode: "Performance".into(),
                    runtime: "310.9.16".into(),
                    actual_model: "Preset_K".into(),
                    overridden: "drs".into(),
                }
            })
        );
        fs::write(&path, "state=unsupported\ndetail=non-NVIDIA GPU\n").unwrap();
        assert_eq!(
            read_dlss_runtime_report(&path),
            Some(DlssRuntimeReport::Unsupported("non-NVIDIA GPU".into()))
        );
        fs::write(&path, "state=driver_failure\ndetail=Init failed (0x1)\n").unwrap();
        assert_eq!(
            read_dlss_runtime_report(&path),
            Some(DlssRuntimeReport::DriverFailure("Init failed (0x1)".into()))
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn files_status_reports_found_folders_and_missing_files() {
        let root = temp("files-status");
        let fsr = root.join("upscalers/fsr3");
        fs::create_dir_all(&fsr).unwrap();
        fs::write(fsr.join("amd_fidelityfx_vk.dll"), b"dll").unwrap();
        let stream = root.join("upscalers/streamline");
        fs::create_dir_all(&stream).unwrap();
        for name in DLSS_SET {
            fs::write(stream.join(name), b"dll").unwrap();
        }
        let status = files_status(&root, &root, Path::new(""), Path::new(""));
        assert!(status.fsr_framegen.found);
        assert!(!status.fsr_upscaling.found);
        assert!(status.dlss.found);
        assert!(!status.dlss_framegen.found);
        assert!(status
            .fsr_upscaling
            .detail
            .contains("amd_fidelityfx_upscaler_vk.dll"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn install_manifest_verifies_sha_and_installs_flat_files() {
        let root = temp("install");
        let bytes = b"fidelity".to_vec();
        let manifest = DownloadManifest {
            kind: "fsr".into(),
            version: "test".into(),
            repo_url: "https://example.invalid".into(),
            total_bytes: bytes.len() as u64,
            license: "test".into(),
            assets: vec![DownloadAsset {
                name: "amd_fidelityfx_vk.dll".into(),
                url: "https://example.invalid/dll".into(),
                size: bytes.len() as u64,
                sha256: sha(&bytes),
            }],
        };
        let http = FakeHttp {
            bytes: bytes.clone(),
        };
        let cancel = AtomicBool::new(false);
        let copied =
            install_manifest(&manifest, &root, &http, &cancel, &mut noop_progress).unwrap();
        assert_eq!(copied, 1);
        assert_eq!(
            fs::read(root.join("upscalers/fsr3/amd_fidelityfx_vk.dll")).unwrap(),
            bytes
        );
        assert!(!root.join("upscalers/fsr3/.download").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn ngx_sdk_manifest_uses_the_include_and_lib_layout() {
        let root = temp("ngx-sdk-install");
        let header = b"#pragma once".to_vec();
        let loader = b"archive".to_vec();
        let license = b"licence".to_vec();
        let manifest = DownloadManifest {
            kind: "ngx-sdk".into(),
            version: "test".into(),
            repo_url: "https://example.invalid".into(),
            total_bytes: (header.len() + loader.len() + license.len()) as u64,
            license: "test".into(),
            assets: vec![
                DownloadAsset {
                    name: "nvsdk_ngx_vk.h".into(),
                    url: "https://example.invalid/nvsdk_ngx_vk.h".into(),
                    size: header.len() as u64,
                    sha256: sha(&header),
                },
                DownloadAsset {
                    name: "libnvsdk_ngx.a".into(),
                    url: "https://example.invalid/libnvsdk_ngx.a".into(),
                    size: loader.len() as u64,
                    sha256: sha(&loader),
                },
                DownloadAsset {
                    name: "LICENSE.txt".into(),
                    url: "https://example.invalid/LICENSE.txt".into(),
                    size: license.len() as u64,
                    sha256: sha(&license),
                },
            ],
        };
        struct PerName {
            header: Vec<u8>,
            loader: Vec<u8>,
            license: Vec<u8>,
        }
        impl HttpTransport for PerName {
            fn get_text(&self, _url: &str) -> Result<String, String> {
                Err("not used".into())
            }
            fn download(
                &self,
                url: &str,
                _resume_from: u64,
                destination: &Path,
                progress: &mut dyn FnMut(DownloadProgress) -> DownloadControl,
            ) -> Result<DownloadOutcome, String> {
                let name = url.rsplit('/').next().unwrap_or("");
                let bytes = match name {
                    "nvsdk_ngx_vk.h" => &self.header,
                    "libnvsdk_ngx.a" => &self.loader,
                    _ => &self.license,
                };
                fs::write(destination, bytes).unwrap();
                progress(DownloadProgress {
                    downloaded: bytes.len() as u64,
                    total: Some(bytes.len() as u64),
                    resumed: false,
                });
                Ok(DownloadOutcome::Complete(DownloadReport {
                    bytes_written: bytes.len() as u64,
                    total: Some(bytes.len() as u64),
                    resumed: false,
                }))
            }
        }
        let transport = PerName {
            header,
            loader,
            license,
        };
        let cancel = AtomicBool::new(false);
        let copied =
            install_manifest_at(&manifest, &root, &transport, &cancel, &mut noop_progress).unwrap();
        assert_eq!(copied, 3);
        assert!(root.join("include/nvsdk_ngx_vk.h").is_file());
        assert!(root.join("lib/libnvsdk_ngx.a").is_file());
        assert!(root.join("LICENSE.txt").is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn find_ngx_library_matches_the_versioned_soname() {
        let root = temp("ngx-find");
        let dir = root.join("upscalers/ngx");
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(find_ngx_library(std::slice::from_ref(&dir)), None);
        let library = dir.join("libnvidia-ngx-dlss.so.310.9.16");
        fs::write(&library, b"so").unwrap();
        assert_eq!(find_ngx_library(std::slice::from_ref(&dir)), Some(library));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn install_manifest_rejects_a_sha_mismatch_without_installing() {
        let root = temp("sha");
        let manifest = DownloadManifest {
            kind: "fsr".into(),
            version: "test".into(),
            repo_url: "https://example.invalid".into(),
            total_bytes: 3,
            license: "test".into(),
            assets: vec![DownloadAsset {
                name: "amd_fidelityfx_vk.dll".into(),
                url: "https://example.invalid/dll".into(),
                size: 3,
                sha256: sha(b"wrong"),
            }],
        };
        let http = FakeHttp {
            bytes: b"abc".to_vec(),
        };
        let cancel = AtomicBool::new(false);
        let error =
            install_manifest(&manifest, &root, &http, &cancel, &mut noop_progress).unwrap_err();
        assert!(error.contains("SHA-256"), "{error}");
        assert!(!root.join("upscalers/fsr3/amd_fidelityfx_vk.dll").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn extract_dlss_files_keeps_only_allowlisted_names_flat() {
        let root = temp("dlss-zip");
        let zip_path = root.join("streamline.zip");
        let file = fs::File::create(&zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .start_file(
                "bin/x64/sl.dlss.dll",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        writer.write_all(b"dlss").unwrap();
        writer
            .start_file("bin/x64/evil.dll", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"evil").unwrap();
        writer.finish().unwrap();
        let destination = root.join("upscalers/streamline");
        assert_eq!(extract_dlss_files(&zip_path, &destination).unwrap(), 1);
        assert_eq!(fs::read(destination.join("sl.dlss.dll")).unwrap(), b"dlss");
        assert!(!destination.join("evil.dll").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn session_refuses_without_consent_and_while_the_game_runs() {
        let session = UpscalerSession::new();
        assert!(session
            .start(
                UpscalerKind::Dlss,
                PathBuf::from("/tmp/x"),
                UpscalerConsent::denied()
            )
            .is_err());
        assert!(session
            .start(
                UpscalerKind::Fsr,
                PathBuf::from("/tmp/x"),
                UpscalerConsent::during_game()
            )
            .is_err());
        assert!(!session.is_running());
    }

    /// Transfers slowly enough that the test cancels while the transport still runs, and honours
    /// the progress callback's cancellation instead of writing a complete asset.
    struct SlowHttp;

    impl HttpTransport for SlowHttp {
        fn get_text(&self, _url: &str) -> Result<String, String> {
            Err("not used".into())
        }

        fn download(
            &self,
            _url: &str,
            _resume_from: u64,
            destination: &Path,
            progress: &mut dyn FnMut(DownloadProgress) -> DownloadControl,
        ) -> Result<DownloadOutcome, String> {
            fs::write(destination, b"partial").unwrap();
            for _ in 0..5000 {
                if matches!(
                    progress(DownloadProgress {
                        downloaded: 7,
                        total: Some(10),
                        resumed: false,
                    }),
                    DownloadControl::Cancel
                ) {
                    return Ok(DownloadOutcome::Cancelled(DownloadReport {
                        bytes_written: 7,
                        total: Some(10),
                        resumed: false,
                    }));
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err("the cancellation was never requested".into())
        }
    }

    fn synthetic_sdk_manifest(header: &[u8], loader: &[u8], licence: &[u8]) -> DownloadManifest {
        DownloadManifest {
            kind: "ngx-sdk".into(),
            version: "test".into(),
            repo_url: "https://example.invalid".into(),
            total_bytes: (header.len() + loader.len() + licence.len()) as u64,
            license: "test".into(),
            assets: vec![
                DownloadAsset {
                    name: "nvsdk_ngx_vk.h".into(),
                    url: "https://example.invalid/nvsdk_ngx_vk.h".into(),
                    size: header.len() as u64,
                    sha256: sha(header),
                },
                DownloadAsset {
                    name: "libnvsdk_ngx.a".into(),
                    url: "https://example.invalid/libnvsdk_ngx.a".into(),
                    size: loader.len() as u64,
                    sha256: sha(loader),
                },
                DownloadAsset {
                    name: "LICENSE.txt".into(),
                    url: "https://example.invalid/LICENSE.txt".into(),
                    size: licence.len() as u64,
                    sha256: sha(licence),
                },
            ],
        }
    }

    #[test]
    fn installed_and_verified_means_every_byte_matches_the_manifest() {
        let root = temp("component-verify");
        let header = b"#pragma once\n".to_vec();
        let loader = b"archive".to_vec();
        let licence = b"licence".to_vec();
        let manifest = synthetic_sdk_manifest(&header, &loader, &licence);
        assert!(!manifest_installed_at(&manifest, &root));

        fs::create_dir_all(root.join("include")).unwrap();
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(root.join("include/nvsdk_ngx_vk.h"), &header).unwrap();
        fs::write(root.join("lib/libnvsdk_ngx.a"), &loader).unwrap();
        fs::write(root.join("LICENSE.txt"), &licence).unwrap();
        assert!(manifest_installed_at(&manifest, &root));

        // A same-size change still fails verification: the skip rule may not trust the file name.
        fs::write(root.join("include/nvsdk_ngx_vk.h"), b"#pragma oncX\n").unwrap();
        assert!(!manifest_installed_at(&manifest, &root));
        fs::write(root.join("include/nvsdk_ngx_vk.h"), &header).unwrap();

        fs::remove_file(root.join("lib/libnvsdk_ngx.a")).unwrap();
        assert!(!manifest_installed_at(&manifest, &root));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_primary_install_plan_fetches_the_runtime_then_the_sdk() {
        let root = temp("dlss-plan");
        let sdk = root.join("sdk");
        fs::create_dir_all(root.join("upscalers/ngx")).unwrap();
        fs::create_dir_all(sdk.join("include")).unwrap();
        fs::create_dir_all(sdk.join("lib")).unwrap();
        assert_eq!(
            dlss_install_plan_in(&root, Some(&sdk)),
            vec![UpscalerKind::Ngx, UpscalerKind::NgxSdk]
        );

        // A library with the right name but the wrong bytes is not an installed component.
        fs::write(
            root.join("upscalers/ngx/libnvidia-ngx-dlss.so.310.9.16"),
            b"not the official library",
        )
        .unwrap();
        fs::write(sdk.join("include/nvsdk_ngx_vk.h"), b"placeholder").unwrap();
        fs::write(sdk.join("lib/libnvsdk_ngx.a"), b"placeholder").unwrap();
        assert!(!component_installed_in(
            UpscalerKind::Ngx,
            &root,
            Some(&sdk)
        ));
        assert!(!component_installed_in(
            UpscalerKind::NgxSdk,
            &root,
            Some(&sdk)
        ));
        assert!(
            !component_installed_in(UpscalerKind::NgxSdk, &root, None),
            "a build script without a cache directory cannot use an SDK"
        );
        assert_eq!(
            dlss_install_plan_in(&root, Some(&sdk)),
            vec![UpscalerKind::Ngx, UpscalerKind::NgxSdk]
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn dlss_components_report_presence_separately_from_the_build() {
        let root = temp("dlss-components");
        let build = root.join("build");
        let ngx = root.join("upscalers/ngx");
        fs::create_dir_all(&ngx).unwrap();
        fs::create_dir_all(&build).unwrap();
        fs::write(
            build.join("build.ninja"),
            "FLAGS = -DNXRT_HAVE_NGX_LINUX=1\n",
        )
        .unwrap();
        let library = ngx.join("libnvidia-ngx-dlss.so.310.9.16");
        fs::write(&library, b"so").unwrap();

        let components = dlss_components(&root, Some(&build));
        assert_eq!(components.runtime, Some(library));
        assert_eq!(components.build, NgxBuildState::WithNgx);
        assert!(!components.rebuild_required);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn session_refuses_an_empty_component_list() {
        let session = UpscalerSession::new();
        assert_eq!(
            session
                .start_all(&[], PathBuf::from("/tmp/x"), UpscalerConsent::granted())
                .unwrap_err(),
            "no upscaler component needs an install"
        );
        assert!(!session.is_running());
    }

    #[test]
    fn cancelling_a_download_reports_cancelled_and_installs_nothing() {
        let root = temp("upscaler-cancel");
        let session = UpscalerSession::with_injected_transport(Box::new(SlowHttp));
        session
            .start(UpscalerKind::Ngx, root.clone(), UpscalerConsent::granted())
            .unwrap();
        session.cancel();
        let mut snapshot = session.snapshot();
        for _ in 0..500 {
            snapshot = session.snapshot();
            if !snapshot.running {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!snapshot.running, "the worker must stop after cancellation");
        assert_eq!(snapshot.state, UpscalerRunState::Cancelled);
        assert!(snapshot
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("cancelled"));
        let destination = root.join("upscalers/ngx");
        assert!(!destination.join(".download").exists());
        let installed = fs::read_dir(&destination)
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(installed, 0, "a cancelled download must install nothing");
        let _ = fs::remove_dir_all(root);
    }
}
