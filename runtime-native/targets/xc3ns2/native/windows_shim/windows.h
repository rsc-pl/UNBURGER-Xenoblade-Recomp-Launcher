// SPDX-License-Identifier: GPL-3.0-or-later
// Native (Linux ELF) build shim for the unchanged XC3 boot (xc3_boot.cpp).
//
// The XC3 boot compiles against nxrt/win_compat.h on Linux and uses a
// handful of Win32 window-icon/GDI calls the POSIX win_compat shim does not model (window icons,
// GDI background fill). This file is force-included by build_native_boot.sh; it adds only the
// declarations/definitions the boot TU needs, then forwards to nxrt/win_compat.h. Nothing here
// is compiled into the Windows/Proton build, and xc3_boot.cpp itself is not edited.

#pragma once

#include "nxrt/platform.h"
#include "nxrt/win_compat.h"

#ifndef NXRT_BOOT_WIN32_ICON_SHIM
#define NXRT_BOOT_WIN32_ICON_SHIM

// Types the icon/background block needs (no-ops on Linux: the block is only reached in windowed
// mode, never under --gfx headless, and the window itself is SDL3/Vulkan on this target).
using HICON = void*;
using HBRUSH = void*;
using HGDIOBJ = void*;
using LRESULT = intptr_t;
using WPARAM = uintptr_t;
using LPARAM = intptr_t;

// Win32 constants referenced by the block. They only drive a no-op path on this host.
#define GCLP_HBRBACKGROUND (-10)
#define GCLP_HICON (-14)
#define GCLP_HICONSM (-34)
#define SM_CXSCREEN 0
#define SM_CYSCREEN 1
#define SM_CXICON 11
#define SM_CYICON 12
#define SM_CXSMICON 49
#define SM_CYSMICON 50
#define IMAGE_ICON 1
#define LR_DEFAULTCOLOR 0x00000000
#define LR_LOADFROMFILE 0x00000010
#define WM_SETICON 0x0080
#define ICON_SMALL 0
#define ICON_BIG 1
#define BLACK_BRUSH 4

#define MAKEINTRESOURCEW(i) (reinterpret_cast<const wchar_t*>(static_cast<uintptr_t>(i)))

// Window-icon/GDI surface: the boot code reaches these only after nxrt::platform::create_window()
// returned a non-null HWND (never in headless mode). The Linux platform layer does not expose an
// HWND, so the icon and GDI calls are inert. GetSystemMetrics answers the primary desktop size for
// the screen metrics the boot's auto-display path reads; the other metrics stay zero.
static inline int GetSystemMetrics(int index) {
    if (index != SM_CXSCREEN && index != SM_CYSCREEN) return 0;
    int w = 0, h = 0;
    if (!nxrt::platform::desktop_size(&w, &h)) return 0;
    return index == SM_CXSCREEN ? w : h;
}
static inline HGDIOBJ GetStockObject(int) { return nullptr; }
static inline HDC GetDC(HWND) { return nullptr; }
static inline int ReleaseDC(HWND, HDC) { return 1; }
static inline int FillRect(HDC, const RECT*, HBRUSH) { return 1; }
static inline LRESULT SendMessageW(HWND, unsigned, WPARAM, LPARAM) { return 0; }
static inline LONG_PTR SetClassLongPtrW(HWND, int, LONG_PTR) { return 0; }
static inline HICON LoadImageW(HINSTANCE, const wchar_t*, unsigned, int, int, unsigned) { return nullptr; }
static inline HICON LoadImageA(HINSTANCE, const char*, unsigned, int, int, unsigned) { return nullptr; }

#endif  // NXRT_BOOT_WIN32_ICON_SHIM
