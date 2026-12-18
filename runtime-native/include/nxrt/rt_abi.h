// SPDX-License-Identifier: GPL-3.0-or-later
// The C ABI of a per-title runtime DLL and the stub half that Setup can generate against it.
//
// A title runtime ships as <title>_rt.dll, <title>_rt.lib and a sanitized <title>_rt.map. The DLL
// carries the runtime and the title boot body; the player's executable carries the lifted modules
// and a small stub, and links the import library. Nothing lifted is in the DLL, and the DLL names
// no lifted symbol.
//
// The DLL exports eighteen C names: three control functions with the title's own prefix, and the
// fifteen runtime ABI helpers and data entries the lifted code calls or reads directly. The
// helpers keep the same name in every title DLL; each executable links its own title import
// library, so it binds them to the runtime that carries its boot body.
//
//   void        <prefix>_rt_set_modules(const ModEntry* mods, int count)
//   int         <prefix>_rt_main(int argc, char** argv)
//   const char* <prefix>_rt_build_stamp()
//
//   void        call_indirect(Ctx* c, uint64_t addr)
//   void        host_import(Ctx* c, uint32_t import_id)
//   void        guest_trap(const char* what, uint64_t addr)
//   void        guest_unimpl(uint64_t pc, uint32_t insn, const char* what)
//   void        guest_svc(Ctx* c, uint32_t number)
//   uint64_t    guest_mrs(Ctx* c, uint32_t sysreg)
//   void        guest_msr(Ctx* c, uint32_t sysreg, uint64_t value)
//   void        nx_site_inline(Ctx* c, uint64_t addr)
//   int         nx_site_midhook(Ctx* c, uint64_t addr)
//   int         nx_hook_entry(Ctx* c, uint64_t addr)
//   void        stx_diag(Ctx* c, uint64_t a, uint64_t expected, uint64_t seen, uint64_t v, int bits)
//   void        nx_catch_call(Ctx* c, void (*body)(Ctx*, uint64_t))
//   uint32_t*   nx_fn_flat
//   uint64_t    nx_fn_flat_n
//   uintptr_t   nx_fn_flat_host
//
// The helper declarations are in recomp/include/nxrecomp/ctx.h; the three flat-table entries are
// declared in recomp/include/nxrecomp/cxx.h, where generated code reads them directly. The
// definitions live in src/core/abi_glue.cpp, src/core/hooks.cpp, src/eh/catch_call.cpp and
// src/core/dispatch.cpp. The import library carries the helper functions under their plain and
// __imp_ names and the flat-table entries under their __imp_ names: a MinGW-style linker resolves
// the plain data names by auto-import, and an MSVC-style link marks them __declspec(dllimport).
//
//   DLL              exported prefix   control exports
//   xc2_rt.dll       xc2               xc2_rt_set_modules, xc2_rt_main, xc2_rt_build_stamp
//   xc3_rt.dll       xc3               xc3_rt_set_modules, xc3_rt_main, xc3_rt_build_stamp
//   xc1_rt.dll       xc1               xc1_rt_set_modules, xc1_rt_main, xc1_rt_build_stamp
//   xcx_rt.dll       xcx               xcx_rt_set_modules, xcx_rt_main, xcx_rt_build_stamp
//
// The Xenoblade 3 boot source was derived from the Xenoblade 2 one and keeps the xc2_modules.h file
// name for the module table ABI; the exported prefix is the title's own. The stub builds the module
// table (the lifted symbols live in its own executable), hands it over once, then calls the entry.
// Both halves are compiled with the same build stamp; the stub compares the DLL's stamp with its own
// and refuses a mixed pair before the game starts. The module table type is defined by
// xc2_modules.h for every title; its three fields are a file name, the lifted module and the ABI
// version the module was lifted against.
#pragma once

// Defined by xc2_modules.h. Every title uses the same layout so one stub template builds the same
// table for all four runtimes.
struct ModEntry;

// Declare the three exports for one title prefix, for example NXRT_RUNTIME_ABI(xc2).
#define NXRT_RUNTIME_ABI(prefix)                                              \
    extern "C" void prefix##_rt_set_modules(const ModEntry* mods, int count); \
    extern "C" int prefix##_rt_main(int argc, char** argv);                   \
    extern "C" const char* prefix##_rt_build_stamp()
