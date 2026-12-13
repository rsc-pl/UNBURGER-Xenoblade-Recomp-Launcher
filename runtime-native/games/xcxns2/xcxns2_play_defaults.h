// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade X Definitive Edition (Switch 2 Edition): the factory keyboard and mouse
// scheme and the F1 page's action labels.
//
// The shared play layer (src/gfx/play) owns the binding engine, the F1 page and the settings file.
// This header supplies only what the title needs: the bindings a fresh controls.ini starts with,
// the bindings a file written by an older build is migrated with, and the names the F1 Keyboard tab
// shows. It is header-only so the game adapter and the runtime tests describe the same table.
//
// The layout follows the project's shared keyboard and mouse scheme so a player moving between
// titles keeps the same muscle memory: WASD or the arrows move, IJKL turn the camera, E, Return or
// the left mouse button confirm, Space, Backspace or Escape cancel, the number row carries the face
// buttons, Q and R are ZL and ZR, G and F are the shoulders, Tab is +, V is -, M clicks the left
// stick, the wheel scrolls, Z and C drive the d-pad and Left Ctrl clicks the right stick.
//
// Two keys differ from the other Xenoblade titles because this game's face buttons do: X jumps, so
// Space drives X; B runs and cancels, so Left Shift drives B.
//
// This game names no verified frame-update hook, so play mode's context stays Ctx::Menu and the
// [bindings.all] layer is what reaches the game. A [bindings.menu] row for A, D or the wheel would
// shadow the all-layer movement bindings for the whole run, so the factory table keeps every
// binding in the all layer.
#pragma once

#include "play/play_types.h"
#include "xcxns2_character_overlay.h"

namespace nxrt::games::xcxns2 {

// A fresh controls.ini is written from this text. Every line is rebindable in the F1 page, which
// writes the same file.
inline constexpr const char* kXcxSettingsText = R"INI(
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
# camera by keyboard
I = look_up
K = look_down
J = look_left
L = look_right
# confirm / interact (A): E, Return and the left mouse button
E = btn_a
Mouse1 = btn_a
Return = btn_a
# run / cancel (B)
Left Shift = btn_b
Backspace = btn_b
Escape = btn_b
# jump (X)
Space = btn_x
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
# menu (+), map / minus (-); M clicks the left stick and Left Ctrl the right one
Tab = btn_plus
V = btn_minus
M = btn_lstick
Left Ctrl = btn_rstick
# the wheel scrolls the menus; Z/C drive d-pad left/right
WheelUp = dpad_up
WheelDown = dpad_down
Z = dpad_left
C = dpad_right

[mouse]
# The mouse buttons are bound above, so the mouse must not also act as a menu pointer: with
# menu_cursor on, the game's touch path takes the left click before the binding sees it.
menu_cursor = 0
)INI";

// The bindings a controls.ini written by a build without this table is migrated with. That build
// wrote defaults_rev 3 with empty [bindings.*] sections, which means "this file is the whole truth
// about bindings", so the factory text above never reaches it. One addition per (context, input):
// an input the player already bound stays untouched.
inline constexpr play::GameDefaultAddition kXcxAdditions[] = {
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
    {4, play::Ctx::All, "Left Shift", play::Act::BtnB},
    {4, play::Ctx::All, "Backspace", play::Act::BtnB},
    {4, play::Ctx::All, "Escape", play::Act::BtnB},
    {4, play::Ctx::All, "Space", play::Act::BtnX},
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
    {4, play::Ctx::All, "Left Ctrl", play::Act::BtnRStick},
    {4, play::Ctx::All, "WheelUp", play::Act::DpadUp},
    {4, play::Ctx::All, "WheelDown", play::Act::DpadDown},
    {4, play::Ctx::All, "Z", play::Act::DpadLeft},
    {4, play::Ctx::All, "C", play::Act::DpadRight},
};

// A factory setting a later revision changed. The mouse was a menu pointer before the keyboard and
// mouse scheme made the left click a binding; a file still holding the old factory value takes the
// new one once, and a player who set it again keeps it.
inline constexpr play::GameDefaultChange kXcxChanges[] = {
    {4, "mouse", "menu_cursor", "1", "0"},
};

// The F1 Keyboard tab's rows. Face buttons keep their printed names; the action words follow the
// game's controls. The groups are the page's headings.
inline constexpr play::GameActLabel kXcxLabels[] = {
    {play::Act::MoveForward, "前进", "移动"},
    {play::Act::MoveBack, "后退", "移动"},
    {play::Act::MoveLeft, "左移", "移动"},
    {play::Act::MoveRight, "右移", "移动"},
    {play::Act::LookUp, "视角上", "视角"},
    {play::Act::LookDown, "视角下", "视角"},
    {play::Act::LookLeft, "视角左", "视角"},
    {play::Act::LookRight, "视角右", "视角"},
    {play::Act::BtnA, "确认 / 交互 (A)", "按键"},
    {play::Act::BtnB, "取消 / 奔跑 (B)", "按键"},
    {play::Act::BtnX, "跳跃 (X)", "按键"},
    {play::Act::BtnY, "攻击 (Y)", "按键"},
    {play::Act::BtnL, "能力 (L)", "按键"},
    {play::Act::BtnR, "投掷武器 (R)", "按键"},
    {play::Act::BtnZL, "防御 / 锁定 (ZL)", "按键"},
    {play::Act::BtnZR, "弓 (ZR)", "按键"},
    {play::Act::BtnPlus, "菜单 (+)", "按键"},
    {play::Act::BtnMinus, "地图 (-)", "按键"},
    {play::Act::BtnLStick, "蹲下 (左摇杆)", "按键"},
    {play::Act::BtnRStick, "第一人称视角 (右摇杆)", "按键"},
    {play::Act::DpadUp, "十字键 上", "快捷选择"},
    {play::Act::DpadDown, "十字键 下", "快捷选择"},
    {play::Act::DpadLeft, "十字键 左", "快捷选择"},
    {play::Act::DpadRight, "十字键 右", "快捷选择"},
};

// The registered game's factory table (nxrt/game.h Info::play_defaults).
inline const play::GameDefaults& play_defaults() {
    static const play::GameVocabulary vocabulary = [] {
        play::GameVocabulary v;
        v.labels = kXcxLabels;
        v.label_count = static_cast<unsigned>(sizeof kXcxLabels / sizeof kXcxLabels[0]);
        return v;
    }();
    static const play::GameDefaults defaults = [] {
        play::GameDefaults g;
        g.settings_text = kXcxSettingsText;
        g.defaults_rev = 4;
        g.additions = kXcxAdditions;
        g.addition_count = static_cast<unsigned>(sizeof kXcxAdditions / sizeof kXcxAdditions[0]);
        g.vocabulary = &vocabulary;
        g.changes = kXcxChanges;
        g.change_count = static_cast<unsigned>(sizeof kXcxChanges / sizeof kXcxChanges[0]);
        g.character_customization = &character_customization();
        return g;
    }();
    return defaults;
}

}  // namespace nxrt::games::xcxns2
