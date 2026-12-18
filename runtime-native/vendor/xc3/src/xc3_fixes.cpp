// SPDX-License-Identifier: GPL-3.0-or-later
// xc3_fixes.cpp - arreglos y sondas atados al main de Xenoblade 3 (Switch 2 Edition 3.0.0). Los sitios están en sites/sites-main.txt.
#ifdef _WIN32
#include <windows.h>
#else
#include "nxrt/win_compat.h"
#endif

#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <cstdio>
#include <cstring>
#include <immintrin.h>
#ifndef _WIN32
#include <sched.h>
#include <sys/syscall.h>
#include <unistd.h>
#endif

#include "nxrt/abi.h"
#include "nxrt/hooks.h"
#include "nxrt/log.h"

namespace {
constexpr const char* kTag = "xc3";
inline uint64_t g64(uint64_t a) { return *reinterpret_cast<const uint64_t*>(static_cast<uintptr_t>(a)); }
inline uint32_t g32(uint64_t a) { return *reinterpret_cast<const uint32_t*>(static_cast<uintptr_t>(a)); }
bool g_probe = false;

// Spinlock del juego (main+0xfa36e0, unas 300 llamadas): swpa 1 sobre un u32 hasta que el valor viejo no sea 1; con s0 > 0 se rinde
// a los s0 segundos, con s0 = 0 espera para siempre (cada 0,1 s duerme 1 ms). Se suelta con stlr wzr en quien lo llamó. Con varios
// hilos esperando, la versión traducida gira sin ceder el procesador; ésta cede (pause, luego sched_yield) y anota quién lo tiene,
// para que XC3_PROBE diga qué hilo lo retuvo cuando una espera pasa de 4 ms.
struct LockOwner { std::atomic<uint64_t> lock{0}; std::atomic<uint32_t> tid{0}; std::atomic<uint64_t> lr{0}; };
LockOwner g_owner[4096];
inline LockOwner& owner_slot(uint64_t a) { return g_owner[(a >> 2) * 0x9E3779B97F4A7C15ull >> 52]; }
inline uint32_t host_tid() {
#ifdef _WIN32
    static thread_local uint32_t t = static_cast<uint32_t>(GetCurrentThreadId());
#else
    static thread_local uint32_t t = static_cast<uint32_t>(syscall(SYS_gettid));
#endif
    return t;
}
inline void note_owner(uint64_t a, uint64_t lr) {
    LockOwner& o = owner_slot(a);
    o.lock.store(a, std::memory_order_relaxed); o.tid.store(host_tid(), std::memory_order_relaxed); o.lr.store(lr, std::memory_order_relaxed);
}

int spinlock_hook(::Ctx* c, uint64_t, void*) {
    const uint64_t a = c->x[0];
    auto* p = reinterpret_cast<std::atomic<uint32_t>*>(static_cast<uintptr_t>(a));
    if (p->exchange(1, std::memory_order_acquire) != 1) { if (g_probe) note_owner(a, c->x[30]); return 1; }
    if (g_probe && (c->x[30] & 0xffffff) == 0x07110c) {   // cola de trabajos (main+0x71108): qué funciones de la cola corren con el candado
        static std::atomic<int> once{0};
        if (once.fetch_add(1) < 3) {
            const uint64_t q = g64(a - 0x4e8 + 0x980), vt = q ? g64(q) : 0;
            NXLOG_I(kTag, "job queue lock %llx: queue %llx vtable %llx count %llx pop %llx run %llx", (unsigned long long)a, (unsigned long long)q,
                    (unsigned long long)vt, (unsigned long long)(vt ? g64(vt + 0x10) : 0), (unsigned long long)(vt ? g64(vt + 0x20) : 0),
                    (unsigned long long)(vt ? g64(vt + 0x18) : 0));
        }
    }
    const float timeout = c->v[0].f[0];
    using clk = std::chrono::steady_clock;
    const auto t0 = clk::now();
    uint32_t prev_tid = 0; uint64_t prev_lr = 0;
    if (g_probe) { LockOwner& o = owner_slot(a); if (o.lock.load(std::memory_order_relaxed) == a) { prev_tid = o.tid.load(); prev_lr = o.lr.load(); } }
    for (int round = 0;; ++round) {
        for (int i = 0; i < 64; ++i) {
            _mm_pause();
            if (p->load(std::memory_order_relaxed) != 1 && p->exchange(1, std::memory_order_acquire) != 1) {
                if (g_probe) {
                    const double ms = std::chrono::duration<double, std::milli>(clk::now() - t0).count();
                    note_owner(a, c->x[30]);
                    static std::atomic<int> n{0};
                    if (ms > 4.0 && n.fetch_add(1) < 300)
                        NXLOG_I(kTag, "spinlock %llx: waited %.1f ms (caller lr %llx); held by tid %u (taken at lr %llx)", (unsigned long long)a, ms,
                                (unsigned long long)c->x[30], prev_tid, (unsigned long long)prev_lr);
                }
                return 1;
            }
        }
        if (g_probe && prev_tid && round == 4000) {   // ~20+ ms esperando: en qué estado está el que lo tiene (R = listo sin correr, S = dormido)
            static std::atomic<int> n2{0};
            if (n2.fetch_add(1) < 60) {
#ifdef _WIN32
                // The Linux probe reads /proc/self/task/<tid>/stat and .../syscall, which Windows does not have.
                // Keep the log line so a Windows probe run still names the holder thread.
                NXLOG_I(kTag, "spinlock %llx: holder tid %u; waiter on cpu %d", (unsigned long long)a, prev_tid, (int)GetCurrentProcessorNumber());
#else
                char path[96], buf[512] = {0}, sc[128] = {0};
                std::snprintf(path, sizeof path, "/proc/self/task/%u/stat", prev_tid);
                if (FILE* f = std::fopen(path, "r")) { size_t r = std::fread(buf, 1, sizeof buf - 1, f); buf[r] = 0; std::fclose(f); }
                std::snprintf(path, sizeof path, "/proc/self/task/%u/syscall", prev_tid);
                if (FILE* f = std::fopen(path, "r")) { size_t r = std::fread(sc, 1, sizeof sc - 1, f); sc[r] = 0; std::fclose(f); }
                const char* rp = std::strrchr(buf, ')');
                char st = rp && rp[1] ? rp[2] : '?';
                int prio = 0, nice = 0, cpu = -1;
                if (rp) { int k = 0; const char* q = rp + 2; long v[40] = {0};
                    while (*q && k < 40) { while (*q == ' ') ++q; v[k++] = std::strtol(q, nullptr, 10); while (*q && *q != ' ') ++q; }
                    prio = (int)v[15]; nice = (int)v[16]; cpu = (int)v[36]; }
                for (char* z = sc; *z; ++z) if (*z == '\n') *z = 0;
                NXLOG_I(kTag, "spinlock %llx: holder tid %u state %c prio %d nice %d cpu %d syscall [%.60s]; waiter on cpu %d", (unsigned long long)a, prev_tid, st, prio, nice, cpu, sc, sched_getcpu());
#endif
            }
        }
        if (timeout > 0.0f && std::chrono::duration<float>(clk::now() - t0).count() > timeout) return 1;   // se rinde como el original
#ifdef _WIN32
        if (round >= 8) SwitchToThread();
#else
        if (round >= 8) sched_yield();
#endif
    }
}

// memmove del sdk (sdk+0x798a20): la versión traducida copia de a 16 bytes con registros vectoriales emulados; en copias grandes
// (el hilo principal mueve bloques de decenas de MB durante la carga de zonas) la del host es varias veces más rápida.
int memmove_hook(::Ctx* c, uint64_t, void*) {
    const uint64_t n = c->x[2];
    if (n < 512) return 0;
    std::memmove(reinterpret_cast<void*>(static_cast<uintptr_t>(c->x[0])), reinterpret_cast<const void*>(static_cast<uintptr_t>(c->x[1])), n);
    return 1;   // x0 = destino, como el original
}
}  // namespace

extern "C" void xc3_fixes_install(uint64_t main_base) {
    g_probe = std::getenv("XC3_PROBE") != nullptr;
    // Cola de mensajes de tutorial (main+0xf71320): cada entrada (0x18 bytes) tiene un tipo en +0x10 y un id en +0x14. El tipo 2
    // (main+0xf71a00) crea el objeto de +0x100 y el tipo 8 (main+0xf71b60) lo usa sin mirar si existe.
    nxrt::hook_add_entry(main_base + 0xf71320, [](::Ctx* c, uint64_t, void*) -> int {
        if (!g_probe) return 0;
        static std::atomic<int> n{0};
        const uint64_t self = c->x[0], b = g64(self + 8), e = g64(self + 0x10);
        if (b != e && n.fetch_add(1) < 400) {
            char buf[512]; int k = 0;
            for (uint64_t p = b; p < e && k < 480; p += 0x18) k += std::snprintf(buf + k, sizeof buf - k, " %u:%u", g32(p + 0x10), g32(p + 0x14));
            NXLOG_I(kTag, "tutorial queue %llx (+0x100 %llx):%s", (unsigned long long)self, (unsigned long long)g64(self + 0x100), buf);
            for (uint64_t p = b; p < e; p += 0x18) {
                const uint64_t h = g64(p + 8);
                if (!h) continue;
                char dump[1024]; int k2 = 0;
                for (int o = 0; o < 0x300 && k2 < 1000; o += 8) {
                    const uint64_t v = g64(h + o);
                    if (v >= 0x2000000000ull && v < 0x8000000000ull) {
                        const char* str = reinterpret_cast<const char*>(static_cast<uintptr_t>(v));
                        int len = 0; while (len < 80 && str[len] >= 0x20 && str[len] < 0x7f) ++len;
                        if (len >= 4 && str[len] == 0) k2 += std::snprintf(dump + k2, sizeof dump - k2, " +%x='%.*s'", o, len, str);
                    }
                    const char* in = reinterpret_cast<const char*>(static_cast<uintptr_t>(h + o));
                    int l2 = 0; while (l2 < 64 && in[l2] >= 0x20 && in[l2] < 0x7f) ++l2;
                    if (l2 >= 6) { k2 += std::snprintf(dump + k2, sizeof dump - k2, " @%x\"%.*s\"", o, l2, in); o += (l2 & ~7); }
                }
                NXLOG_I(kTag, "  entry type %u: handle %llx vt %x state %u data %llx size %d:%s", g32(p + 0x10), (unsigned long long)h, g32(h), g32(h + 0x254), (unsigned long long)g64(h + 0xf8), (int)g32(h + 0x100), dump);
            }
        }
        return 0;
    });
    nxrt::hook_add_entry(main_base + 0xf71a00, [](::Ctx* c, uint64_t, void*) -> int {
        if (g_probe) NXLOG_I(kTag, "tutorial type 2: self %llx id %u", (unsigned long long)c->x[0], (unsigned)c->x[1]);
        return 0;
    });
    nxrt::hook_add_entry(main_base + 0xf71b60, [](::Ctx* c, uint64_t, void*) -> int {
        const uint64_t self = c->x[0];
        if (g64(self + 0x100) != 0) return 0;
        static std::atomic<int> n{0};
        if (n.fetch_add(1) < 20) NXLOG_W(kTag, "tutorial type 8 before its type 2 (self %llx, +0x100 null): skipped", (unsigned long long)self);
        return 1;   // la función no hace nada: x0.. y sp quedan como estaban
    });
    if (!std::getenv("XC3_NO_SPINLOCK")) nxrt::hook_add_entry(main_base + 0xfa36e0, spinlock_hook);
    if (!std::getenv("XC3_NO_MEMMOVE")) nxrt::hook_add_entry(0x7500798a20ull, memmove_hook);
    NXLOG_I(kTag, "main fixes installed%s", g_probe ? " (XC3_PROBE)" : "");
}
