// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade 3 (Switch 2 Edition): the factory keyboard/mouse scheme and the F1 page's action labels.
//
// The shared play layer (src/gfx/play) owns the binding engine, the F1 page and the settings file. This
// header only supplies what is game specific: the bindings a fresh controls.ini starts with, the ones a
// file written at an older revision is migrated with, and the words the F1 Keyboard tab shows. It is
// header-only so the game adapter (xc3ns2_core.cpp), the native boot and the runtime tests all describe
// the same table.
//
// The layout follows Xenoblade 2's accepted production scheme so a player moving between the two games keeps
// the same muscle memory: WASD/arrows move, IJKL turn the camera, E / left mouse / Enter confirm,
// Space / Backspace / Esc cancel, the number row carries the face buttons, Q/R are ZL/ZR, Tab is +,
// V is -, the wheel scrolls, Z/C drive d-pad left/right. The mouse camera is implemented in the boot
// (LiveInput), which reads [mouse] camera_capture and stick_scale from this same file.
#pragma once

#include "play/play_types.h"

namespace nxrt::games::xc3ns2 {

// A fresh controls.ini is written from this text (the rest of the file comes from the Settings struct's
// defaults). Every line here is rebindable in the F1 page, which writes the same file.
inline constexpr const char* kXc3SettingsText = R"INI(
[meta]
defaults_rev = 4

[bindings.all]
# movement: WASD and the arrow keys
W = move_forward
S = move_back
A = move_left
D = move_right
Up = move_forward
Down = move_back
Left = move_left
Right = move_right
# camera by keyboard; the mouse drives the right stick separately (see the boot's LiveInput)
I = look_up
K = look_down
J = look_left
L = look_right
# confirm / interact (A): E and the left mouse button
E = btn_a
Mouse1 = btn_a
Return = btn_a
# cancel (B)
Space = btn_b
Backspace = btn_b
Escape = btn_b
# face buttons on the number row
1 = btn_y
2 = btn_a
3 = btn_b
4 = btn_x
# ZL / ZR
Q = btn_zl
R = btn_zr
# shoulders
G = btn_l
F = btn_r
# menu (+), map / minus (-); M carries the left-stick click
Tab = btn_plus
V = btn_minus
M = btn_lstick
# the wheel scrolls the menus; Z/C drive d-pad left/right
WheelUp = dpad_up
WheelDown = dpad_down
Z = dpad_left
C = dpad_right
# right-stick click
Left Ctrl = btn_rstick

[mouse]
# The mouse buttons are bound above and the mouse drives the camera, so it must not also act as a menu
# pointer: with menu_cursor on, the game's touch path takes the left click before the binding sees it.
menu_cursor = 0
)INI";

// The bindings a controls.ini written before revision 4 is migrated with. A file that already has
// [bindings.*] sections (even empty ones, which is what the first XB3 builds wrote) is the whole truth
// about bindings, so the factory text above never reaches it; these additions are what play mode appends
// once, keeping the old file as .bak. One addition per (context, input): a second binding of the same
// input in the same context would be skipped by the migration.
inline constexpr play::GameDefaultAddition kXc3Additions[] = {
    {4, play::Ctx::All, "W", play::Act::MoveForward},
    {4, play::Ctx::All, "S", play::Act::MoveBack},
    {4, play::Ctx::All, "A", play::Act::MoveLeft},
    {4, play::Ctx::All, "D", play::Act::MoveRight},
    {4, play::Ctx::All, "Up", play::Act::MoveForward},
    {4, play::Ctx::All, "Down", play::Act::MoveBack},
    {4, play::Ctx::All, "Left", play::Act::MoveLeft},
    {4, play::Ctx::All, "Right", play::Act::MoveRight},
    {4, play::Ctx::All, "I", play::Act::LookUp},
    {4, play::Ctx::All, "K", play::Act::LookDown},
    {4, play::Ctx::All, "J", play::Act::LookLeft},
    {4, play::Ctx::All, "L", play::Act::LookRight},
    {4, play::Ctx::All, "E", play::Act::BtnA},
    {4, play::Ctx::All, "Mouse1", play::Act::BtnA},
    {4, play::Ctx::All, "Return", play::Act::BtnA},
    {4, play::Ctx::All, "Space", play::Act::BtnB},
    {4, play::Ctx::All, "Backspace", play::Act::BtnB},
    {4, play::Ctx::All, "Escape", play::Act::BtnB},
    {4, play::Ctx::All, "1", play::Act::BtnY},
    {4, play::Ctx::All, "2", play::Act::BtnA},
    {4, play::Ctx::All, "3", play::Act::BtnB},
    {4, play::Ctx::All, "4", play::Act::BtnX},
    {4, play::Ctx::All, "Q", play::Act::BtnZL},
    {4, play::Ctx::All, "R", play::Act::BtnZR},
    {4, play::Ctx::All, "G", play::Act::BtnL},
    {4, play::Ctx::All, "F", play::Act::BtnR},
    {4, play::Ctx::All, "Tab", play::Act::BtnPlus},
    {4, play::Ctx::All, "V", play::Act::BtnMinus},
    {4, play::Ctx::All, "M", play::Act::BtnLStick},
    {4, play::Ctx::All, "WheelUp", play::Act::DpadUp},
    {4, play::Ctx::All, "WheelDown", play::Act::DpadDown},
    {4, play::Ctx::All, "Z", play::Act::DpadLeft},
    {4, play::Ctx::All, "C", play::Act::DpadRight},
    {4, play::Ctx::All, "Left Ctrl", play::Act::BtnRStick},
    // No Ctx::Menu rows: XB3 names no frame_update site, so play mode's context never leaves Ctx::Menu and a menu-layer
    // binding for A/D/Wheel would shadow the all-layer movement bindings for the whole run (see the factory text).
};

// The settings a later revision changed for a file that still holds the old factory value. Revision 4
// is the first XB3 keyboard/mouse scheme; the earlier XB3 files (rev 3) had the mouse as a menu pointer.
inline constexpr play::GameDefaultChange kXc3Changes[] = {
    {4, "mouse", "menu_cursor", "1", "0"},
};

// The F1 Keyboard tab's rows. Face buttons keep their printed names; the groups are the page's headings.
inline constexpr play::GameActLabel kXc3Labels[] = {
    {play::Act::MoveForward, "前进", "移动"},
    {play::Act::MoveBack, "后退", "移动"},
    {play::Act::MoveLeft, "左移", "移动"},
    {play::Act::MoveRight, "右移", "移动"},
    {play::Act::LookUp, "视角上", "视角"},
    {play::Act::LookDown, "视角下", "视角"},
    {play::Act::LookLeft, "视角左", "视角"},
    {play::Act::LookRight, "视角右", "视角"},
    {play::Act::BtnA, "确认 / 交互 (A)", "按键"},
    {play::Act::BtnB, "取消 (B)", "按键"},
    {play::Act::BtnX, "X", "按键"},
    {play::Act::BtnY, "Y", "按键"},
    {play::Act::BtnL, "L", "按键"},
    {play::Act::BtnR, "R", "按键"},
    {play::Act::BtnZL, "ZL", "按键"},
    {play::Act::BtnZR, "ZR", "按键"},
    {play::Act::BtnPlus, "菜单 (+)", "按键"},
    {play::Act::BtnMinus, "地图 (-)", "按键"},
    {play::Act::BtnLStick, "左摇杆按下", "按键"},
    {play::Act::BtnRStick, "右摇杆按下", "按键"},
    {play::Act::DpadUp, "十字键 上", "按键"},
    {play::Act::DpadDown, "十字键 下", "按键"},
    {play::Act::DpadLeft, "十字键 左", "按键"},
    {play::Act::DpadRight, "十字键 右", "按键"},
};

// The registered game's factory table (nxrt/game.h Info::play_defaults).
inline const play::GameDefaults& play_defaults() {
    static const play::GameVocabulary vocabulary = [] {
        play::GameVocabulary v;
        v.labels = kXc3Labels;
        v.label_count = static_cast<unsigned>(sizeof kXc3Labels / sizeof kXc3Labels[0]);
        return v;
    }();
    static const play::GameDefaults defaults = [] {
        play::GameDefaults g;
        g.settings_text = kXc3SettingsText;
        g.defaults_rev = 4;
        g.additions = kXc3Additions;
        g.addition_count = static_cast<unsigned>(sizeof kXc3Additions / sizeof kXc3Additions[0]);
        g.vocabulary = &vocabulary;
        g.changes = kXc3Changes;
        g.change_count = static_cast<unsigned>(sizeof kXc3Changes / sizeof kXc3Changes[0]);
        return g;
    }();
    return defaults;
}

}  // namespace nxrt::games::xc3ns2
