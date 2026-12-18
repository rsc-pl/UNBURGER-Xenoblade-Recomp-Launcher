// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed settings model for the launcher's settings surface.
//!
//! Every persisted `settings.*` and `config.*` entry the launcher edits has one [`SettingDef`]
//! here. The definition is the single source of truth for the GUI widget kind, allowed values,
//! default, numeric range, restart and rebuild flags, and the setting tooltip.
//! `settings.dlss_dll_latent` is present but marked [`SettingDef::latent`]: upstream has strings
//! for it but no widget, so no widget is created. The renderer controls (`settings.mirror_capture`
//! and `settings.present_ahead`) are native runtime keys that upstream does not expose; the launcher
//! writes them into `[nvn]` like any other setting.

/// Which file a setting is written to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingFile {
    NxrtIni,
    ControlsIni,
    LauncherJson,
    /// Registry reference with no persisted key and no UI control in v0.3.6.
    Latent,
}

impl SettingFile {
    pub fn file_name(self) -> Option<&'static str> {
        match self {
            SettingFile::NxrtIni => Some("nxrt.ini"),
            SettingFile::ControlsIni => Some("controls.ini"),
            SettingFile::LauncherJson => Some("launcher.json"),
            SettingFile::Latent => None,
        }
    }

    pub fn is_ini(self) -> bool {
        matches!(self, SettingFile::NxrtIni | SettingFile::ControlsIni)
    }
}

/// The control the upstream settings page renders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingKind {
    Select,
    Toggle,
    Number,
    Text,
    Path,
    Language,
}

impl SettingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SettingKind::Select => "select",
            SettingKind::Toggle => "toggle",
            SettingKind::Number => "number",
            SettingKind::Text => "text",
            SettingKind::Path => "path",
            SettingKind::Language => "language",
        }
    }
}

/// One setting definition, copied from the upstream settings registry.
#[derive(Clone, Copy, Debug)]
pub struct SettingDef {
    pub id: &'static str,
    pub name: &'static str,
    pub file: SettingFile,
    /// Empty for `launcher.json` and latent entries.
    pub section: &'static str,
    /// Empty for latent entries; the JSON key for `launcher.json`.
    pub key: &'static str,
    pub kind: SettingKind,
    /// Exact option values for a `select`; empty for free-form kinds.
    pub allowed: &'static [&'static str],
    pub default: &'static str,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub step: Option<u32>,
    pub unit: Option<&'static str>,
    pub restart_required: bool,
    pub restart_scope: Option<&'static str>,
    pub rebuild_required: bool,
    pub tooltip: &'static str,
    /// No widget and no writable key (the DLSS folder path).
    pub latent: bool,
}

impl SettingDef {
    pub fn is_toggle(&self) -> bool {
        self.kind == SettingKind::Toggle
    }

    /// Whether the checkbox is checked for the persisted value.
    ///
    /// `config.skip_update_check` is labelled and rendered by upstream as "Check when the
    /// launcher starts"; the raw JSON flag stores the inverse.
    pub fn toggle_checked(&self, value: &str) -> bool {
        if self.id == "config.skip_update_check" {
            !truthy(value)
        } else {
            truthy(value)
        }
    }

    /// The persisted value produced by a checkbox state. The inverse of [`Self::toggle_checked`].
    pub fn toggle_value(&self, checked: bool) -> &'static str {
        if checked == (self.id != "config.skip_update_check") {
            "1"
        } else {
            "0"
        }
    }

    /// The upstream *read* normalisation. Used before a value is shown in the GUI.
    pub fn normalize(&self, value: &str) -> String {
        let v = value.trim();
        if let Some(normalized) = normalize_float_choice(self, v) {
            return normalized;
        }
        match self.id {
            "settings.fps" => match v {
                "0" | "30" => "0".into(),
                "90" | "120" => v.into(),
                _ => "60".into(),
            },
            "settings.ultrawide" => match v.to_ascii_lowercase().as_str() {
                "off" | "0" | "false" => "off".into(),
                _ => "auto".into(),
            },
            "settings.prep_mode" => match v.to_ascii_lowercase().as_str() {
                "smooth" => "smooth".into(),
                _ => "balanced".into(),
            },
            "settings.present_mode" => {
                if v.is_empty() {
                    "fifo".into()
                } else {
                    v.into()
                }
            }
            "settings.hwdec_backend" => match v.to_ascii_lowercase().as_str() {
                "nvdec" | "cuda" => "cuda".into(),
                "d3d11" | "d3d11va" => "d3d11va".into(),
                "vulkan" => "vulkan".into(),
                _ => "auto".into(),
            },
            "settings.audio_channels" => {
                if v == "6" {
                    "6".into()
                } else {
                    "2".into()
                }
            }
            // The runtime reads `on`/`off` as booleans and `auto` as the vendor-aware default; the
            // normalisation shows the same meaning for the spellings it also accepts.
            "settings.mirror_capture" => match v.to_ascii_lowercase().as_str() {
                "auto" => "auto".into(),
                "1" | "true" | "yes" | "on" => "on".into(),
                _ => "off".into(),
            },
            // The runtime treats `auto` as the title/vendor default, clamps an integer to 0..3, and
            // reads an unparsable value as the compiled 1. The display follows the same rules.
            "settings.present_ahead" => match v.to_ascii_lowercase().as_str() {
                "auto" => "auto".into(),
                _ => match v.parse::<i64>() {
                    Ok(n) if n <= 0 => "0".into(),
                    Ok(n) if n >= 3 => "3".into(),
                    Ok(n) => n.to_string(),
                    Err(_) => "1".into(),
                },
            },
            "settings.voice_lang" => normalize_voice_lang(v),
            "settings.nav_color" => match v.to_ascii_lowercase().as_str() {
                "crimson" | "auto" | "cyan" => v.to_ascii_lowercase(),
                _ => "aegis".into(),
            },
            "settings.lock_render_size"
            | "settings.vsync_cap"
            | "settings.nav_overlay"
            | "settings.nav_picker"
            | "settings.voice_subtitles"
            | "settings.pbr_world"
            | "settings.xc2_lod_smart_cap"
            | "settings.xc2_lod_affect_shadow"
            | "settings.xc2_npc_pool_guard"
            | "settings.pbr_tex_override"
            | "settings.pbr_workbench"
            | "config.minimize_on_play"
            | "config.skip_update_check" => {
                if truthy(v) {
                    "1".into()
                } else {
                    "0".into()
                }
            }
            _ => v.to_string(),
        }
    }

    /// Validate a user-supplied value. The error text is user-visible and is never a silent
    /// success: the writer refuses to change the file when this returns `Err`.
    pub fn validate(&self, value: &str) -> Result<(), String> {
        if self.latent {
            return Err(format!(
                "{} has no UI control or persisted key in upstream v0.3.6",
                self.id
            ));
        }
        let v = value.trim();
        if matches!(self.kind, SettingKind::Text | SettingKind::Path) && v.contains(['\r', '\n']) {
            return Err("newlines are not allowed in a single-line setting".into());
        }
        if let Some((min, max)) = float_choice_range(self.id) {
            let number = v
                .parse::<f64>()
                .map_err(|_| format!("{value:?} is not a number"))?;
            if !number.is_finite() {
                return Err(format!("{value:?} is not a finite number"));
            }
            if number < min {
                return Err(format!(
                    "{} is below the minimum {}",
                    canonical_decimal(number),
                    canonical_decimal(min)
                ));
            }
            if number > max {
                return Err(format!(
                    "{} is above the maximum {}",
                    canonical_decimal(number),
                    canonical_decimal(max)
                ));
            }
            return Ok(());
        }
        match self.kind {
            SettingKind::Select => {
                let normalized = self.normalize(v);
                if self.id == "settings.voice_lang" {
                    return validate_voice_code(&normalized);
                }
                if self.allowed.contains(&normalized.as_str()) {
                    Ok(())
                } else {
                    Err(format!(
                        "{} is not one of: {}",
                        normalized,
                        self.allowed.join(", ")
                    ))
                }
            }
            SettingKind::Toggle => {
                let lower = v.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "" | "0" | "1" | "false" | "true" | "no" | "yes" | "off" | "on"
                ) {
                    Ok(())
                } else {
                    Err(format!("{value:?} is not a boolean value"))
                }
            }
            SettingKind::Number => {
                let number = v
                    .parse::<i64>()
                    .map_err(|_| format!("{value:?} is not an integer"))?;
                if let Some(min) = self.min {
                    if number < min {
                        return Err(format!("{} is below the minimum {min}", number));
                    }
                }
                if let Some(max) = self.max {
                    if number > max {
                        return Err(format!("{} is above the maximum {max}", number));
                    }
                }
                Ok(())
            }
            SettingKind::Language => {
                if v.is_empty() || valid_locale_code(v) {
                    Ok(())
                } else {
                    Err("expected a locale code such as en, zh or a pack code".into())
                }
            }
            SettingKind::Text | SettingKind::Path => Ok(()),
        }
    }

    /// Validate and convert to the text written to disk.
    ///
    /// This intentionally applies the upstream write conversions: toggles become `1`/`0`,
    /// integers lose whitespace/leading zeros, paths use `/`, and text is trimmed.
    pub fn prepare_write(&self, value: &str) -> Result<String, String> {
        self.validate(value)?;
        let v = value.trim();
        Ok(match self.kind {
            SettingKind::Toggle => {
                if truthy(v) {
                    "1".into()
                } else {
                    "0".into()
                }
            }
            SettingKind::Number => v
                .parse::<i64>()
                .map(|n| n.to_string())
                .map_err(|_| format!("{value:?} is not an integer"))?,
            SettingKind::Path => v.replace('\\', "/"),
            SettingKind::Text => v.to_string(),
            SettingKind::Select => self.normalize(v),
            SettingKind::Language => v.to_string(),
        })
    }

    /// Values the GUI may offer. `allowed` is empty for free-form kinds.
    pub fn options(&self) -> &'static [&'static str] {
        self.allowed
    }
}

/// Every persisted setting plus the latent DLSS reference. Order is the upstream page order.
pub const DEFINITIONS: &[SettingDef] = &[
    SettingDef {
        id: "settings.resolution",
        name: "Output resolution",
        file: SettingFile::NxrtIni,
        section: "am",
        key: "resolution",
        kind: SettingKind::Select,
        allowed: &[
            "",
            "1280x720",
            "1920x1080",
            "2560x1440",
            "3840x2160",
            "1920x1200",
            "2560x1600",
            "2560x1080",
            "3440x1440",
            "3840x1600",
            "5120x1440",
        ],
        default: "1920x1080",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Sets the output resolution and initial window size (supports 16:9, 16:10, 21:9, 24:10 and 32:9). Auto matches your display or window size; pair 1440p or higher with DLSS/FSR for the sharpest picture.",
        latent: false,
    },
    SettingDef {
        id: "settings.ultrawide",
        name: "Ultrawide / non-16:9 adaptive",
        file: SettingFile::NxrtIni,
        section: "xc2",
        key: "ultrawide",
        kind: SettingKind::Select,
        allowed: &["auto", "off"],
        default: "auto",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "When the output or window at start is not 16:9 (e.g. 21:9, 24:10, 32:9 ultrawide or 16:10), 3D scenes fill the active aspect ratio while 2D UI, HUD, menus and CG movies stay centered at 16:9 with black bars. Off locks rendering to 16:9.",
        latent: false,
    },
    SettingDef {
        id: "settings.operation_mode",
        name: "Picture mode",
        file: SettingFile::NxrtIni,
        section: "am",
        key: "operation_mode",
        kind: SettingKind::Select,
        allowed: &["docked", "handheld"],
        default: "docked",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "What the game thinks it is running on. Handheld makes it lower its internal resolution and quality - a one-click way to lighten the load on a slower GPU. It also picks the default resolution above.",
        latent: false,
    },
    SettingDef {
        id: "settings.upscaler",
        name: "Upscaler",
        file: SettingFile::NxrtIni,
        section: "dlss",
        key: "upscaler",
        kind: SettingKind::Select,
        allowed: &["taau", "fsr3", "dlss", "auto"],
        default: "taau",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Stands in for the console's DLSS. TAAU needs no extra files. Native Linux FSR 3.1 is built into the runtime; native DLSS uses the NVIDIA NGX runtime installed from the Graphics page. A Proton installation uses the Windows Streamline and FidelityFX files.",
        latent: false,
    },
    SettingDef {
        id: "settings.lock_render_size",
        name: "Lock render resolution",
        file: SettingFile::NxrtIni,
        section: "upscale",
        key: "lock_render_size",
        kind: SettingKind::Toggle,
        allowed: &["0", "1"],
        default: "1",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Xenoblade 2: keeps the 3D pass at its full 1280x720 instead of dropping to 1024x576 / 960x540 when the load rises. Sharper and steadier; a little slower in heavy scenes, and some metal surfaces may shimmer slightly. Other titles keep their own dynamic-resolution policy; Xenoblade X reports its effective scene size in the log.",
        latent: false,
    },
    SettingDef {
        id: "settings.prep_mode",
        name: "Background shader preparation",
        file: SettingFile::NxrtIni,
        section: "nvn",
        key: "prep_mode",
        kind: SettingKind::Select,
        allowed: &["balanced", "smooth"],
        default: "balanced",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Balanced uses the standard preparation order. Smooth gives priority to pipeline parts needed by upcoming draws, postponing speculative preparation. The same switch in the F1 Graphics menu applies live during play; changing it here applies at the next game start.",
        latent: false,
    },
    SettingDef {
        id: "settings.mirror_capture",
        name: "Mirror capture",
        file: SettingFile::NxrtIni,
        section: "nvn",
        key: "mirror_capture",
        kind: SettingKind::Select,
        allowed: &["auto", "on", "off"],
        default: "auto",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Auto keeps the title default: on for NVIDIA when the card can hold a whole-pool copy (a capture budget of at least 1536 MiB, about a 6 GiB card), off otherwise. On forces the capture, so every GPU read of a mirrored pool sees the bytes of its own submission, at the cost of video memory. Off reads the live pool. Pool mirroring must stay on (the F1 page's Faster GPU memory); with it off the capture stays off. Applies at the next start.",
        latent: false,
    },
    SettingDef {
        id: "settings.present_ahead",
        name: "Presentation lead",
        file: SettingFile::NxrtIni,
        section: "nvn",
        key: "present_ahead",
        kind: SettingKind::Select,
        allowed: &["auto", "0", "1", "2", "3"],
        default: "auto",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Auto follows the title and the GPU: one frame of lead while mirror capture is on, which is the NVIDIA default on all four titles. Xenoblade 3 leads only on NVIDIA; elsewhere it waits for each present because a storage range past the capture's 64 MiB bind cap is read live. 1, 2 and 3 always lead by that many frames; 0 always waits. Applies at the next start.",
        latent: false,
    },
    SettingDef {
        id: "settings.fsr_dll",
        name: "FSR 3 (AMD) folder",
        file: SettingFile::NxrtIni,
        section: "upscale",
        key: "fsr_dll",
        kind: SettingKind::Path,
        allowed: &[],
        default: "",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "AMD files, not included. Upscaling: amd_fidelityfx_upscaler_vk.dll and amd_fidelityfx_loader_vk.dll (FSR SDK v2.4.0, signedbin). Frame generation: amd_fidelityfx_vk.dll (FidelityFX SDK v1.1.4). Leave empty for upscalers/fsr next to the launcher.",
        latent: false,
    },
    SettingDef {
        id: "settings.dlss_dll_latent",
        name: "DLSS (Streamline) folder (latent reference, no UI control)",
        file: SettingFile::Latent,
        section: "",
        key: "",
        kind: SettingKind::Text,
        allowed: &[],
        default: "",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "NVIDIA files, not included: sl.interposer.dll, sl.common.dll, sl.dlss.dll and nvngx_dlss.dll from the Streamline SDK (bin/x64); DLSS frame generation also needs sl.dlss_g.dll, sl.reflex.dll, sl.pcl.dll, nvngx_dlssg.dll and NvLowLatencyVk.dll. Leave empty for upscalers/streamline next to the launcher.",
        latent: true,
    },
    SettingDef {
        id: "settings.frame_gen",
        name: "Frame generation",
        file: SettingFile::NxrtIni,
        section: "dlss",
        key: "frame_gen",
        kind: SettingKind::Select,
        allowed: &["0", "dlss", "fsr3"],
        default: "0",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "One generated frame between real ones; the HUD and text come from the real frame. Best on a 120 Hz or faster display ... NVIDIA DLSS frame generation requires RTX 40-series or newer ... AMD FSR 3 frame generation works on any Vulkan GPU with amd_fidelityfx_vk.dll ... A pre-rendered cutscene can also stall with it on ... Applies at the next start.",
        latent: false,
    },
    SettingDef {
        id: "settings.hdr_mode",
        name: "HDR",
        file: SettingFile::ControlsIni,
        section: "hdr",
        key: "mode",
        kind: SettingKind::Select,
        allowed: &["auto", "on", "native", "off"],
        default: "auto",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Automatic turns HDR on when the display reports it.",
        latent: false,
    },
    SettingDef {
        id: "settings.present_mode",
        name: "Present mode",
        file: SettingFile::NxrtIni,
        section: "gfx",
        key: "present_mode",
        kind: SettingKind::Select,
        allowed: &["fifo", "fifo_relaxed", "mailbox", "immediate"],
        default: "fifo",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "FIFO is the default. FIFO relaxed follows a variable-refresh display; mailbox and immediate tear.",
        latent: false,
    },
    SettingDef {
        id: "settings.hwdec_backend",
        name: "Cutscene video decoding",
        file: SettingFile::NxrtIni,
        section: "media",
        key: "hwdec_backend",
        kind: SettingKind::Select,
        allowed: &["auto", "vulkan", "cuda", "d3d11va"],
        default: "auto",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Hardware decoder for cutscenes and flashbacks ([media] hwdec_backend). Auto follows the render GPU vendor. On NVIDIA, choose CUDA / NVDEC if flashback or cutscene video is corrupted. Applies at the next game start.",
        latent: false,
    },
    SettingDef {
        id: "settings.fps",
        name: "Target frame rate",
        file: SettingFile::NxrtIni,
        section: "xc2",
        key: "fps",
        kind: SettingKind::Select,
        allowed: &["0", "60", "90", "120"],
        default: "60",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "60 fps is recommended (retail 3.0.1 native step, most stable). 90 and 120 fps are experimental dual-clock modes (cutscenes and videos stay at 60 fps; frame pacing swings under VSync/VRR may cause minor flicker or stutter).",
        latent: false,
    },
    SettingDef {
        id: "settings.vsync_cap",
        name: "Cap the frame rate to the display",
        file: SettingFile::NxrtIni,
        section: "latency",
        key: "vsync_cap",
        kind: SettingKind::Toggle,
        allowed: &["0", "1"],
        default: "1",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "Off lets the frame rate run free when vsync does not limit it.",
        latent: false,
    },
    SettingDef {
        id: "settings.audio_device",
        name: "Audio device",
        file: SettingFile::ControlsIni,
        section: "audio",
        key: "device",
        kind: SettingKind::Text,
        allowed: &[],
        default: "default",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "The device the runtime opens, or default for the system one.",
        latent: false,
    },
    SettingDef {
        id: "settings.audio_channels",
        name: "Audio channels",
        file: SettingFile::NxrtIni,
        section: "audio",
        key: "channels",
        kind: SettingKind::Select,
        allowed: &["2", "6"],
        default: "2",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "Speaker layout used by the game audio renderer. 5.1 surround requires your Windows output device to be configured for 5.1.",
        latent: false,
    },
    SettingDef {
        id: "settings.out_latency",
        name: "Audio latency (ms)",
        file: SettingFile::NxrtIni,
        section: "audio",
        key: "out_latency_ms",
        kind: SettingKind::Number,
        allowed: &[],
        default: "30",
        min: Some(5),
        max: Some(200),
        step: Some(1),
        unit: Some("ms"),
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "Output latency in milliseconds. Lower is tighter, at the cost of dropouts.",
        latent: false,
    },
    SettingDef {
        id: "settings.save_dir",
        name: "Save folder",
        file: SettingFile::NxrtIni,
        section: "fs",
        key: "save_dir",
        kind: SettingKind::Path,
        allowed: &[],
        default: "",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "",
        latent: false,
    },
    SettingDef {
        id: "settings.controls",
        name: "Controls file",
        file: SettingFile::NxrtIni,
        section: "play",
        key: "controls",
        kind: SettingKind::Path,
        allowed: &[],
        default: "controls.ini",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "Where the game keeps its bindings. It writes the file on its first start.",
        latent: false,
    },
    SettingDef {
        id: "settings.log_path",
        name: "Log file",
        file: SettingFile::NxrtIni,
        section: "log",
        key: "path",
        kind: SettingKind::Path,
        allowed: &[],
        default: "nxrt.log",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "The runtime writes its log here, relative to the run folder.",
        latent: false,
    },
    SettingDef {
        id: "settings.game_lang",
        name: "Game language",
        file: SettingFile::NxrtIni,
        section: "system",
        key: "language",
        kind: SettingKind::Select,
        allowed: &[
            "SimplifiedChinese",
            "TraditionalChinese",
            "AmericanEnglish",
            "BritishEnglish",
            "Japanese",
            "French",
            "German",
            "Italian",
            "Spanish",
            "LatinAmericanSpanish",
            "Korean",
            "auto",
        ],
        default: "auto",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "The language of the game's text and voices. Automatic uses your Windows display language when the game has it, else English. Applies at the next start of the game.",
        latent: false,
    },
    SettingDef {
        id: "settings.nav_overlay",
        name: "3D scene navigation",
        file: SettingFile::NxrtIni,
        section: "xc2",
        key: "nav_overlay",
        kind: SettingKind::Toggle,
        allowed: &["0", "1"],
        default: "1",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "Enable 3D objective beacons and the ground guide ribbon (press F3 in-game to cycle modes, Shift+F3 to cycle the color). The destination picker has its own switch.",
        latent: false,
    },
    SettingDef {
        id: "settings.nav_picker",
        name: "Destination picker",
        file: SettingFile::NxrtIni,
        section: "xc2",
        key: "nav_picker",
        kind: SettingKind::Toggle,
        allowed: &["0", "1"],
        default: "1",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "Enable the searchable Skip Travel picker (press F4 or ZL+R3 in-game). While off, those inputs reach the game and no picker window takes input.",
        latent: false,
    },
    SettingDef {
        id: "settings.nav_color",
        name: "Navigation ribbon color",
        file: SettingFile::NxrtIni,
        section: "xc2",
        key: "nav_color",
        kind: SettingKind::Select,
        allowed: &["aegis", "crimson", "auto", "cyan"],
        default: "aegis",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "Choose the color scheme for the floating 3D guide ribbon (press Shift+F3 in-game to cycle live).",
        latent: false,
    },
    SettingDef {
        id: "settings.voice_subtitles",
        name: "Party voice subtitles",
        file: SettingFile::NxrtIni,
        section: "xc2",
        key: "voice_subtitles",
        kind: SettingKind::Toggle,
        allowed: &["0", "1"],
        default: "1",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "Enable real-time combat tactical cards and post-battle banter subtitles (press F5 in-game to toggle). Import a local subtitle pack on the Play page first.",
        latent: false,
    },
    SettingDef {
        id: "settings.voice_density",
        name: "Voice subtitle density",
        file: SettingFile::NxrtIni,
        section: "xc2",
        key: "voice_density",
        kind: SettingKind::Select,
        allowed: &["full", "balanced", "minimal"],
        default: "full",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "Choose which combat voice categories are shown (press Shift+F5 in-game to cycle).",
        latent: false,
    },
    SettingDef {
        id: "settings.voice_lang",
        name: "Voice subtitle language",
        file: SettingFile::NxrtIni,
        section: "xc2",
        key: "voice_lang",
        kind: SettingKind::Select,
        allowed: &["zh_hans", "zh_hant", "en", "ja"],
        default: "zh_hans",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "Selects which subtitle language to load from voice_subtitles/. Compatible with both Japanese and English voice audio.",
        latent: false,
    },
    SettingDef {
        id: "settings.pbr_world",
        name: "World LOD, grass and shadows",
        file: SettingFile::NxrtIni,
        section: "pbr",
        key: "world",
        kind: SettingKind::Toggle,
        allowed: &["0", "1"],
        default: "0",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Master switch for the Xenoblade 2 world enhancements: multi-ring grass distance, shadow distance and quality, model and map LOD, and optional NPC spawn distance. Off by default and independent of the PBR lighting switch; the in-game F1 menu can toggle it live. Legacy [xc2] draw_distance is read only as a fallback when [pbr] world is absent. Writes [pbr] world.",
        latent: false,
    },
    SettingDef {
        id: "settings.pbr_grass_distance",
        name: "Grass distance",
        file: SettingFile::NxrtIni,
        section: "pbr",
        key: "grass_distance",
        kind: SettingKind::Select,
        allowed: &["0.5", "1.0", "1.6", "2.0", "2.5", "3.0", "3.5", "4.0"],
        default: "1.6",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "How far grass and plants are drawn while World is on (stock 1.0x, range 0.5x to 4.0x). After switching World on, the full distance arrives with the next area load. Writes [pbr] grass_distance.",
        latent: false,
    },
    SettingDef {
        id: "settings.pbr_shadow_distance",
        name: "Shadow distance",
        file: SettingFile::NxrtIni,
        section: "pbr",
        key: "shadow_distance",
        kind: SettingKind::Select,
        allowed: &["0.5", "1.0", "1.5", "2.0", "2.5"],
        default: "1.5",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "How far shadows are drawn while World is on (stock 1.0x, range 0.5x to 2.5x). Moves the shadow cascade splits and cache together; farther costs more GPU time. Writes [pbr] shadow_distance.",
        latent: false,
    },
    SettingDef {
        id: "settings.pbr_shadow_quality",
        name: "Shadow quality",
        file: SettingFile::NxrtIni,
        section: "pbr",
        key: "shadow_quality",
        kind: SettingKind::Select,
        allowed: &["1", "2", "4"],
        default: "2",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Shadow map resolution as a multiplier of the stock 1024 map while World is on (range 1x to 4x). The in-game F1 menu offers 1x, 2x and 4x; a value set in the Graphics Tuner is read as it is. Higher is sharper and costs more GPU time; 4x is heavy. Writes [pbr] shadow_quality.",
        latent: false,
    },
    SettingDef {
        id: "settings.xc2_lod_dist_mult",
        name: "Model and map LOD distance",
        file: SettingFile::NxrtIni,
        section: "xc2",
        key: "lod_dist_mult",
        kind: SettingKind::Select,
        allowed: &["1.0", "1.5", "2.0", "3.0", "4.0", "5.0"],
        default: "3.0",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Scales model, prop and ScnObjMap detail and culling distances while World is on (stock 1.0x, range 1.0x to 5.0x). The in-game F1 menu applies it live. Writes [xc2] lod_dist_mult.",
        latent: false,
    },
    SettingDef {
        id: "settings.xc2_lod_smart_cap",
        name: "Cap far LOD at 360 m",
        file: SettingFile::NxrtIni,
        section: "xc2",
        key: "lod_smart_cap",
        kind: SettingKind::Toggle,
        allowed: &["0", "1"],
        default: "1",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Caps scaled ScnObjMap far-horizon LOD thresholds at 360 m while World is on. Chunks that were already farther keep their stock distance. Writes [xc2] lod_smart_cap.",
        latent: false,
    },
    SettingDef {
        id: "settings.xc2_lod_affect_shadow",
        name: "Apply LOD scaling to shadows",
        file: SettingFile::NxrtIni,
        section: "xc2",
        key: "lod_affect_shadow",
        kind: SettingKind::Toggle,
        allowed: &["0", "1"],
        default: "0",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Also scales the ScnObjMap shadow-cascade geometry LOD pass while World is on. Costs more GPU and CPU time in towns. Writes [xc2] lod_affect_shadow.",
        latent: false,
    },
    SettingDef {
        id: "settings.xc2_npc_dist_mult",
        name: "NPC spawn distance",
        file: SettingFile::NxrtIni,
        section: "xc2",
        key: "npc_dist_mult",
        kind: SettingKind::Select,
        allowed: &["1.0", "1.5", "2.0", "3.0", "4.0"],
        default: "1.0",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Scales NPC, crowd and field-entity spawn and despawn distances while World is on (stock 1.0x, range 1.0x to 4.0x). Values above 1.0x increase actor-pool use; keep pool guard on. Writes [xc2] npc_dist_mult.",
        latent: false,
    },
    SettingDef {
        id: "settings.xc2_npc_pool_guard",
        name: "NPC pool guard",
        file: SettingFile::NxrtIni,
        section: "xc2",
        key: "npc_pool_guard",
        kind: SettingKind::Toggle,
        allowed: &["0", "1"],
        default: "1",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "When NPC distance is above 1.0x, keeps field entities, enemies and Unique Monsters at 1.0x and caps background crowd NPCs at 1.25x, while named NPCs scale fully. Prevents actor-pool exhaustion. Writes [xc2] npc_pool_guard.",
        latent: false,
    },
    SettingDef {
        id: "settings.pbr_tex_override",
        name: "Texture replacement (T3)",
        file: SettingFile::NxrtIni,
        section: "pbr",
        key: "tex_override",
        kind: SettingKind::Toggle,
        allowed: &["0", "1"],
        default: "0",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Optional texture replacement, off by default. When on, the runtime indexes matching .dds and .png overrides by 16-hex texture hash from the texture folder at the next game start. The in-game T3 checkbox can still toggle it live during play. Writes [pbr] tex_override.",
        latent: false,
    },
    SettingDef {
        id: "settings.pbr_tex_override_dir",
        name: "Texture override folder",
        file: SettingFile::NxrtIni,
        section: "pbr",
        key: "tex_override_dir",
        kind: SettingKind::Path,
        allowed: &[],
        default: "",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Folder the runtime reads texture packs from. Leave empty to use <install>/tex_override. Prefer an absolute path; a relative path is resolved against the runtime working directory. Applies at the next game start. Writes [pbr] tex_override_dir.",
        latent: false,
    },
    SettingDef {
        id: "settings.pbr_workbench",
        name: "PBR workbench",
        file: SettingFile::NxrtIni,
        section: "pbr",
        key: "workbench",
        kind: SettingKind::Toggle,
        allowed: &["0", "1"],
        default: "0",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: true,
        restart_scope: Some("game"),
        rebuild_required: false,
        tooltip: "Enable the optional PBR texture workbench. Restart the game, then open the End panel and select Open Workbench.",
        latent: false,
    },
    SettingDef {
        id: "config.lang",
        name: "Interface language",
        file: SettingFile::LauncherJson,
        section: "",
        key: "lang",
        kind: SettingKind::Language,
        allowed: &["en", "zh"],
        default: "",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: Some("launcher"),
        rebuild_required: false,
        tooltip: "Switches at once, without restarting. Packs in locales/ are found on the next start.",
        latent: false,
    },
    SettingDef {
        id: "config.repo_dir",
        name: "Repository folder",
        file: SettingFile::LauncherJson,
        section: "",
        key: "repo_dir",
        kind: SettingKind::Path,
        allowed: &[],
        default: "",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "The checkout of this project that setup builds in.",
        latent: false,
    },
    SettingDef {
        id: "config.game_dir",
        name: "Run folder",
        file: SettingFile::LauncherJson,
        section: "",
        key: "game_dir",
        kind: SettingKind::Path,
        allowed: &[],
        default: "",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "Holds nxrt.ini, controls.ini, nxrt.log and the saves.",
        latent: false,
    },
    SettingDef {
        id: "config.jobs",
        name: "Build processes",
        file: SettingFile::LauncherJson,
        section: "",
        key: "jobs",
        kind: SettingKind::Number,
        allowed: &[],
        default: "0",
        min: Some(0),
        max: Some(256),
        step: Some(1),
        unit: Some("threads"),
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "0: one fewer than your CPU threads. Lower it if the PC runs out of memory while building.",
        latent: false,
    },
    SettingDef {
        id: "config.minimize_on_play",
        name: "Minimise while the game runs",
        file: SettingFile::LauncherJson,
        section: "",
        key: "minimize_on_play",
        kind: SettingKind::Toggle,
        allowed: &["0", "1"],
        default: "0",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "",
        latent: false,
    },
    SettingDef {
        id: "config.runner",
        name: "Runner (Wine / Proton)",
        file: SettingFile::LauncherJson,
        section: "",
        key: "runner",
        kind: SettingKind::Text,
        allowed: &[],
        default: "",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "The command that starts xc2_boot.exe on Linux, for example umu-run (Proton) or wine. Empty: Steam's Proton, then umu-run, then wine. The xc2_boot.exe path is appended.",
        latent: false,
    },
    SettingDef {
        id: "config.dump_dir",
        name: "Game files (dump) folder",
        file: SettingFile::LauncherJson,
        section: "",
        key: "dump_dir",
        kind: SettingKind::Path,
        allowed: &[],
        default: "",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "",
        latent: false,
    },
    SettingDef {
        id: "config.skip_update_check",
        name: "Check when the launcher starts",
        file: SettingFile::LauncherJson,
        section: "",
        key: "skip_update_check",
        kind: SettingKind::Toggle,
        allowed: &["0", "1"],
        default: "0",
        min: None,
        max: None,
        step: None,
        unit: None,
        restart_required: false,
        restart_scope: None,
        rebuild_required: false,
        tooltip: "Check when the launcher starts",
        latent: false,
    },
];

/// The complete typed settings model: one [`SettingDef`] per setting.
#[derive(Clone, Copy, Debug, Default)]
pub struct SettingsModel;

impl SettingsModel {
    /// Every definition, including the latent DLSS reference. Order is the upstream page order.
    pub const fn definitions(self) -> &'static [SettingDef] {
        DEFINITIONS
    }

    pub fn find(self, id: &str) -> Option<&'static SettingDef> {
        DEFINITIONS.iter().find(|def| def.id == id)
    }

    pub fn persisted(self) -> impl Iterator<Item = &'static SettingDef> {
        DEFINITIONS.iter().filter(|def| !def.latent)
    }
}

pub const SETTINGS_MODEL: SettingsModel = SettingsModel;

pub fn find(id: &str) -> Option<&'static SettingDef> {
    SETTINGS_MODEL.find(id)
}

pub fn persisted() -> impl Iterator<Item = &'static SettingDef> {
    SETTINGS_MODEL.persisted()
}

/// Normalise one registry value, or `None` for an unknown id.
pub fn normalize(id: &str, value: &str) -> Option<String> {
    find(id).map(|def| def.normalize(value))
}

/// Validate one registry value, or reject an unknown id.
pub fn validate(id: &str, value: &str) -> Result<(), String> {
    find(id)
        .ok_or_else(|| format!("unknown setting {id:?}"))?
        .validate(value)
}

/// Validate and convert one registry value for writing.
pub fn prepare_write(id: &str, value: &str) -> Result<String, String> {
    find(id)
        .ok_or_else(|| format!("unknown setting {id:?}"))?
        .prepare_write(value)
}

pub fn truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Display text for one select option. The persisted value stays the registry value; only a few
/// settings need a short explanation that the raw value does not carry.
pub fn option_label(id: &str, value: &str) -> String {
    match (id, value) {
        ("settings.prep_mode", "smooth") => "Smooth (prioritize upcoming draws)".into(),
        ("settings.prep_mode", _) => "Balanced (default)".into(),
        ("settings.mirror_capture", "auto") => "Auto (NVIDIA default)".into(),
        ("settings.mirror_capture", "on") => "On (force; uses video memory)".into(),
        ("settings.mirror_capture", "off") => "Off (read the live pool)".into(),
        ("settings.present_ahead", "auto") => "Auto (NVIDIA default: 1)".into(),
        ("settings.present_ahead", "0") => "0 (wait for each present)".into(),
        ("settings.present_ahead", "1") => "1 (one frame ahead)".into(),
        ("settings.present_ahead", "2") => "2 (two frames ahead)".into(),
        ("settings.present_ahead", "3") => "3 (three frames ahead)".into(),
        ("settings.pbr_grass_distance", "0.5") => "0.5x (minimum)".into(),
        ("settings.pbr_grass_distance", "1.0") => "1.0x (stock)".into(),
        ("settings.pbr_grass_distance", "1.6") => "1.6x (default)".into(),
        ("settings.pbr_grass_distance", "4.0") => "4.0x (maximum)".into(),
        ("settings.pbr_grass_distance", other) => format!("{other}x"),
        ("settings.pbr_shadow_distance", "0.5") => "0.5x (minimum)".into(),
        ("settings.pbr_shadow_distance", "1.0") => "1.0x (stock)".into(),
        ("settings.pbr_shadow_distance", "1.5") => "1.5x (default)".into(),
        ("settings.pbr_shadow_distance", "2.5") => "2.5x (maximum)".into(),
        ("settings.pbr_shadow_distance", other) => format!("{other}x"),
        ("settings.pbr_shadow_quality", "1") => "1x (stock, 1024)".into(),
        ("settings.pbr_shadow_quality", "2") => "2x (2048, default)".into(),
        ("settings.pbr_shadow_quality", "4") => "4x (4096, heavy)".into(),
        ("settings.pbr_shadow_quality", other) => format!("{other}x"),
        ("settings.xc2_lod_dist_mult", "1.0") => "1.0x (stock)".into(),
        ("settings.xc2_lod_dist_mult", "3.0") => "3.0x (default)".into(),
        ("settings.xc2_lod_dist_mult", "5.0") => "5.0x (maximum)".into(),
        ("settings.xc2_lod_dist_mult", other) => format!("{other}x"),
        ("settings.xc2_npc_dist_mult", "1.0") => "1.0x (stock, default)".into(),
        ("settings.xc2_npc_dist_mult", "4.0") => "4.0x (maximum)".into(),
        ("settings.xc2_npc_dist_mult", other) => format!("{other}x"),
        _ => value.to_string(),
    }
}

fn float_choice_range(id: &str) -> Option<(f64, f64)> {
    match id {
        "settings.pbr_grass_distance" => Some((0.5, 4.0)),
        "settings.pbr_shadow_distance" => Some((0.5, 2.5)),
        "settings.pbr_shadow_quality" => Some((1.0, 4.0)),
        "settings.xc2_lod_dist_mult" => Some((1.0, 5.0)),
        "settings.xc2_npc_dist_mult" => Some((1.0, 4.0)),
        _ => None,
    }
}

fn canonical_decimal(value: f64) -> String {
    let rounded = (value * 100.0).round() / 100.0;
    if (rounded - rounded.round()).abs() < 1e-9 {
        format!("{rounded:.1}")
    } else {
        let text = format!("{rounded:.2}");
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn normalize_float_choice(def: &SettingDef, value: &str) -> Option<String> {
    let (min, max) = float_choice_range(def.id)?;
    let Ok(parsed) = value.parse::<f64>() else {
        return Some(def.default.to_string());
    };
    if !parsed.is_finite() {
        return Some(def.default.to_string());
    }
    let clamped = parsed.clamp(min, max);
    let rounded = (clamped * 100.0).round() / 100.0;
    for option in def.allowed {
        if let Ok(preset) = option.parse::<f64>() {
            if (preset - rounded).abs() < 0.005 {
                return Some((*option).to_string());
            }
        }
    }
    Some(canonical_decimal(rounded))
}

/// Upstream `voice_lang` aliases and the installed-pack stem rule.
pub fn normalize_voice_lang(value: &str) -> String {
    let s = value.trim().to_ascii_lowercase();
    match s.as_str() {
        "zh_cn" | "zh-cn" | "zh_hans" | "zh-hans" => "zh_hans".into(),
        "zh_tw" | "zh-tw" | "zh_hant" | "zh-hant" => "zh_hant".into(),
        "jp" => "ja".into(),
        _ if valid_voice_code(&s) => s,
        _ => "zh_hans".into(),
    }
}

fn validate_voice_code(value: &str) -> Result<(), String> {
    if valid_voice_code(value) {
        Ok(())
    } else {
        Err("expected a voice pack stem such as zh_hans, en, ja or a pack code".into())
    }
}

fn valid_voice_code(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

fn valid_locale_code(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(id: &str, value: &str) -> String {
        find(id).unwrap().normalize(value)
    }

    #[test]
    fn typed_settings_model_exposes_all_definitions() {
        assert_eq!(SETTINGS_MODEL.definitions().len(), 49);
        assert_eq!(SETTINGS_MODEL.persisted().count(), 48);
        assert!(SETTINGS_MODEL.find("settings.fps").is_some());
        assert!(SETTINGS_MODEL.find("no.such.key").is_none());
    }

    #[test]
    fn world_texture_and_workbench_settings_match_the_runtime_keys() {
        let world = find("settings.pbr_world").unwrap();
        assert_eq!((world.section, world.key), ("pbr", "world"));
        assert_eq!(world.kind, SettingKind::Toggle);
        assert_eq!(world.default, "0");
        assert_eq!(n("settings.pbr_world", "true"), "1");
        assert_eq!(world.prepare_write("yes").unwrap(), "1");
        assert_eq!(world.prepare_write("off").unwrap(), "0");

        let grass = find("settings.pbr_grass_distance").unwrap();
        assert_eq!((grass.section, grass.key), ("pbr", "grass_distance"));
        assert_eq!(grass.default, "1.6");
        assert_eq!(n("settings.pbr_grass_distance", ""), "1.6");
        assert_eq!(n("settings.pbr_grass_distance", "2.0"), "2.0");
        assert_eq!(n("settings.pbr_grass_distance", "2.00"), "2.0");
        assert_eq!(n("settings.pbr_grass_distance", "1.70"), "1.7");
        assert_eq!(grass.prepare_write("1.70").unwrap(), "1.7");
        assert_eq!(n("settings.pbr_grass_distance", "9.0"), "4.0");
        assert_eq!(n("settings.pbr_grass_distance", "bad"), "1.6");
        assert!(grass.validate("0.5").is_ok());
        assert!(grass.validate("4.0").is_ok());
        assert!(grass.validate("0.4").unwrap_err().contains("minimum 0.5"));
        assert!(grass.validate("4.1").unwrap_err().contains("maximum 4.0"));

        let shadow = find("settings.pbr_shadow_distance").unwrap();
        assert_eq!((shadow.section, shadow.key), ("pbr", "shadow_distance"));
        assert_eq!(shadow.default, "1.5");
        assert!(shadow.validate("0.5").is_ok());
        assert!(shadow.validate("2.5").is_ok());
        assert!(shadow.validate("2.6").is_err());

        let quality = find("settings.pbr_shadow_quality").unwrap();
        assert_eq!((quality.section, quality.key), ("pbr", "shadow_quality"));
        assert_eq!(quality.default, "2");
        assert_eq!(quality.options(), ["1", "2", "4"]);
        assert_eq!(n("settings.pbr_shadow_quality", "3"), "3.0");
        assert!(quality.validate("4").is_ok());
        assert!(quality.validate("5").is_err());
        assert_eq!(
            option_label("settings.pbr_shadow_quality", "2"),
            "2x (2048, default)"
        );

        let lod = find("settings.xc2_lod_dist_mult").unwrap();
        assert_eq!((lod.section, lod.key), ("xc2", "lod_dist_mult"));
        assert_eq!(lod.default, "3.0");
        assert!(lod.validate("1.0").is_ok());
        assert!(lod.validate("5.0").is_ok());
        assert!(lod.validate("0.9").is_err());
        assert!(lod.validate("5.1").is_err());

        let cap = find("settings.xc2_lod_smart_cap").unwrap();
        assert_eq!((cap.section, cap.key), ("xc2", "lod_smart_cap"));
        assert_eq!(cap.default, "1");
        assert_eq!(n("settings.xc2_lod_smart_cap", "off"), "0");
        let affect = find("settings.xc2_lod_affect_shadow").unwrap();
        assert_eq!((affect.section, affect.key), ("xc2", "lod_affect_shadow"));
        assert_eq!(affect.default, "0");

        let npc = find("settings.xc2_npc_dist_mult").unwrap();
        assert_eq!((npc.section, npc.key), ("xc2", "npc_dist_mult"));
        assert_eq!(npc.default, "1.0");
        assert!(npc.validate("1.0").is_ok());
        assert!(npc.validate("4.0").is_ok());
        assert!(npc.validate("0.9").is_err());
        let guard = find("settings.xc2_npc_pool_guard").unwrap();
        assert_eq!((guard.section, guard.key), ("xc2", "npc_pool_guard"));
        assert_eq!(guard.default, "1");

        let texture = find("settings.pbr_tex_override").unwrap();
        assert_eq!((texture.section, texture.key), ("pbr", "tex_override"));
        assert_eq!(texture.default, "0");
        assert_eq!(n("settings.pbr_tex_override", "on"), "1");
        let texture_dir = find("settings.pbr_tex_override_dir").unwrap();
        assert_eq!(
            (texture_dir.section, texture_dir.key),
            ("pbr", "tex_override_dir")
        );
        assert_eq!(texture_dir.kind, SettingKind::Path);
        assert_eq!(texture_dir.default, "");
        assert_eq!(
            texture_dir.prepare_write(r"C:\packs\tex").unwrap(),
            "C:/packs/tex"
        );
        let workbench = find("settings.pbr_workbench").unwrap();
        assert_eq!((workbench.section, workbench.key), ("pbr", "workbench"));
        assert_eq!(workbench.default, "0");
        assert_eq!(n("settings.pbr_workbench", "false"), "0");

        for removed in [
            "grass_dist_mult",
            "grass_heap_extra_mb",
            "shadow_enhance",
            "shadow_res_mode",
            "char_shadow_mode",
            "shadow_full_res",
        ] {
            assert!(
                !DEFINITIONS
                    .iter()
                    .any(|def| def.section == "xc2" && def.key == removed),
                "removed legacy key {removed} is still exposed"
            );
        }
    }

    #[test]
    fn fps_matches_the_upstream_read_normalisation() {
        assert_eq!(n("settings.fps", "30"), "0");
        assert_eq!(n("settings.fps", "0"), "0");
        assert_eq!(n("settings.fps", "90"), "90");
        assert_eq!(n("settings.fps", "120"), "120");
        assert_eq!(n("settings.fps", "45"), "60");
        assert_eq!(n("settings.fps", ""), "60");
    }

    #[test]
    fn ultrawide_and_present_mode_normalise_like_upstream() {
        assert_eq!(n("settings.ultrawide", "off"), "off");
        assert_eq!(n("settings.ultrawide", "0"), "off");
        assert_eq!(n("settings.ultrawide", "false"), "off");
        assert_eq!(n("settings.ultrawide", "yes"), "auto");
        assert_eq!(n("settings.present_mode", ""), "fifo");
        assert_eq!(n("settings.present_mode", "mailbox"), "mailbox");
    }

    #[test]
    fn prep_mode_defaults_to_balanced_and_accepts_only_smooth() {
        let def = find("settings.prep_mode").unwrap();
        assert_eq!(def.section, "nvn");
        assert_eq!(def.key, "prep_mode");
        assert_eq!(def.default, "balanced");
        assert_eq!(def.options(), ["balanced", "smooth"]);
        assert!(def.restart_required);
        assert_eq!(def.restart_scope, Some("game"));
        assert!(!def.rebuild_required);
        assert_eq!(n("settings.prep_mode", ""), "balanced");
        assert_eq!(n("settings.prep_mode", "balanced"), "balanced");
        assert_eq!(n("settings.prep_mode", "Smooth"), "smooth");
        assert_eq!(n("settings.prep_mode", "unexpected"), "balanced");
        assert!(def.validate("balanced").is_ok());
        assert!(def.validate("smooth").is_ok());
        // The runtime reads an unknown value as the default, so the launcher normalises to it too.
        assert_eq!(def.prepare_write("anything else").unwrap(), "balanced");
        assert_eq!(
            option_label("settings.prep_mode", "balanced"),
            "Balanced (default)"
        );
        assert_eq!(
            option_label("settings.prep_mode", "smooth"),
            "Smooth (prioritize upcoming draws)"
        );
        assert_eq!(option_label("settings.fps", "60"), "60");
    }

    #[test]
    fn renderer_controls_keep_auto_and_map_runtime_spellings() {
        let capture = find("settings.mirror_capture").unwrap();
        assert_eq!(capture.section, "nvn");
        assert_eq!(capture.key, "mirror_capture");
        assert_eq!(capture.default, "auto");
        assert!(capture.restart_required);
        assert_eq!(n("settings.mirror_capture", "auto"), "auto");
        assert_eq!(n("settings.mirror_capture", "true"), "on");
        assert_eq!(n("settings.mirror_capture", "0"), "off");
        assert_eq!(n("settings.mirror_capture", ""), "off");

        let ahead = find("settings.present_ahead").unwrap();
        assert_eq!(ahead.section, "nvn");
        assert_eq!(ahead.key, "present_ahead");
        assert_eq!(ahead.default, "auto");
        assert!(ahead.restart_required);
        assert_eq!(n("settings.present_ahead", "auto"), "auto");
        assert_eq!(n("settings.present_ahead", "3"), "3");
        assert_eq!(n("settings.present_ahead", "-2"), "0");
        assert_eq!(n("settings.present_ahead", "9"), "3");
        assert_eq!(n("settings.present_ahead", ""), "1");
        assert_eq!(n("settings.present_ahead", "later"), "1");

        assert_eq!(
            option_label("settings.mirror_capture", "auto"),
            "Auto (NVIDIA default)"
        );
        assert_eq!(
            option_label("settings.present_ahead", "auto"),
            "Auto (NVIDIA default: 1)"
        );
    }

    #[test]
    fn hwdec_backend_accepts_the_four_backends_and_maps_aliases() {
        let hwdec = find("settings.hwdec_backend").unwrap();
        assert_eq!(hwdec.section, "media");
        assert_eq!(hwdec.key, "hwdec_backend");
        assert_eq!(hwdec.default, "auto");
        assert!(hwdec.restart_required);
        assert_eq!(hwdec.restart_scope, Some("game"));
        assert_eq!(n("settings.hwdec_backend", "auto"), "auto");
        assert_eq!(n("settings.hwdec_backend", "vulkan"), "vulkan");
        assert_eq!(n("settings.hwdec_backend", "cuda"), "cuda");
        assert_eq!(n("settings.hwdec_backend", "nvdec"), "cuda");
        assert_eq!(n("settings.hwdec_backend", "d3d11va"), "d3d11va");
        assert_eq!(n("settings.hwdec_backend", "d3d11"), "d3d11va");
        assert_eq!(n("settings.hwdec_backend", "bogus"), "auto");
    }

    #[test]
    fn audio_channels_normalise_to_two_unless_six() {
        assert_eq!(n("settings.audio_channels", "6"), "6");
        assert_eq!(n("settings.audio_channels", "3"), "2");
        assert_eq!(n("settings.audio_channels", ""), "2");
    }

    #[test]
    fn voice_language_aliases_are_preserved_or_rewritten() {
        assert_eq!(n("settings.voice_lang", "zh_cn"), "zh_hans");
        assert_eq!(n("settings.voice_lang", "zh-cn"), "zh_hans");
        assert_eq!(n("settings.voice_lang", "zh_tw"), "zh_hant");
        assert_eq!(n("settings.voice_lang", "zh-hant"), "zh_hant");
        assert_eq!(n("settings.voice_lang", "jp"), "ja");
        assert_eq!(n("settings.voice_lang", "en"), "en");
        assert_eq!(n("settings.voice_lang", "fr_unburger"), "fr_unburger");
        assert_eq!(n("settings.voice_lang", "not a code!"), "zh_hans");
    }

    #[test]
    fn nav_color_and_toggles_follow_upstream() {
        assert_eq!(n("settings.nav_color", "Crimson"), "crimson");
        assert_eq!(n("settings.nav_color", "cyan"), "cyan");
        assert_eq!(n("settings.nav_color", "purple"), "aegis");
        assert_eq!(n("settings.nav_overlay", "yes"), "1");
        assert_eq!(n("settings.nav_overlay", "off"), "0");
        assert_eq!(n("settings.nav_picker", "on"), "1");
        assert_eq!(n("settings.nav_picker", "no"), "0");
        assert_eq!(n("config.skip_update_check", "true"), "1");
    }

    #[test]
    fn skip_update_check_is_presented_as_an_inverted_toggle() {
        let skip = find("config.skip_update_check").unwrap();
        assert!(!skip.toggle_checked("1"));
        assert!(skip.toggle_checked("0"));
        assert_eq!(skip.toggle_value(true), "0");
        assert_eq!(skip.toggle_value(false), "1");

        let overlay = find("settings.nav_overlay").unwrap();
        assert!(overlay.toggle_checked("1"));
        assert_eq!(overlay.toggle_value(true), "1");

        let picker = find("settings.nav_picker").unwrap();
        assert!(picker.toggle_checked("1"));
        assert_eq!(picker.toggle_value(true), "1");
    }

    #[test]
    fn ranges_are_rejected_with_a_reason() {
        let latency = find("settings.out_latency").unwrap();
        assert!(latency.validate("5").is_ok());
        assert!(latency.validate("200").is_ok());
        assert!(latency.validate("4").unwrap_err().contains("minimum 5"));
        assert!(latency.validate("201").unwrap_err().contains("maximum 200"));
        assert!(latency.validate("abc").is_err());

        let jobs = find("config.jobs").unwrap();
        assert!(jobs.validate("0").is_ok());
        assert!(jobs.validate("256").is_ok());
        assert!(jobs.validate("-1").unwrap_err().contains("minimum 0"));
        assert!(jobs.validate("257").unwrap_err().contains("maximum 256"));
    }

    #[test]
    fn every_setting_and_config_registry_id_is_represented_once() {
        let ids: Vec<&str> = DEFINITIONS.iter().map(|def| def.id).collect();
        assert_eq!(ids.len(), 49);
        for (index, id) in ids.iter().enumerate() {
            assert!(
                !ids[index + 1..].contains(id),
                "duplicate setting definition {id}"
            );
        }
        for id in [
            "settings.resolution",
            "settings.ultrawide",
            "settings.operation_mode",
            "settings.upscaler",
            "settings.lock_render_size",
            "settings.prep_mode",
            "settings.mirror_capture",
            "settings.present_ahead",
            "settings.fsr_dll",
            "settings.dlss_dll_latent",
            "settings.frame_gen",
            "settings.hdr_mode",
            "settings.present_mode",
            "settings.hwdec_backend",
            "settings.fps",
            "settings.vsync_cap",
            "settings.audio_device",
            "settings.audio_channels",
            "settings.out_latency",
            "settings.save_dir",
            "settings.controls",
            "settings.log_path",
            "settings.game_lang",
            "settings.nav_overlay",
            "settings.nav_picker",
            "settings.nav_color",
            "settings.voice_subtitles",
            "settings.voice_density",
            "settings.voice_lang",
            "settings.pbr_world",
            "settings.pbr_grass_distance",
            "settings.pbr_shadow_distance",
            "settings.pbr_shadow_quality",
            "settings.xc2_lod_dist_mult",
            "settings.xc2_lod_smart_cap",
            "settings.xc2_lod_affect_shadow",
            "settings.xc2_npc_dist_mult",
            "settings.xc2_npc_pool_guard",
            "settings.pbr_tex_override",
            "settings.pbr_tex_override_dir",
            "settings.pbr_workbench",
            "config.lang",
            "config.repo_dir",
            "config.game_dir",
            "config.jobs",
            "config.minimize_on_play",
            "config.runner",
            "config.dump_dir",
            "config.skip_update_check",
        ] {
            assert!(find(id).is_some(), "missing definition for {id}");
        }
        assert_eq!(
            DEFINITIONS
                .iter()
                .filter(|def| def.file == SettingFile::LauncherJson)
                .count(),
            8
        );
        assert_eq!(
            DEFINITIONS
                .iter()
                .filter(|def| def.file == SettingFile::ControlsIni)
                .count(),
            2
        );
    }

    #[test]
    fn dlss_folder_is_latent_and_cannot_be_written() {
        let dlss = find("settings.dlss_dll_latent").unwrap();
        assert!(dlss.latent);
        assert_eq!(dlss.file, SettingFile::Latent);
        assert!(dlss.prepare_write("C:/dlss").is_err());
        assert_eq!(persisted().count(), 48);
    }

    #[test]
    fn write_preparation_applies_upstream_conversions() {
        assert_eq!(
            find("settings.audio_channels")
                .unwrap()
                .prepare_write("6")
                .unwrap(),
            "6"
        );
        assert_eq!(
            find("settings.fps").unwrap().prepare_write("30").unwrap(),
            "0"
        );
        assert_eq!(
            find("settings.save_dir")
                .unwrap()
                .prepare_write(r"save\\sub")
                .unwrap(),
            "save//sub"
        );
        assert_eq!(
            find("settings.out_latency")
                .unwrap()
                .prepare_write("030")
                .unwrap(),
            "30"
        );
        assert_eq!(
            find("config.minimize_on_play")
                .unwrap()
                .prepare_write("true")
                .unwrap(),
            "1"
        );
    }
}
