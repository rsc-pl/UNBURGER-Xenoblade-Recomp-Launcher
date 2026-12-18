// SPDX-License-Identifier: GPL-3.0-or-later
//! Binary entry point. The composition root lives in [`launcher_gui::services`]; widgets only see
//! view models.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

fn main() -> iced::Result {
    launcher_gui::app::run()
}
