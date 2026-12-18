// SPDX-License-Identifier: GPL-3.0-or-later
// DllMain for a per-title runtime DLL.
//
// The DLL links the static C runtime, so the entry the linker selects is the CRT's
// _DllMainCRTStartup. It runs the static constructors on process attach and calls this function;
// the runtime has no per-process state of its own to set up here, so it only reports success.
#include <windows.h>

extern "C" BOOL WINAPI DllMain(HINSTANCE instance, DWORD reason, LPVOID reserved) {
    (void)instance;
    (void)reason;
    (void)reserved;
    return TRUE;
}
