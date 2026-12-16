// SPDX-License-Identifier: GPL-3.0-or-later
//! Host platform seam shared by Linux and Windows.
//!
//! The launcher keeps one codebase. Linux implementations preserve the existing XDG, ELF,
//! process-group and `xdg-open` behavior; Windows implementations provide `%APPDATA%` /
//! `%LOCALAPPDATA%` roots, strict UTF-8/UTF-16 conversion, `CreateProcessW` quoting, Job Object
//! process trees, `LockFileEx`/junction filesystem behavior, PE identity, Windows topology and
//! toolchain/payload resolution. Business modules call this seam instead of scattering raw
//! `cfg(windows)` branches.

pub mod dirs;
pub mod fs;
pub mod image;
pub mod manifests;
pub mod native_windows;
pub mod persistence;
pub mod process;
pub mod shell;
pub mod text;
pub mod toolchain;
pub mod topology;
pub mod updates;
