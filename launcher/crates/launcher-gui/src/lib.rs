// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Rust + Iced GUI shell for the Xenoblade launcher.
//!
//! The crate is deliberately a *view* layer. It owns tabs, view models, theme choices and native
//! file pickers. It never starts a process, never contains a Proton or Python path and never
//! writes a game file. Mutations are represented by [`model::Action`] values that are disabled
//! with a reason until their provider is available.

pub mod app;
pub mod character_customization;
pub mod message;
pub mod model;
pub mod nav;
pub mod services;
pub mod theme;
pub mod view;

pub use app::App;
pub use message::Message;
pub use nav::Tab;
pub use services::GuiServices;
pub use theme::{GameTheme, GameThemeChoice, MotionChoice, ThemeChoice, UiPreferences};
