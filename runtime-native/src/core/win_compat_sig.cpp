// SPDX-License-Identifier: GPL-3.0-or-later
// win_compat fault layer: real SIGSEGV/SIGBUS/SIGILL/SIGFPE delivered on an altstack, shaped into a Windows
// EXCEPTION_RECORD + NX_CONTEXT64 and dispatched through the same chain Windows uses:
//
//     VEH list (registration order)  ->  innermost NX_TRY frame  ->  SetUnhandledExceptionFilter  ->  death
//
// Death = restore SIG_DFL and return; the pending signal re-fires and kills the process the POSIX way (core dump),
// which is what an unhandled fault should do. Handlers returning EXCEPTION_CONTINUE_EXECUTION write their (possibly
// fixed) registers back into the ucontext and the faulting instruction re-executes.
//
// Read-vs-write for ExceptionInformation[0] comes from a small x86 opcode decoder (store-opcode peek); the guest
// code it classifies is compiler output, so the common forms are covered and anything unknown defaults to "read"
// (the heap's lazy-commit VEH ignores direction; write_watch re-checks page protection on non-writes).
#if !defined(_WIN32)
#include "nxrt/win_compat.h"

#include "win_compat_internal.h"

#include <cstring>
#include <deque>
#include <mutex>
#include <vector>

#include <signal.h>
#include <pthread.h>
#include <sys/prctl.h>
#include <ucontext.h>
#include <unistd.h>

// glibc headers do not always carry the x86 arch prctl codes.
#ifndef PR_GET_FS
#define PR_GET_FS 0x10
#define PR_SET_FS 0x11
#define PR_GET_GS 0x12
#endif

namespace wc {

// ============================================================================
// VEH list + top-level filter
// ============================================================================
namespace {

struct VehNode { PVECTORED_EXCEPTION_HANDLER fn; };

std::mutex g_veh_mtx;                       // guards g_veh, g_filter and g_installed
// std::deque keeps node addresses stable across push_front/push_back/erase, which is what makes the returned
// AddVectoredExceptionHandler token (the node address) valid for RemoveVectoredExceptionHandler.
std::deque<VehNode> g_veh;                  // dispatch order: front runs first
LPTOP_LEVEL_EXCEPTION_FILTER g_filter = nullptr;

// ---- per-thread altstack -----------------------------------------------------------------------------------------------
// SA_ONSTACK matters for stack-overflow faults (the handler cannot run on the stack that just overflowed).
// The stack MUST be per-thread: sigaltstack is per-thread state, and racing threads fault at the same time
// (the write-watch stress tests prove it) - one shared buffer makes the concurrent handlers trample each other.
// The buffer is allocated from normal code only (install runs from nxrt_seh_push / AddVectoredExceptionHandler,
// never from inside the handler), and is released when the thread exits.
constexpr size_t kAltStackSize = 128 * 1024;
unsigned char* altstack_mem() {
    static thread_local std::vector<unsigned char> buf(kAltStackSize);
    return buf.data();
}
thread_local bool tls_altstack_set = false;

void on_signal(int sig, siginfo_t* si, void* uc_);   // defined below; needed by the sigaction wiring

void install_actions_once() {
    static std::once_flag f;
    std::call_once(f, [] {
        struct sigaction sa {};
        sa.sa_sigaction = on_signal;
        sa.sa_flags = SA_SIGINFO | SA_ONSTACK;   // no SA_NODEFER: a fault inside the handler must kill, not recurse
        sigemptyset(&sa.sa_mask);
        for (int sig : { SIGSEGV, SIGBUS, SIGILL, SIGFPE })
            sigaction(sig, &sa, nullptr);
    });
}

void install_signals_for_thread() {
    install_actions_once();
    if (tls_altstack_set) return;
    tls_altstack_set = true;
    stack_t ss {};
    ss.ss_sp = altstack_mem();
    ss.ss_size = kAltStackSize;
    sigaltstack(&ss, nullptr);
}

// ---- NX_TRY frame stack (per thread) ------------------------------------------------------------------------------------
thread_local NX_TRY_FRAME* tls_try_top = nullptr;
thread_local NX_TRY_FRAME* tls_catch_frame = nullptr;   // frame whose handler is currently running (continue_search target)
thread_local bool tls_in_handler = false;

// No-progress guard: a VEH that says CONTINUE_EXECUTION without fixing the cause re-faults at the same instruction.
// After enough identical faults in a row the fault is passed on (SEH -> filter -> death) instead of looping forever.
struct FaultStreak { uint64_t rip = 0, addr = 0; int n = 0; };
thread_local FaultStreak tls_streak;

// ---- signal -> Windows exception code -----------------------------------------------------------------------------------
DWORD code_for_signal(int sig, const siginfo_t* si) {
    switch (sig) {
    case SIGSEGV:
        // SEGV_MAPERR/SEGV_ACCERR are always access violations here. BUS_ADRALN also spells 1, so the si_code
        // test below must stay SIGBUS-only - checking it for SIGSEGV would mislabel every null deref.
        return EXCEPTION_ACCESS_VIOLATION;
    case SIGBUS:
        return si->si_code == BUS_ADRALN ? EXCEPTION_DATATYPE_MISALIGNMENT : EXCEPTION_ACCESS_VIOLATION;
    case SIGILL:
        return (si->si_code == ILL_PRVOPC || si->si_code == ILL_PRVREG) ? EXCEPTION_PRIV_INSTRUCTION : EXCEPTION_ILLEGAL_INSTRUCTION;
    case SIGFPE:
        switch (si->si_code) {
        case FPE_INTDIV: return EXCEPTION_INT_DIVIDE_BY_ZERO;
        case FPE_INTOVF: return EXCEPTION_INT_OVERFLOW;
        case FPE_FLTDIV: return EXCEPTION_FLT_DIVIDE_BY_ZERO;
        case FPE_FLTOVF: return EXCEPTION_FLT_OVERFLOW;
        default:         return EXCEPTION_FLT_INVALID_OPERATION;
        }
    default:
        return EXCEPTION_ACCESS_VIOLATION;
    }
}

// ============================================================================
// context: ucontext -> NX_CONTEXT64 (and back)
// ============================================================================
void fill_ctx(NX_CONTEXT64* c, const ucontext_t* uc) {
    const greg_t* g = uc->uc_mcontext.gregs;
    c->Rax = g[REG_RAX]; c->Rcx = g[REG_RCX]; c->Rdx = g[REG_RDX]; c->Rbx = g[REG_RBX];
    c->Rsp = g[REG_RSP]; c->Rbp = g[REG_RBP]; c->Rsi = g[REG_RSI]; c->Rdi = g[REG_RDI];
    c->R8 = g[REG_R8]; c->R9 = g[REG_R9]; c->R10 = g[REG_R10]; c->R11 = g[REG_R11];
    c->R12 = g[REG_R12]; c->R13 = g[REG_R13]; c->R14 = g[REG_R14]; c->R15 = g[REG_R15];
    c->Rip = g[REG_RIP]; c->EFlags = (uint64_t)g[REG_EFL];
    c->SegCs = 0x33; c->SegSs = 0x2B; c->SegDs = c->SegEs = c->SegFs = c->SegGs = 0;   // Windows-shaped selector values
    c->fs_base = c->gs_base = 0;
    prctl(PR_GET_FS, &c->fs_base);
    prctl(PR_GET_GS, &c->gs_base);
    c->ContextFlags = CONTEXT_FULL;
}

void writeback_ctx(ucontext_t* uc, const NX_CONTEXT64& c) {
    greg_t* g = uc->uc_mcontext.gregs;
    g[REG_RAX] = c.Rax; g[REG_RCX] = c.Rcx; g[REG_RDX] = c.Rdx; g[REG_RBX] = c.Rbx;
    g[REG_RSP] = c.Rsp; g[REG_RBP] = c.Rbp; g[REG_RSI] = c.Rsi; g[REG_RDI] = c.Rdi;
    g[REG_R8] = c.R8; g[REG_R9] = c.R9; g[REG_R10] = c.R10; g[REG_R11] = c.R11;
    g[REG_R12] = c.R12; g[REG_R13] = c.R13; g[REG_R14] = c.R14; g[REG_R15] = c.R15;
    g[REG_RIP] = c.Rip; g[REG_EFL] = (greg_t)c.EFlags;
}

// ============================================================================
// x86 opcode peek: was the faulting access a store?
// ============================================================================
// Length of the ModRM addressing tail: p[0] = the opcode byte (or escape byte), p[1] = ModRM.
size_t modrm_len(const uint8_t* p) {
    uint8_t mod = p[1] >> 6, rm = p[1] & 7;
    if (mod == 3) return 0;                                  // register operand
    size_t n = 0;
    if (rm == 4) { n += 1; if (mod == 0 && (p[2] & 7) == 5) n += 4; }   // SIB, SIB with disp32 base
    else if (rm == 5 && mod == 0) n += 4;                    // RIP-relative disp32
    if (mod == 1) n += 1;
    if (mod == 2) n += 4;
    return n;
}

bool modrm_is_mem(const uint8_t* p) { return (p[1] >> 6) != 3; }

// Decode the instruction at p (legacy prefixes included). Returns its length, or 0 when the form is unknown.
// `store` = the instruction writes to its memory operand (RMW counts as a store; pure control flow / reg-only ops do not).
size_t insn_at(const uint8_t* p, bool* store) {
    *store = false;
    const uint8_t* q = p;
    bool o66 = false;
    for (;;) {
        uint8_t b = *q;
        if (b == 0x66) { o66 = true; ++q; continue; }
        if (b == 0xF0 || b == 0xF2 || b == 0xF3 || b == 0x2E || b == 0x36 || b == 0x3E || b == 0x26 ||
            b == 0x64 || b == 0x65 || b == 0x9B || (b >= 0x40 && b <= 0x4F)) { ++q; continue; }   // incl. REX
        break;
    }
    if ((size_t)(q - p) > 14) return 0;
    uint8_t op = *q;
    size_t body = 1;
    uint8_t digit;
    switch (op) {
    // --- zero-operand, fixed size
    case 0x50: case 0x51: case 0x52: case 0x53: case 0x54: case 0x55: case 0x56: case 0x57:   // push reg
        *store = true; return q + 1 - p;
    case 0x58: case 0x59: case 0x5A: case 0x5B: case 0x5C: case 0x5D: case 0x5E: case 0x5F:   // pop reg
        return q + 1 - p;
    case 0x68: *store = true; return q + 5 - p;             // push imm32
    case 0x6A: *store = true; return q + 2 - p;             // push imm8
    case 0x90: case 0x98: case 0x99: case 0x9C: case 0x9D: case 0xC3: case 0xC9: case 0xCC:
    case 0xF4: case 0xF5:
        return q + 1 - p;
    case 0xA4: case 0xA5: *store = true; return q + 1 - p;  // movs
    case 0xA6: case 0xA7: case 0xAC: case 0xAD: case 0xAE: case 0xAF: return q + 1 - p;   // cmps/scas/lods/stos-read mix
    case 0xAA: case 0xAB: *store = true; return q + 1 - p;  // stos
    // --- jumps / calls: fixed operand size
    case 0x70: case 0x71: case 0x72: case 0x73: case 0x74: case 0x75: case 0x76: case 0x77:
    case 0x78: case 0x79: case 0x7A: case 0x7B: case 0x7C: case 0x7D: case 0x7E: case 0x7F:
    case 0xEB:
        return q + 2 - p;
    case 0xE8: case 0xE9:
        return q + 5 - p;
    case 0x9A: case 0xC2: return q + 3 - p;
    case 0xCD: return q + 2 - p;
    // --- immediate forms without memory operand
    case 0xA8: return q + 2 - p;
    case 0xA9: return q + 5 - p;
    case 0xB0: case 0xB1: case 0xB2: case 0xB3: case 0xB4: case 0xB5: case 0xB6: case 0xB7: return q + 2 - p;
    case 0xB8: case 0xB9: case 0xBA: case 0xBB: case 0xBC: case 0xBD: case 0xBE: case 0xBF: return q + 5 - p;
    case 0x04: case 0x0C: case 0x14: case 0x1C: case 0x24: case 0x2C: case 0x34: case 0x3C: return q + 2 - p;
    case 0x05: case 0x0D: case 0x15: case 0x1D: case 0x25: case 0x2D: case 0x35: case 0x3D: return q + 5 - p;
    // --- moffs
    case 0xA0: case 0xA1: return q + 9 - p;
    case 0xA2: case 0xA3: *store = true; return q + 9 - p;
    // --- one-byte opcodes with ModRM
    case 0x88: case 0x89: *store = modrm_is_mem(q); return q + 1 + 1 + modrm_len(q) - p;
    case 0x8A: case 0x8B: case 0x8D: case 0x63: case 0x69: return q + 1 + 1 + modrm_len(q) + (op == 0x69 ? 4 : 0) - p;
    case 0x6B: return q + 1 + 1 + modrm_len(q) + 1 - p;
    case 0x84: case 0x85: case 0x00: case 0x01: case 0x08: case 0x09: case 0x10: case 0x11:
    case 0x18: case 0x19: case 0x20: case 0x21: case 0x28: case 0x29: case 0x30: case 0x31:
    case 0x38: case 0x39:
        *store = false; return q + 1 + 1 + modrm_len(q) - p;
    case 0x02: case 0x03: case 0x0A: case 0x0B: case 0x12: case 0x13: case 0x1A: case 0x1B:
    case 0x22: case 0x23: case 0x2A: case 0x2B: case 0x32: case 0x33: case 0x3A: case 0x3B:
        *store = false; return q + 1 + 1 + modrm_len(q) - p;
    case 0x86: case 0x87:
        *store = modrm_is_mem(q); return q + 1 + 1 + modrm_len(q) - p;
    case 0x80: case 0x81: case 0x83: {
        digit = (q[1] >> 3) & 7;
        size_t imm = op == 0x81 ? 4 : 1;
        *store = modrm_is_mem(q) && (digit == 2 || digit == 3 || digit == 6 || digit == 7);
        return q + 1 + 1 + modrm_len(q) + imm - p;
    }
    case 0xC0: case 0xC1: case 0xD0: case 0xD1: case 0xD2: case 0xD3:
        *store = modrm_is_mem(q); return q + 1 + 1 + modrm_len(q) + (op <= 0xC1 ? 1 : 0) - p;
    case 0xC6: *store = modrm_is_mem(q); return q + 1 + 1 + modrm_len(q) + 1 - p;
    case 0xC7: { digit = (q[1] >> 3) & 7; *store = modrm_is_mem(q) && digit != 6 && digit != 7; return q + 1 + 1 + modrm_len(q) + 4 - p; }
    case 0xF6: case 0xF7: {
        digit = (q[1] >> 3) & 7;
        size_t imm = (digit == 0 || digit == 1) ? (op == 0xF6 ? 1 : 4) : 0;
        *store = modrm_is_mem(q) && (digit == 2 || digit == 3);   // neg/not
        return q + 1 + 1 + modrm_len(q) + imm - p;
    }
    case 0xFE: *store = modrm_is_mem(q); return q + 1 + 1 + modrm_len(q) - p;   // inc/dec
    case 0xFF: {
        digit = (q[1] >> 3) & 7;
        // digit 0/1 inc/dec, 4 push, 6 jmp far, 7 jmp near: all touch memory; 2/3 call/ret are handled as non-stores
        *store = modrm_is_mem(q) && (digit == 0 || digit == 1 || digit == 4 || digit == 6 || digit == 7);
        return q + 1 + 1 + modrm_len(q) - p;
    }
    case 0xD8: case 0xD9: case 0xDA: case 0xDB: case 0xDC: case 0xDD: case 0xDE: case 0xDF:
        return 0;                                                // x87: treat as unknown
    case 0xC4: case 0xC5: {
        // VEX. C5 = 2-byte (map implied by pp), C4 = 3-byte (map byte). Only legacy 0F (pp/map 0) and 0F 38 decode.
        uint8_t map, v0;
        if (op == 0xC5) { map = q[1] & 3; v0 = q[2]; if (map > 2) return 0; }
        else { map = q[1] & 0x1F; v0 = q[3]; }
        size_t vex_len = op == 0xC5 ? 2 : 3;
        if (map == 2) return 0;                                   // 0F 3A forms: unknown here
        const uint8_t* e = q + vex_len;
        switch (v0) {
        case 0x10: case 0x12: case 0x16: case 0x28: case 0x6E: case 0x6F: case 0x1F:
            return e + 1 + 1 + modrm_len(e) - p;
        case 0x11: case 0x13: case 0x17: case 0x29: case 0x7E: case 0x7F:
            *store = modrm_is_mem(e); return e + 1 + 1 + modrm_len(e) - p;
        default: return 0;
        }
    }
    case 0x0F: {
        uint8_t op2 = q[1];
        body = 2;
        switch (op2) {
        case 0x05: case 0x0B: case 0x0D: case 0x31: case 0x77: case 0xA2:
            return q + body - p;
        case 0x0E: return q + body - p;                          // femms
        case 0x10: case 0x12: case 0x16: case 0x28: case 0x6F:
            return q + body + 1 + modrm_len(q + 1) - p;
        case 0x11: case 0x13: case 0x17: case 0x29: case 0x7F:
            *store = modrm_is_mem(q + 1); return q + body + 1 + modrm_len(q + 1) - p;
        case 0x6E:
            return q + body + 1 + modrm_len(q + 1) - p;
        case 0x7E:
            *store = o66 && modrm_is_mem(q + 1);                 // movq xmm->rm (66) stores; legacy movd rm->mmx does not
            return q + body + 1 + modrm_len(q + 1) - p;
        case 0x18: case 0x19: case 0x1A: case 0x1B: case 0x1C: case 0x1D: case 0x1E: case 0x1F:
            return q + body + 1 + modrm_len(q + 1) - p;          // prefetch / long nops
        case 0x20: case 0x21: case 0x22: case 0x23:
            *store = op2 >= 0x22; return q + body + 1 + modrm_len(q + 1) - p;
        case 0x90: case 0x91: case 0x92: case 0x93: case 0x94: case 0x95: case 0x96: case 0x97:
        case 0x98: case 0x99: case 0x9A: case 0x9B: case 0x9C: case 0x9D: case 0x9E: case 0x9F:
            *store = modrm_is_mem(q + 1); return q + body + 1 + modrm_len(q + 1) - p;   // setcc
        case 0xA3: case 0xAB: case 0xBB:                         // bts/btr/btc: RMW
            *store = modrm_is_mem(q + 1); return q + body + 1 + modrm_len(q + 1) - p;
        case 0xB3:                                              // bt: read only
            return q + body + 1 + modrm_len(q + 1) - p;
        case 0xA4: case 0xAC:
            *store = modrm_is_mem(q + 1); return q + body + 1 + modrm_len(q + 1) + 1 - p;
        case 0xAF: case 0xBC: case 0xBD: case 0xB0: case 0xB1:
            if (op2 == 0xB0 || op2 == 0xB1) *store = modrm_is_mem(q + 1);   // cmpxchg
            return q + body + 1 + modrm_len(q + 1) - p;
        case 0xB6: case 0xB7: case 0xBE: case 0xBF:
            return q + body + 1 + modrm_len(q + 1) - p;
        case 0xC3: case 0xC4: case 0xC5:                        // crmove family: rare, size unknown
            return 0;
        case 0xC7:
            digit = (q[2] >> 3) & 7;
            *store = modrm_is_mem(q + 1) && digit < 6;
            return q + body + 1 + modrm_len(q + 1) + 4 - p;
        case 0xAE:
            return q + body + 1 + modrm_len(q + 1) - p;         // fence / XSAVE
        case 0xC2:
            return q + body + 1 + modrm_len(q + 1) + 1 - p;     // cmpps/ss
        case 0xE0: case 0xE1: case 0xE2: case 0xE3: case 0xE4: case 0xE5: case 0xE6: case 0xE7:
        case 0xE8: case 0xE9: case 0xEB:
            return q + body + 1 + modrm_len(q + 1) - p;
        case 0x80: case 0x81: case 0x82: case 0x83: case 0x84: case 0x85: case 0x86: case 0x87:
        case 0x88: case 0x89: case 0x8A: case 0x8B: case 0x8C: case 0x8D: case 0x8E: case 0x8F:
            return q + body + 4 - p;                            // jcc rel32
        default:
            return 0;
        }
    }
    default:
        return 0;
    }
}

// A native x86 fault always stops with rip AT the instruction start, so decode at rip first. Only when the opcode
// is outside the decoder table scan back for a plausible boundary (insn_at(rip-back) ending exactly at rip); that
// scan validates the boundary but says nothing about the faulting opcode, so it still answers "read" (the default).
bool fault_is_store(uint64_t rip) {
    bool store = false;
    if (insn_at(reinterpret_cast<const uint8_t*>(rip), &store))
        return store;
    const uint64_t page = rip & ~0xFFFull;
    int room = (int)(rip - page);
    for (int back = 1; back <= 15 && back <= room; ++back) {
        bool s2 = false;
        if (insn_at(reinterpret_cast<const uint8_t*>(rip - back), &s2) == (size_t)back)
            return false;          // rip is a real boundary; the faulting opcode itself was undecodable
    }
    return false;
}

// ============================================================================
// stack overflow detection
// ============================================================================
// Windows names a guard-page hit below a thread stack EXCEPTION_STACK_OVERFLOW, and crash.cpp's vectored handler
// reports overflows on that code. Linux says nothing: a created pthread's guard page is simply PROT_NONE, and the
// main thread's guard is unmapped space below the stack vma. Recover each thread's bounds once (pthread_getattr_np
// reports base incl. guard for created threads; guard 0 for main) and classify faults.
struct StackBounds {
    uint64_t base = 0;     // lowest mapped stack address (created threads: the guard starts here)
    uint64_t guard = 0;    // guard region size at the low end
    bool probed = false;
};
thread_local StackBounds tls_stack;

// glibc has no pthread_main_np: remember the thread that ran program init (the main thread) once.
const pthread_t g_main_pthread = pthread_self();

void probe_stack_bounds() {
    pthread_attr_t at;
    if (pthread_getattr_np(pthread_self(), &at) != 0) return;
    void* base = nullptr;
    size_t size = 0, guard = 0;
    if (pthread_attr_getstack(&at, &base, &size) == 0 && base && size) {
        pthread_attr_getguardsize(&at, &guard);
        tls_stack.base = reinterpret_cast<uint64_t>(reinterpret_cast<uintptr_t>(base));
        tls_stack.guard = guard;
    }
    tls_stack.probed = true;       // probe once; no bounds just leaves faults as access violations
    pthread_attr_destroy(&at);
}

// The fault address and rsp must both take part: without the rsp proximity check any wild pointer landing in the
// kernel's stack guard gap (~1 MiB below the main stack) would mislabel a plain access violation.
bool fault_is_stack_overflow(const siginfo_t* si, uint64_t rsp) {
    // Created-thread stacks never move, so the bounds cache; the main stack's vma GROWS DOWN, and glibc reports
    // the current vma base, so the main thread re-probes at every fault.
    if (!tls_stack.probed || pthread_equal(pthread_self(), g_main_pthread)) probe_stack_bounds();
    if (!tls_stack.base) return false;
    const uint64_t a = reinterpret_cast<uint64_t>(reinterpret_cast<uintptr_t>(si->si_addr));
    if (tls_stack.guard && a >= tls_stack.base && a < tls_stack.base + tls_stack.guard) return true;  // guard page
    // Main thread: below the vma is unmapped; a recursion falls off within one or two frames of the base. rsp == a
    // is the usual case (the push faults after decrementing rsp), so the comparison must be inclusive.
    constexpr uint64_t kSlack = 1ull << 20;  // frames this deep may still fault below base
    if (a < tls_stack.base && tls_stack.base - a <= kSlack && rsp >= a && rsp - a <= kSlack) return true;
    return false;
}

// ============================================================================
// the signal handler
// ============================================================================
// The frame this thread still owns. A leaked frame (its magic was never cleared because the owning function returned
// without NX_END_TRY) is storage that has been reused, so it must never be a longjmp target: restoring its saved
// rip/rsp jumped the thread into garbage and the process died inside __longjmp (#XB3 post-prologue transition).
// NX_TRY_SCOPE keeps the stack balanced; this check makes a future imbalance fail loudly at the real fault instead.
static inline NX_TRY_FRAME* live_try_frame() {
    NX_TRY_FRAME* f = tls_try_top;
    return (f && f->magic == NX_TRY_FRAME_MAGIC) ? f : nullptr;
}

void on_signal(int sig, siginfo_t* si, void* uc_) {
    if (tls_in_handler) {              // a fault inside the handler: stop, die via default disposition
        for (int s : { SIGSEGV, SIGBUS, SIGILL, SIGFPE }) signal(s, SIG_DFL);
        tls_in_handler = false;
        return;
    }
    tls_in_handler = true;
    ucontext_t* uc = static_cast<ucontext_t*>(uc_);

    NX_CONTEXT64 ctx;
    fill_ctx(&ctx, uc);
    EXCEPTION_RECORD rec {};
    rec.ExceptionCode = code_for_signal(sig, si);
    if (sig == SIGSEGV && rec.ExceptionCode == EXCEPTION_ACCESS_VIOLATION && fault_is_stack_overflow(si, ctx.Rsp))
        rec.ExceptionCode = EXCEPTION_STACK_OVERFLOW;   // guard-page hit: Windows spells the fault this way
    rec.ExceptionFlags = 0;
    rec.ExceptionAddress = reinterpret_cast<void*>(ctx.Rip);
    if (rec.ExceptionCode == EXCEPTION_ACCESS_VIOLATION || rec.ExceptionCode == EXCEPTION_STACK_OVERFLOW) {
        rec.NumberParameters = 2;
        // 0 read, 1 write. The kernel says which in the page-fault error code (x86-64: REG_ERR bit 1, PF_WRITE); the opcode
        // peek is only the fallback. The peek missed the stores of libc's vectorised memcpy/memset (AVX, rep movs), which made
        // every such write to an armed write-watch page look like a read: ww_on_fault never claimed it and the process died
        // after 16 identical faults.
#if defined(__x86_64__) && defined(REG_ERR)
        if (sig == SIGSEGV)
            rec.ExceptionInformation[0] = (uc->uc_mcontext.gregs[REG_ERR] & 0x2) ? 1 : 0;
        else
            rec.ExceptionInformation[0] = fault_is_store(ctx.Rip) ? 1 : 0;
#else
        rec.ExceptionInformation[0] = fault_is_store(ctx.Rip) ? 1 : 0;
#endif
        rec.ExceptionInformation[1] = reinterpret_cast<ULONG_PTR>(si->si_addr);
    }

    // Write watch ahead of everything: a write to an armed page (mem/write_watch.cpp maps those PROT_READ) is not
    // a fault the game should ever see. ww_on_fault records the page dirty and releases it; the store runs again.
    if (rec.ExceptionCode == EXCEPTION_ACCESS_VIOLATION && rec.ExceptionInformation[0] == 1 &&
        ww_on_fault(reinterpret_cast<uintptr_t>(si->si_addr), true)) {
        tls_in_handler = false;
        return;
    }

    // no-progress detection
    FaultStreak& st = tls_streak;
    if (st.rip == ctx.Rip && st.addr == (uint64_t)rec.ExceptionInformation[1]) { if (st.n < 100) ++st.n; }
    else { st.rip = ctx.Rip; st.addr = (uint64_t)rec.ExceptionInformation[1]; st.n = 1; }
    const bool looping = st.n >= 16;

    EXCEPTION_POINTERS ep { &rec, &ctx };

    // 1) VEH chain (snapshot under the lock, run unlocked).
    std::vector<PVECTORED_EXCEPTION_HANDLER> fns;
    LPTOP_LEVEL_EXCEPTION_FILTER filter;
    {
        std::lock_guard<std::mutex> lk(g_veh_mtx);
        for (const VehNode& n : g_veh) fns.push_back(n.fn);
        filter = g_filter;
    }
    if (!looping) {
        for (PVECTORED_EXCEPTION_HANDLER fn : fns) {
            if (fn(&ep) == EXCEPTION_CONTINUE_EXECUTION) {
                writeback_ctx(uc, ctx);        // handlers may fix registers/rip
                tls_in_handler = false;
                return;
            }
        }
    }

    // 2) innermost NX_TRY frame on this thread.
    if (NX_TRY_FRAME* f = live_try_frame()) {
        f->record = rec;
        f->ctx = ctx;
        f->pointers.ExceptionRecord = &f->record;
        f->pointers.ContextRecord = &f->ctx;
        st.n = 0;                              // a caught fault is progress
        tls_in_handler = false;
        tls_catch_frame = f;
        siglongjmp(f->buf, 1);
    }

    // 3) top-level filter.
    if (filter) {
        LONG r = filter(&ep);
        if (r == EXCEPTION_CONTINUE_EXECUTION) {
            writeback_ctx(uc, ctx);
            tls_in_handler = false;
            return;
        }
    }

    // 4) unclaimed: restore default dispositions and return; the pending signal kills the process.
    for (int s : { SIGSEGV, SIGBUS, SIGILL, SIGFPE }) signal(s, SIG_DFL);
    tls_in_handler = false;
}

// Offer a synthetic (RaiseException) record to the same chain.
void dispatch_synthetic(EXCEPTION_RECORD& rec, NX_CONTEXT64& ctx) {
    EXCEPTION_POINTERS ep { &rec, &ctx };
    std::vector<PVECTORED_EXCEPTION_HANDLER> fns;
    LPTOP_LEVEL_EXCEPTION_FILTER filter;
    {
        std::lock_guard<std::mutex> lk(g_veh_mtx);
        for (const VehNode& n : g_veh) fns.push_back(n.fn);
        filter = g_filter;
    }
    for (PVECTORED_EXCEPTION_HANDLER fn : fns)
        if (fn(&ep) == EXCEPTION_CONTINUE_EXECUTION) return;
    if (NX_TRY_FRAME* f = live_try_frame()) {
        f->record = rec;
        f->ctx = ctx;
        f->pointers.ExceptionRecord = &f->record;
        f->pointers.ContextRecord = &f->ctx;
        tls_streak.n = 0;
        tls_catch_frame = f;
        siglongjmp(f->buf, 1);
    }
    if (filter) filter(&ep);
    // unhandled: return. The runtime callsites follow with TerminateProcess, which exits the process.
}

// Re-dispatches the record held by an NX_CATCH body (a Windows filter's CONTINUE_SEARCH): the current frame has
// already been unlinked, so the walk continues with the outer frames.
void offer_record(NX_TRY_FRAME& f) {
    EXCEPTION_POINTERS ep { &f.record, &f.ctx };
    std::vector<PVECTORED_EXCEPTION_HANDLER> fns;
    LPTOP_LEVEL_EXCEPTION_FILTER filter;
    {
        std::lock_guard<std::mutex> lk(g_veh_mtx);
        for (const VehNode& n : g_veh) fns.push_back(n.fn);
        filter = g_filter;
    }
    for (PVECTORED_EXCEPTION_HANDLER fn : fns)
        if (fn(&ep) == EXCEPTION_CONTINUE_EXECUTION) return;
    if (NX_TRY_FRAME* t = live_try_frame()) {
        t->record = f.record;
        t->ctx = f.ctx;
        t->pointers.ExceptionRecord = &t->record;
        t->pointers.ContextRecord = &t->ctx;
        siglongjmp(t->buf, 1);
    }
    if (filter) filter(&ep);
}

}  // namespace

// The public entry points below match the declarations in nxrt/win_compat.h, which live in the global namespace,
// so this block is at global scope; `using namespace wc` keeps the file's helpers visible.
}  // namespace wc

using namespace wc;

// ============================================================================
// public entry points
// ============================================================================
void install_signals_for_thread_pub() { install_signals_for_thread(); }

PVOID AddVectoredExceptionHandler(ULONG first, PVECTORED_EXCEPTION_HANDLER fn) {
    if (!fn) return nullptr;
    install_signals_for_thread();
    std::lock_guard<std::mutex> lk(g_veh_mtx);
    if (first) g_veh.push_front(VehNode { fn });
    else g_veh.push_back(VehNode { fn });
    // the token IS the deque node's address; std::deque never moves nodes on push/erase
    auto it = first ? g_veh.begin() : std::prev(g_veh.end());
    return reinterpret_cast<PVOID>(&*it);
}

ULONG RemoveVectoredExceptionHandler(PVOID handle) {
    if (!handle) return 0;
    std::lock_guard<std::mutex> lk(g_veh_mtx);
    for (auto it = g_veh.begin(); it != g_veh.end(); ++it)
        if (reinterpret_cast<void*>(&*it) == handle) { g_veh.erase(it); return 1; }
    return 0;
}

LPTOP_LEVEL_EXCEPTION_FILTER SetUnhandledExceptionFilter(LPTOP_LEVEL_EXCEPTION_FILTER fn) {
    std::lock_guard<std::mutex> lk(g_veh_mtx);
    LPTOP_LEVEL_EXCEPTION_FILTER old = g_filter;
    g_filter = fn;
    return old;
}

void RaiseException(DWORD code, DWORD flags, DWORD n_args, const ULONG_PTR* args) {
    install_signals_for_thread();
    EXCEPTION_RECORD rec {};
    rec.ExceptionCode = code;
    rec.ExceptionFlags = flags;
    rec.ExceptionAddress = __builtin_return_address(0);
    rec.NumberParameters = n_args > EXCEPTION_MAXIMUM_PARAMETERS ? EXCEPTION_MAXIMUM_PARAMETERS : n_args;
    if (args)
        for (DWORD i = 0; i < rec.NumberParameters; ++i) rec.ExceptionInformation[i] = args[i];
    NX_CONTEXT64 ctx {};
    ctx.ContextFlags = CONTEXT_FULL;
    ctx.Rip = reinterpret_cast<uint64_t>(__builtin_return_address(0));
    dispatch_synthetic(rec, ctx);
}

void nxrt_seh_continue_search() {
    // The NX_CATCH body runs after this frame was longjmp'd out of; walk the stack for the frame the macro
    // created (its record address is the one the catch body is reading is not recoverable portably, so we
    // re-offer via a temporary fed by the innermost popped frame's data stored at jump time).
    // Simpler contract: the catch body's frame pointer is tls_catch_frame__, set by the signal layer pre-jump.
    if (!tls_catch_frame) return;
    NX_TRY_FRAME* f = tls_catch_frame;
    tls_catch_frame = nullptr;
    offer_record(*f);
}

NX_TRY_FRAME* nxrt_seh_push(NX_TRY_FRAME* s) {
    install_signals_for_thread();
    s->prev = tls_try_top;
    s->pointers.ExceptionRecord = &s->record;
    s->pointers.ContextRecord = &s->ctx;
    s->magic = NX_TRY_FRAME_MAGIC;
    tls_try_top = s;
    return s;
}

void nxrt_seh_pop(NX_TRY_FRAME* frame) {
    if (tls_try_top == frame) { tls_try_top = frame->prev; frame->magic = 0; return; }
    // popped out of order (a `return` inside an NX_TRY body, or an outer frame popped first after a longjmp
    // out of several scopes): unlink by walking.
    for (NX_TRY_FRAME* f = tls_try_top; f; f = f->prev)
        if (f->prev == frame) { f->prev = frame->prev; frame->magic = 0; break; }
}

unsigned nxrt_seh_depth() {
    unsigned n = 0;
    for (NX_TRY_FRAME* f = tls_try_top; f; f = f->prev) ++n;
    return n;
}

#endif  // !_WIN32
