// SPDX-License-Identifier: GPL-3.0-or-later
// nxrt/win_compat.h: POSIX implementation of the narrow Win32 surface nxrt uses (Linux port).
// Compiled only on non-Windows hosts; included in place of <windows.h> (see the #ifdef pattern the port applies).
// Design notes:
//  * Handles (event / mutex / semaphore / timer / file / thread) live behind one tagged-pointer scheme; CloseHandle is kind-aware.
//  * VirtualAlloc/VirtualQuery maintain their own region table: /proc/self/maps walks are far too slow for the heap paths.
//  * AddVectoredExceptionHandler installs a single SIGSEGV/SIGBUS/SIGILL/SIGFPE handler on an altstack that walks the VEH
//    list; an unclaimed fault falls through to the SetUnhandledExceptionFilter callback, then re-raises with the default
//    disposition so the process dies as it would on Windows.
//  * wchar_t is 4 bytes (UTF-32) here; the MultiByteToWideChar/WideCharToMultiByte shims are UTF-8 <-> UTF-32. nxrt's
//    paths carry only ASCII, so they behave identically to the Windows UTF-16 path.
//  * Cross-thread sampling (SuspendThread + GetThreadContext + RtlVirtualUnwind) has no shim: code guards it with NXRT_NO_THREAD_SAMPLING.
#pragma once
#if !defined(_WIN32)

#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <cerrno>
#include <cwchar>
#include <cwctype>

#include <sys/types.h>

// MSVC calling-convention decorations that survive in vendored headers (the NVML/ADL typedefs in gfx/overlay.cpp);
// on x86-64 SysV every function is cdecl, so the keywords compile away. g++ does not predefine them; gcc (C) does.
#ifndef __cdecl
#define __cdecl
#endif
#ifndef __stdcall
#define __stdcall
#endif
#ifndef __fastcall
#define __fastcall
#endif

// ---- basic scalars / calling convention ------------------------------------------------------------------------------
using BYTE = uint8_t;
using WORD = uint16_t;
using DWORD = uint32_t;
using LONG = int32_t;
using ULONG = uint32_t;
using LONGLONG = int64_t;
using ULONGLONG = uint64_t;
using LONG64 = int64_t;
using ULONG64 = uint64_t;
using DWORD64 = uint64_t;
using QWORD = uint64_t;
using DWORDLONG = uint64_t;
using UINT = unsigned;
using INT = int;
using SHORT = int16_t;
using USHORT = uint16_t;
using CHAR = char;
using WCHAR = wchar_t;
using CCHAR = char;
using BOOL = int;
using BOOLEAN = uint8_t;
using VOID = void;
using SIZE_T = size_t;
using SSIZE_T = intptr_t;
using ULONG_PTR = uintptr_t;
using LONG_PTR = intptr_t;
using DWORD_PTR = uintptr_t;
using KAFFINITY = ULONG_PTR;
using HANDLE = void*;
using HMODULE = void*;
using HINSTANCE = void*;
using HWND = void*;       // opaque; never dereferenced on Linux
using HDC = void*;
using HKEY = void*;
using PVOID = void*;
using LPVOID = void*;
using LPCVOID = const void*;
using PULONG = ULONG*;
using PULONG64 = ULONG64*;
using PLONGLONG = LONGLONG*;
using PUSHORT = USHORT*;
using PBYTE = BYTE*;
using PBOOL = BOOL*;
using PCHAR = char*;
using PWCHAR = wchar_t*;
using LPSTR = char*;
using LPCSTR = const char*;
using LPWSTR = wchar_t*;
using LPCWSTR = const wchar_t*;
using FARPROC = void (*)();
using WNDPROC = void*;

// The x86-64 exception record and context are declared further down (the SEH/VEH section); the thread and file APIs
// above refer to them by pointer only, so a forward declaration is enough.
struct EXCEPTION_RECORD;
struct NX_CONTEXT64;
using CONTEXT = NX_CONTEXT64;
using PCONTEXT = NX_CONTEXT64*;
using NX_PCONTEXT = NX_CONTEXT64*;

#ifndef TRUE
#define TRUE 1
#endif
#ifndef FALSE
#define FALSE 0
#endif

#define WINAPI
#define NTAPI
#define CALLBACK
#define WINAPI_PARTITION_DESKTOP 0x00000001u
#define INFINITE 0xFFFFFFFFu
#define MAX_PATH 260
#define INVALID_HANDLE_VALUE ((HANDLE)(LONG_PTR)-1)
#define MAXIMUM_WAIT_OBJECTS 64
#define ARRAYSIZE(a) (sizeof(a) / sizeof((a)[0]))
#ifndef MIN
#define MIN(a, b) ((a) < (b) ? (a) : (b))
#endif
#ifndef MAX
#define MAX(a, b) ((a) > (b) ? (a) : (b))
#endif

struct LARGE_INTEGER {
    union {
        struct { DWORD LowPart; LONG HighPart; };
        LONGLONG QuadPart;
    };
};
struct ULARGE_INTEGER {
    union {
        struct { DWORD LowPart; DWORD HighPart; };
        ULONGLONG QuadPart;
    };
};
struct FILETIME {
    DWORD dwLowDateTime;
    DWORD dwHighDateTime;
};
struct SYSTEMTIME {
    WORD wYear, wMonth, wDayOfWeek, wDay, wHour, wMinute, wSecond, wMilliseconds;
};

// ---- error codes (only those nxrt references) ------------------------------------------------------------------------
#define ERROR_SUCCESS                 0L
#define ERROR_INVALID_FUNCTION        1L
#define ERROR_FILE_NOT_FOUND          2L
#define ERROR_ACCESS_DENIED           5L
#define ERROR_INVALID_HANDLE          6L
#define ERROR_NOT_ENOUGH_MEMORY       8L
#define ERROR_INVALID_PARAMETER       87L
#define ERROR_HANDLE_EOF              38L
#define ERROR_MORE_DATA               234L
#define ERROR_ALREADY_EXISTS          183L
#define ERROR_NO_MORE_FILES           18L
#define ERROR_TIMEOUT                 1460L
#define ERROR_BUFFER_OVERFLOW         111L
#define ERROR_NO_SUCH_DEVICE          433L
#define ERROR_CALL_NOT_IMPLEMENTED    120L
#define ERROR_MOD_NOT_FOUND           126L
#define ERROR_PROC_NOT_FOUND          127L
#define ERROR_NOT_FOUND               1168L
#define ERROR_FILE_EXISTS             80L
#define ERROR_DISK_FULL               112L
#define ERROR_BAD_PATHNAME            161L
#define ERROR_PRIVILEGE_NOT_HELD      131L
#define ERROR_INSTALL_UNREACHABLE     1271L
#define ERROR_PATH_NOT_FOUND          3L
#define ERROR_INSUFFICIENT_BUFFER     122L
#define ERROR_DIR_NOT_EMPTY           145L
#define ERROR_NOT_SUPPORTED           50L
#define STILL_ACTIVE                  259L
#define ERROR_BAD_ARGUMENTS           160L
#define ERROR_INVALID_ADDRESS         487L
#define ERROR_BAD_LENGTH              24L
#define ERROR_ENVVAR_NOT_FOUND        203L
#define ERROR_ALREADY_INITIALIZED     1132L
#define ERROR_INVALID_POINTER         1413L
#define ERROR_BAD_EXE_FORMAT          193L

// ---- virtual-key codes -----------------------------------------------------------------------------------------------
// The keyboard code in xc2_boot.cpp (and anything else that took <windows.h>) names keys by VK_ constant. The values are
// Windows' own, and the SDL platform layer maps SDL scancodes onto them, so the codes travel unchanged.
#define VK_LBUTTON    0x01
#define VK_RBUTTON    0x02
#define VK_CANCEL     0x03
#define VK_MBUTTON    0x04
#define VK_BACK       0x08
#define VK_TAB        0x09
#define VK_CLEAR      0x0C
#define VK_RETURN     0x0D
#define VK_SHIFT      0x10
#define VK_CONTROL    0x11
#define VK_MENU       0x12
#define VK_PAUSE      0x13
#define VK_CAPITAL    0x14
#define VK_ESCAPE     0x1B
#define VK_SPACE      0x20
#define VK_PRIOR      0x21
#define VK_NEXT       0x22
#define VK_END        0x23
#define VK_HOME       0x24
#define VK_LEFT       0x25
#define VK_UP         0x26
#define VK_RIGHT      0x27
#define VK_DOWN       0x28
#define VK_INSERT     0x2D
#define VK_DELETE     0x2E
#define VK_OEM_1      0xBA
#define VK_OEM_PLUS   0xBB
#define VK_OEM_COMMA  0xBC
#define VK_OEM_MINUS  0xBD
#define VK_OEM_PERIOD 0xBE
#define VK_OEM_2      0xBF
#define VK_OEM_3      0xC0
#define VK_OEM_4      0xDB
#define VK_OEM_5      0xDC
#define VK_OEM_6      0xDD
#define VK_OEM_7      0xDE
#define VK_F1         0x70
#define VK_F2         0x71
#define VK_F3         0x72
#define VK_F4         0x73
#define VK_F5         0x74
#define VK_F6         0x75
#define VK_F7         0x76
#define VK_F8         0x77
#define VK_F9         0x78
#define VK_F10        0x79
#define VK_F11        0x7A
#define VK_F12        0x7B

// ---- file APIs -------------------------------------------------------------------------------------------------------
#define GENERIC_READ                  0x80000000u
#define GENERIC_WRITE                 0x40000000u
#define GENERIC_EXECUTE               0x40000000u  // as used by nxrt probes; matches WRITE bit
#define FILE_SHARE_READ               0x00000001u
#define FILE_SHARE_WRITE              0x00000002u
#define FILE_SHARE_DELETE             0x00000004u
#define CREATE_NEW                    1
#define CREATE_ALWAYS                 2
#define OPEN_EXISTING                 3
#define OPEN_ALWAYS                   4
#define TRUNCATE_EXISTING             5
#define FILE_ATTRIBUTE_READONLY         0x1u
#define FILE_ATTRIBUTE_HIDDEN           0x2u
#define FILE_ATTRIBUTE_SYSTEM           0x4u
#define FILE_ATTRIBUTE_NORMAL         0x80u
#define FILE_ATTRIBUTE_DIRECTORY      0x10u
#define FILE_ATTRIBUTE_TEMPORARY      0x100u
#define FILE_ATTRIBUTE_OFFLINE        0x1000u
#define FILE_ATTRIBUTE_NOT_CONTENT_INDEXED 0x2000u
#define FILE_FLAG_SEQUENTIAL_SCAN     0x08000000u
#define FILE_FLAG_RANDOM_ACCESS       0x10000000u
#define FILE_FLAG_DELETE_ON_CLOSE     0x04000000u
#define FILE_FLAG_WRITE_THROUGH       0x80000000u
#define FILE_FLAG_OVERLAPPED          0x40000000u
#define FILE_FLAG_BACKUP_SEEK         0x02000000u
#define FILE_FLAG_NO_BUFFERING        0x20000000u
#define INVALID_SET_FILE_POINTER      ((DWORD)-1)
#define FILE_BEGIN 0
#define FILE_CURRENT 1
#define FILE_END 2
#define MOVEFILE_REPLACE_EXISTING     0x1u
#define MOVEFILE_WRITE_THROUGH        0x8u
#define MOVEFILE_DELAY_UNTIL_REBOOT   0x4u
enum GET_FILEEX_INFO_LEVELS { GetFileExInfoStandard, GetFileExMaxInfoLevel };

// OVERLAPPED: only the offset fields matter here; ReadFile/WriteFile use them as positioned I/O (pread/pwrite),
// no asynchronous completion ports are modelled, so hEvent stays unused.
struct OVERLAPPED {
    ULONG_PTR Internal;
    ULONG_PTR InternalHigh;
    union {
        struct { DWORD Offset; DWORD OffsetHigh; };
        void* Pointer;
    };
    HANDLE hEvent;
};

struct WIN32_FILE_ATTRIBUTE_DATA {
    DWORD dwFileAttributes;
    FILETIME ftCreationTime;
    FILETIME ftLastAccessTime;
    FILETIME ftLastWriteTime;
    DWORD nFileSizeHigh;
    DWORD nFileSizeLow;
};

// ---- threads ---------------------------------------------------------------------------------------------------------
#define CREATE_SUSPENDED                  0x00000004u
#define STACK_SIZE_PARAM_IS_A_RESERVATION 0x00010000u
#define THREAD_SUSPEND_RESUME             0x00000002u
#define THREAD_GET_CONTEXT                0x00000008u
#define THREAD_SET_CONTEXT                0x00000010u
#define THREAD_SET_INFORMATION            0x00000020u
#define THREAD_QUERY_INFORMATION          0x00000040u
#define THREAD_SET_LIMITED_INFORMATION    0x00000400u
#define THREAD_QUERY_LIMITED_INFORMATION  0x00000800u
#define THREAD_ALL_ACCESS                 0x001F0FFFu
#define SYNCHRONIZE                       0x00100000u
#define PROCESS_TERMINATE                 0x00000001u
#define PROCESS_SET_INFORMATION           0x00000200u
#define PROCESS_QUERY_INFORMATION         0x00000400u
#define PROCESS_VM_READ                   0x00000010u
#define PROCESS_VM_WRITE                  0x00000020u
#define PROCESS_QUERY_LIMITED_INFORMATION 0x00001000u
#define PROCESS_ALL_ACCESS                0x001F0FFFu
#define DUPLICATE_SAME_ACCESS             0x00000002u
#define DUPLICATE_CLOSE_SOURCE            0x00000001u
#define THREAD_BASE_PRIORITY_LOWRT        15
#define THREAD_PRIORITY_LOWEST            (-2)
#define THREAD_PRIORITY_BELOW_NORMAL      (-1)
#define THREAD_PRIORITY_NORMAL            0
#define THREAD_PRIORITY_ABOVE_NORMAL      1
#define THREAD_PRIORITY_HIGHEST           2
#define THREAD_PRIORITY_TIME_CRITICAL     15
#define THREAD_PRIORITY_ERROR_RETURN      (-1)
#define REALTIME_PRIORITY_CLASS           0x00000100u
#define HIGH_PRIORITY_CLASS               0x00000080u
#define ABOVE_NORMAL_PRIORITY_CLASS       0x00008000u
#define NORMAL_PRIORITY_CLASS             0x00000020u
#define BELOW_NORMAL_PRIORITY_CLASS       0x00004000u
#define IDLE_PRIORITY_CLASS               0x00000040u

// One processor inside a group (Windows' NUMA-aware processor number). Groups are always 0 here.
struct PROCESSOR_NUMBER {
    WORD Group;
    BYTE Number;
    BYTE Reserved;
};
struct GROUP_AFFINITY {
    KAFFINITY Mask;
    WORD Group;
    WORD Reserved[3];
};

typedef DWORD (*LPTHREAD_START_ROUTINE)(void*);
HANDLE CreateThread(void* sec, SIZE_T stack, LPTHREAD_START_ROUTINE fn, void* arg, DWORD flags, DWORD* tid);
VOID ExitThread(DWORD code);
DWORD ResumeThread(HANDLE h);                  // also used to resume a CREATE_SUSPENDED thread; the shim thread is already running
DWORD SuspendThread(HANDLE h);                 // not supported on Linux: returns (DWORD)-1 so sampling code takes its failure path
BOOL GetThreadContext(HANDLE h, CONTEXT* c);   // not supported on Linux: returns 0 (see NXRT_NO_THREAD_SAMPLING)
DWORD GetThreadId(HANDLE h);
HANDLE OpenThread(DWORD access, BOOL inherit, DWORD tid);       // only threads created by this shim resolve
HANDLE OpenProcess(DWORD access, BOOL inherit, DWORD pid);      // pid == this process returns a process handle; other pids /proc/<pid>
HANDLE GetCurrentThread();                   // pseudo-handle, valid in this thread only
HANDLE GetCurrentProcess();
DWORD GetCurrentThreadId();
DWORD GetCurrentProcessId();
BOOL TerminateProcess(HANDLE h, UINT code);
VOID ExitProcess(UINT code);
BOOL GetExitCodeProcess(HANDLE h, DWORD* code);
BOOL SetThreadPriority(HANDLE h, int prio);
int GetThreadPriority(HANDLE h);
BOOL SetPriorityClass(HANDLE proc, DWORD cls);
DWORD GetPriorityClass(HANDLE proc);
BOOL SetThreadPriorityBoost(HANDLE h, BOOL disable);
BOOL SetProcessAffinityUpdate(HANDLE proc, BOOL enable);
KAFFINITY SetThreadAffinityMask(HANDLE h, KAFFINITY mask);
BOOL GetProcessAffinityMask(HANDLE proc, KAFFINITY* proc_mask, KAFFINITY* system_mask);
BOOL GetThreadGroupAffinity(HANDLE thread, GROUP_AFFINITY* aff);   // Group is always 0 on the shim
BOOL SetThreadIdealProcessorEx(HANDLE h, PROCESSOR_NUMBER* ideal, PROCESSOR_NUMBER* previous);
BOOL GetThreadIdealProcessorEx(HANDLE h, PROCESSOR_NUMBER* ideal);
DWORD GetCurrentProcessorNumber();
BOOL GetCurrentProcessorNumberEx(PROCESSOR_NUMBER* pn);
BOOL QueryThreadCycleTime(HANDLE h, PULONG64 cycles);
BOOL GetProcessTimes(HANDLE proc, FILETIME* creation, FILETIME* exit_, FILETIME* kernel, FILETIME* user);
BOOL GetThreadTimes(HANDLE h, FILETIME* creation, FILETIME* exit_, FILETIME* kernel, FILETIME* user);
// Machine-wide times since boot (100 ns units); the low byte of each output may be nullptr-exempt like Windows.
BOOL GetSystemTimes(FILETIME* idle, FILETIME* kernel, FILETIME* user);
BOOL SetThreadDescription(HANDLE h, const wchar_t* name);
BOOL SwitchToThread();
BOOL SetThreadStackGuarantee(DWORD* bytes);
// CopyMemory through a guard: never faults, so sampler-style probes of possibly unmapped addresses work.
SIZE_T ReadProcessMemory(HANDLE proc, const void* addr, void* out, SIZE_T size, SIZE_T* read_out);
SIZE_T WriteProcessMemory(HANDLE proc, void* addr, const void* in, SIZE_T size, SIZE_T* written);
BOOL IsBadReadPtr(const void* addr, SIZE_T size);
BOOL IsBadWritePtr(void* addr, SIZE_T size);
inline void YieldProcessor() {}
// DuplicateHandle: only the nxrt watchdog pattern (duplicate a thread handle for sampling) is modelled; the duplicated
// handle is the same tagged pointer and sampling itself is gated off by NXRT_NO_THREAD_SAMPLING.
BOOL DuplicateHandle(HANDLE src_proc, HANDLE src, HANDLE dst_proc, HANDLE* out, DWORD access, BOOL inherit, DWORD options);

// ---- process creation (the test suite spawns this very exe as a child; tests/lift drives the same way) -----------------
// The shim implements it as fork + execve: the child gets the parent's environment (so SetEnvironmentVariableA
// reaches it) and, with CREATE_SUSPENDED, stops itself before exec until ResumeThread sends SIGCONT.
#define CREATE_NEW_CONSOLE           0x00000010u
#define CREATE_DEFAULT_ERROR_MODE    0x04000000u
#define CREATE_NEW_PROCESS_GROUP     0x00000200u
#define CREATE_UNICODE_ENVIRONMENT   0x00000400u
#define CREATE_BREAKAWAY_FROM_JOB    0x01000000u
#define CREATE_NO_WINDOW             0x08000000u
#define EXTENDED_STARTUPINFO_PRESENT 0x00080000u
#define STARTF_USESHOWWINDOW         0x00000001u
#define STARTF_USESIZE               0x00000002u
#define STARTF_USEPOSITION           0x00000004u
#define STARTF_USECOUNTCHARS         0x00000008u
#define STARTF_USEFILLATTRIBUTE      0x00000010u
#define STARTF_RUNFULLSCREEN         0x00000020u
#define STARTF_FORCEONFEEDBACK       0x00000040u
#define STARTF_USESTDHANDLES         0x00000100u
#define STARTF_USEHOTKEY            0x00000200u

struct STARTUPINFOA {
    DWORD cb;
    char* lpReserved;
    char* lpDesktop;
    char* lpTitle;
    DWORD dwX;
    DWORD dwY;
    DWORD dwXSize;
    DWORD dwYSize;
    DWORD dwXCountChars;
    DWORD dwYCountChars;
    DWORD dwFillAttribute;
    DWORD dwFlags;
    WORD wShowWindow;
    WORD cbReserved2;
    BYTE* lpReserved2;
    HANDLE hStdInput;
    HANDLE hStdOutput;
    HANDLE hStdError;
};
struct STARTUPINFOW {
    DWORD cb;
    wchar_t* lpReserved;
    wchar_t* lpDesktop;
    wchar_t* lpTitle;
    DWORD dwX;
    DWORD dwY;
    DWORD dwXSize;
    DWORD dwYSize;
    DWORD dwXCountChars;
    DWORD dwYCountChars;
    DWORD dwFillAttribute;
    DWORD dwFlags;
    WORD wShowWindow;
    WORD cbReserved2;
    BYTE* lpReserved2;
    HANDLE hStdInput;
    HANDLE hStdOutput;
    HANDLE hStdError;
};
struct PROCESS_INFORMATION {
    HANDLE hProcess;
    HANDLE hThread;
    DWORD dwProcessId;
    DWORD dwThreadId;
};

BOOL CreateProcessA(const char* app, char* cmdline, void* proc_sa, void* thread_sa, BOOL inherit, DWORD flags,
                    const void* env, const char* cwd, STARTUPINFOA* si, PROCESS_INFORMATION* pi);
BOOL CreateProcessW(const wchar_t* app, wchar_t* cmdline, void* proc_sa, void* thread_sa, BOOL inherit, DWORD flags,
                    const void* env, const wchar_t* cwd, STARTUPINFOW* si, PROCESS_INFORMATION* pi);

// ---- job objects (tests/test_kernel_sync.cpp: the CPU-contention hogs) ------------------------------------------------
// A job is a pid list plus the KILL_ON_JOB_CLOSE flag: closing the job handle ends every process still in it, which
// is exactly what the test uses it for. Per-process limits (memory, CPU time) are not modelled.
#define JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE 0x00002000u
struct JOBOBJECT_BASIC_LIMIT_INFORMATION {
    LARGE_INTEGER PerProcessUserTimeLimit;
    LARGE_INTEGER PerJobUserTimeLimit;
    DWORD LimitFlags;
    SIZE_T MinimumWorkingSetSize;
    SIZE_T MaximumWorkingSetSize;
    DWORD ActiveProcessLimit;
    ULONG_PTR Affinity;
    DWORD PriorityClass;
    DWORD SchedulingClass;
};
struct IO_COUNTERS {
    ULONGLONG ReadOperationCount;
    ULONGLONG WriteOperationCount;
    ULONGLONG OtherOperationCount;
    ULONGLONG ReadTransferCount;
    ULONGLONG WriteTransferCount;
    ULONGLONG OtherTransferCount;
};
struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
    JOBOBJECT_BASIC_LIMIT_INFORMATION BasicLimitInformation;
    IO_COUNTERS IoInfo;
    SIZE_T ProcessMemoryLimit;
    SIZE_T JobMemoryLimit;
    SIZE_T PeakProcessMemoryUsed;
    SIZE_T PeakJobMemoryUsed;
};
#define JobObjectExtendedLimitInformation 9L

HANDLE CreateJobObjectA(void* sec, const char* name);
HANDLE CreateJobObjectW(void* sec, const wchar_t* name);
BOOL SetInformationJobObject(HANDLE job, DWORD info_class, const void* info, DWORD len);
BOOL AssignProcessToJobObject(HANDLE job, HANDLE proc);
BOOL TerminateJobObject(HANDLE job, UINT code);
BOOL QueryInformationJobObject(HANDLE job, DWORD info_class, void* info, DWORD len, DWORD* return_len);
BOOL SetProcessAffinityMask(HANDLE proc, KAFFINITY mask);

// ---- NtQuerySystemInformation (kernel/starvation_guard.cpp) ----------------------------------------------------------
// Only SystemProcessInformation (class 5) is modelled; it is built from /proc, and the record layouts the caller
// static_asserts (SYSTEM_PROCESS_INFORMATION / SYSTEM_THREAD_INFORMATION) are filled in exactly.
#define SystemProcessInformation 5
typedef LONG (*PTHREAD_START_NTSIG)();
LONG NtQuerySystemInformation(ULONG info_class, void* buf, ULONG len, PULONG return_len);

// ---- synchronization -------------------------------------------------------------------------------------------------
HANDLE CreateEventW(void* sec, BOOL manual_reset, BOOL initial, const wchar_t* name);
HANDLE CreateEventA(void* sec, BOOL manual_reset, BOOL initial, const char* name);
BOOL SetEvent(HANDLE h);
BOOL ResetEvent(HANDLE h);
BOOL PulseEvent(HANDLE h);
DWORD WaitForSingleObject(HANDLE h, DWORD ms);
DWORD WaitForSingleObjectEx(HANDLE h, DWORD ms, BOOL alertable);
DWORD WaitForMultipleObjects(DWORD n, const HANDLE* hs, BOOL all, DWORD ms);
HANDLE CreateMutexW(void* sec, BOOL initial, const wchar_t* name);
HANDLE CreateMutexA(void* sec, BOOL initial, const char* name);
BOOL ReleaseMutex(HANDLE h);
HANDLE CreateSemaphoreW(void* sec, LONG count, LONG max_count, const wchar_t* name);
HANDLE CreateSemaphoreA(void* sec, LONG count, LONG max_count, const char* name);
// Named semaphores are the one sync object the tests use across processes (a CreateProcess child opens the parent's
// "Local\..." semaphore), so the shim backs them with POSIX sem_open.
HANDLE OpenSemaphoreA(DWORD access, BOOL inherit, const char* name);
HANDLE OpenSemaphoreW(DWORD access, BOOL inherit, const wchar_t* name);
#define SEMAPHORE_MODIFY_STATE 0x00000002u
#define SEMAPHORE_ALL_ACCESS   0x001F0003u
BOOL ReleaseSemaphore(HANDLE h, LONG release, LONG* prev);
#define WAIT_OBJECT_0   0x00000000L
#define WAIT_ABANDONED  0x00000080L
#define WAIT_TIMEOUT    0x00000102L
#define WAIT_FAILED     0xFFFFFFFFL

struct CRITICAL_SECTION { void* impl; };
void InitializeCriticalSection(CRITICAL_SECTION* cs);
void InitializeCriticalSectionAndSpinCount(CRITICAL_SECTION* cs, DWORD spin);
void DeleteCriticalSection(CRITICAL_SECTION* cs);
void EnterCriticalSection(CRITICAL_SECTION* cs);
BOOL TryEnterCriticalSection(CRITICAL_SECTION* cs);
void LeaveCriticalSection(CRITICAL_SECTION* cs);

struct SRWLOCK { void* impl; };
#define SRWLOCK_INIT { nullptr }
void InitializeSRWLock(SRWLOCK* l);
void AcquireSRWLockExclusive(SRWLOCK* l);
BOOL TryAcquireSRWLockExclusive(SRWLOCK* l);
void ReleaseSRWLockExclusive(SRWLOCK* l);
void AcquireSRWLockShared(SRWLOCK* l);
BOOL TryAcquireSRWLockShared(SRWLOCK* l);
void ReleaseSRWLockShared(SRWLOCK* l);

struct CONDITION_VARIABLE { void* impl; };
void InitializeConditionVariable(CONDITION_VARIABLE* cv);
BOOL WakeConditionVariable(CONDITION_VARIABLE* cv);
BOOL WakeAllConditionVariable(CONDITION_VARIABLE* cv);
BOOL SleepConditionVariableCS(CONDITION_VARIABLE* cv, CRITICAL_SECTION* cs, DWORD ms);
BOOL SleepConditionVariableSRW(CONDITION_VARIABLE* cv, SRWLOCK* l, DWORD ms, DWORD flags);
#define CONDITION_VARIABLE_LOCKMODE_SHARED 1

// ---- waitable timers (kernel/time.cpp) -------------------------------------------------------------------------------
#define CREATE_WAITABLE_TIMER_MANUAL_RESET      0x00000001u
#define CREATE_WAITABLE_TIMER_HIGH_RESOLUTION   0x00000002u
HANDLE CreateWaitableTimerExW(void* sec, const wchar_t* name, DWORD flags, DWORD access);
BOOL SetWaitableTimer(HANDLE h, const LARGE_INTEGER* due, LONG period_ms, void* resfn, void* arg, BOOL resume);
BOOL SetWaitableTimerEx(HANDLE h, const LARGE_INTEGER* due, LONG period_ms, void* resfn, void* arg, void* io_completion, LONG wake_mode);
BOOL CancelWaitableTimer(HANDLE h);
HANDLE CreateWaitableTimerW(void* sec, BOOL manual_reset, const wchar_t* name);

// ---- memory ----------------------------------------------------------------------------------------------------------
#define MEM_FREE        0x0u        // MEMORY_BASIC_INFORMATION.State: no reservation here (Windows uses 0)
#define MEM_COMMIT      0x1000u
#define MEM_RESERVE     0x2000u
#define MEM_DECOMMIT    0x4000u
#define MEM_RELEASE     0x10000u
#define MEM_RESET       0x8000u
#define MEM_WRITE_WATCH 0x200000u
#define MEM_TOP_DOWN    0x100000u   // placement hint only: the shim lets the kernel choose (mmap has no top-down mode)
#define PAGE_WRITE_WATCH 0x200u   // VirtualQuery reports this alongside the PAGE_* protection of write-watch rows
#define PAGE_NOACCESS   0x01u
#define PAGE_READONLY   0x02u
#define PAGE_READWRITE  0x04u
#define PAGE_WRITECOPY  0x08u
#define PAGE_EXECUTE    0x10u
#define PAGE_EXECUTE_READ       0x20u
#define PAGE_EXECUTE_READWRITE  0x40u
#define PAGE_EXECUTE_WRITECOPY  0x80u
#define PAGE_WRITECOMBINE       0x400u
#define PAGE_GUARD              0x100u
#define MEM_IMAGE 0x1000000u
#define MEM_MAPPED 0x4000000u
#define MEM_PRIVATE 0x20000u

struct MEMORY_BASIC_INFORMATION {
    void* BaseAddress;
    void* AllocationBase;
    DWORD AllocationProtect;
    SIZE_T RegionSize;
    DWORD State;      // MEM_FREE (0) / MEM_RESERVE / MEM_COMMIT
    DWORD Protect;
    DWORD Type;
};

void* VirtualAlloc(void* addr, SIZE_T size, DWORD alloc_type, DWORD protect);
BOOL VirtualFree(void* addr, SIZE_T size, DWORD free_type);
BOOL VirtualProtect(void* addr, SIZE_T size, DWORD new_prot, DWORD* old_prot);
SIZE_T VirtualQuery(LPCVOID addr, MEMORY_BASIC_INFORMATION* mbi, SIZE_T len);
void FlushInstructionCache(HANDLE proc, const void* addr, SIZE_T size);

// MSVC's aligned heap. The tests use it for the 16-byte aligned IPC message buffers; glibc's aligned_alloc needs the
// size to be a multiple of the alignment, which matches how these buffers are sized (0x1000 bytes, 16-byte aligned).
inline void* _aligned_malloc(SIZE_T size, SIZE_T alignment) {
    if (alignment == 0) alignment = 1;
    SIZE_T aligned = (size + alignment - 1) & ~(alignment - 1);
    void* p = nullptr;
    if (posix_memalign(&p, alignment < sizeof(void*) ? sizeof(void*) : alignment, aligned ? aligned : alignment) != 0)
        return nullptr;
    return p;
}
inline void _aligned_free(void* p) { free(p); }
inline void* _aligned_realloc(void* p, SIZE_T size, SIZE_T alignment) {
    void* n = _aligned_malloc(size, alignment);
    if (!n || !p) return n;
    memcpy(n, p, size);
    free(p);
    return n;
}

// ---- write watch (mem/write_watch.cpp) -------------------------------------------------------------------------------
// The shim keeps a per-page dirty bitmap for every MEM_WRITE_WATCH reservation. A write to an armed page faults
// (the pages are mapped PROT_READ), the signal layer marks the page dirty and releases it, and GetWriteWatch hands
// out the dirty pages, optionally clearing the bitmap. granularity reports the 64 KiB Windows watch granularity.
#define WRITE_WATCH_FLAG_RESET 0x1u
SIZE_T GetWriteWatch(ULONG reset_flag, void* base_addr, SIZE_T region_size, void** addresses, ULONG_PTR* count_elements, ULONG* granularity);
SIZE_T ResetWriteWatch(void* base_addr, SIZE_T region_size);
bool nxrt_ww_fast();   // write watch through the kernel (userfaultfd async WP + PAGEMAP_SCAN) instead of page faults
// One acquisition of the region table for the page tracker's arm of a VAMM range (mem/write_watch.cpp): checks that
// every page of [base, base+size) is committed private read-write (or read-only with `armed`, i.e. already armed by
// the caller) and re-arms its write watch. 0 armed; 1 a page is not ours to take (nothing changed); 2 the table
// stayed busy for wait_ms (nothing changed; the caller reads the pool for that bind instead).
int ww_arm_kernel(void* base, SIZE_T size, int armed, int wait_ms);

// ---- file mappings / sections (mem/memory.cpp heap + alias views) -----------------------------------------------------
// A pagefile-backed section is a memfd of the requested size; a view is an MAP_SHARED mapping, optionally at a fixed
// address (MapViewOfFileEx), and the region table records it as MEM_MAPPED so VirtualQuery reports it like Windows.
#define SEC_COMMIT   0x08000000u
#define SEC_RESERVE  0x04000000u
#define SEC_NOCACHE  0x10000000u
#define SEC_IMAGE    0x01000000u
#define FILE_MAP_COPY  0x00000001u
#define FILE_MAP_WRITE 0x00000002u
#define FILE_MAP_READ  0x00000004u
#define FILE_MAP_ALL_ACCESS 0x000F001Fu
HANDLE CreateFileMappingA(HANDLE file, void* sec_attr, DWORD protect, DWORD max_high, DWORD max_low, const char* name);
HANDLE CreateFileMappingW(HANDLE file, void* sec_attr, DWORD protect, DWORD max_high, DWORD max_low, const wchar_t* name);
void* MapViewOfFile(HANDLE section, DWORD access, DWORD off_high, DWORD off_low, SIZE_T count);
void* MapViewOfFileEx(HANDLE section, DWORD access, DWORD off_high, DWORD off_low, SIZE_T count, void* addr);
BOOL UnmapViewOfFile(const void* addr);
BOOL FlushViewOfFile(const void* addr, SIZE_T len);

struct SYSTEM_INFO {
    union { DWORD dwOemId; struct { WORD wProcessorArchitecture; WORD wReserved; }; };
    DWORD dwPageSize;
    void* lpMinimumApplicationAddress;
    void* lpMaximumApplicationAddress;
    DWORD_PTR dwActiveProcessorMask;
    DWORD dwNumberOfProcessors;
    DWORD dwProcessorType;
    DWORD dwAllocationGranularity;
    WORD wProcessorLevel;
    WORD wProcessorRevision;
};
void GetSystemInfo(SYSTEM_INFO* si);

struct MEMORYSTATUSEX {
    DWORD dwLength;
    DWORD dwMemoryLoad;
    ULONGLONG ullTotalPhys;
    ULONGLONG ullAvailPhys;
    ULONGLONG ullTotalPageFile;
    ULONGLONG ullAvailPageFile;
    ULONGLONG ullTotalVirtual;
    ULONGLONG ullAvailVirtual;
    ULONGLONG ullAvailExtendedVirtual;
};
BOOL GlobalMemoryStatusEx(MEMORYSTATUSEX* st);
BOOL GetPhysicallyInstalledSystemMemory(ULONGLONG* kb);

#ifndef _WIN32
// MSVC spellings GCC accepts the same way.
#define __declspec(x) __attribute__((x))
#endif

// ---- structured exceptions / vectored handlers -----------------------------------------------------------------------
#define EXCEPTION_ACCESS_VIOLATION          ((DWORD)0xC0000005L)
#define EXCEPTION_IN_PAGE_ERROR             ((DWORD)0xC0000006L)
#define EXCEPTION_GUARD_PAGE                ((DWORD)0x80000001L)
#define EXCEPTION_DATATYPE_MISALIGNMENT     ((DWORD)0x80000002L)
#define EXCEPTION_BREAKPOINT                ((DWORD)0x80000003L)
#define EXCEPTION_SINGLE_STEP               ((DWORD)0x80000004L)
#define EXCEPTION_ILLEGAL_INSTRUCTION       ((DWORD)0xC000001DL)
#define EXCEPTION_NONCONTINUABLE_EXCEPTION  ((DWORD)0xC0000087L)
#define EXCEPTION_FLT_OVERFLOW              ((DWORD)0xC0000091L)   // STATUS_FLOAT_OVERFLOW shares the INT_OVERFLOW value
#define EXCEPTION_INT_INVALID_OPERATION     ((DWORD)0xC0000090L)
#define EXCEPTION_NONCONTINUABLE            0x1u
#define EXCEPTION_INT_OVERFLOW              ((DWORD)0xC0000091L)
#define EXCEPTION_FLT_INVALID_OPERATION     ((DWORD)0xC0000090L)
#define EXCEPTION_FLT_DIVIDE_BY_ZERO        ((DWORD)0xC000008EL)
#define EXCEPTION_INT_DIVIDE_BY_ZERO        ((DWORD)0xC0000094L)
#define EXCEPTION_PRIV_INSTRUCTION          ((DWORD)0xC0000096L)
#define EXCEPTION_STACK_OVERFLOW            ((DWORD)0xC00000FDL)
#define EXCEPTION_CONTINUE_EXECUTION        ((LONG)-1)
#define EXCEPTION_CONTINUE_SEARCH           ((LONG)0)
#define EXCEPTION_EXECUTE_HANDLER           ((LONG)1)
#define EXCEPTION_MAXIMUM_PARAMETERS        15

struct EXCEPTION_RECORD {
    DWORD ExceptionCode;
    DWORD ExceptionFlags;
    struct EXCEPTION_RECORD* ExceptionRecord;
    void* ExceptionAddress;
    DWORD NumberParameters;
    ULONG_PTR ExceptionInformation[EXCEPTION_MAXIMUM_PARAMETERS];
};
using PEXCEPTION_RECORD = EXCEPTION_RECORD*;

// Minimal x86-64 context handed to VEH handlers (superset of what nxrt reads). The member names match the Windows
// CONTEXT64 spelling so diag code (sampler, watchdog, stackwalk) compiles unchanged on both hosts.
struct NX_CONTEXT64 {
    uint64_t Rax, Rcx, Rdx, Rbx, Rsp, Rbp, Rsi, Rdi;
    uint64_t R8, R9, R10, R11, R12, R13, R14, R15;
    uint64_t Rip;
    uint64_t EFlags;
    uint16_t SegCs, SegSs, SegDs, SegEs, SegFs, SegGs;
    uint64_t fs_base, gs_base;      // Linux-only: the thread bases a signal frame carries (no Windows equivalent read)
    uint32_t ContextFlags;
};
#define CONTEXT_CONTROL  0x00000001u
#define CONTEXT_INTEGER  0x00000002u
#define CONTEXT_SEGMENTS 0x00000004u
#define CONTEXT_FLOATING_POINT 0x00000008u
#define CONTEXT_DEBUG_REGISTERS 0x00000010u
#define CONTEXT_ALL (CONTEXT_CONTROL | CONTEXT_INTEGER | CONTEXT_SEGMENTS | CONTEXT_FLOATING_POINT | CONTEXT_DEBUG_REGISTERS)
#define CONTEXT_FULL 0x10001u

struct EXCEPTION_POINTERS {
    PEXCEPTION_RECORD ExceptionRecord;
    PCONTEXT ContextRecord;
};
using PEXCEPTION_POINTERS = EXCEPTION_POINTERS*;
using PVECTORED_EXCEPTION_HANDLER = LONG (*)(PEXCEPTION_POINTERS);
using LPTOP_LEVEL_EXCEPTION_FILTER = LONG (*)(PEXCEPTION_POINTERS);
PVOID AddVectoredExceptionHandler(ULONG first, PVECTORED_EXCEPTION_HANDLER fn);
ULONG RemoveVectoredExceptionHandler(PVOID handle);
LPTOP_LEVEL_EXCEPTION_FILTER SetUnhandledExceptionFilter(LPTOP_LEVEL_EXCEPTION_FILTER fn);
BOOL IsDebuggerPresent();
VOID OutputDebugStringA(const char* s);
VOID OutputDebugStringW(const wchar_t* s);
VOID DebugBreakFn(void);
#ifdef DebugBreak
#undef DebugBreak
#endif
#define DebugBreak DebugBreakFn

// ---- timing ----------------------------------------------------------------------------------------------------------
BOOL QueryPerformanceCounter(LARGE_INTEGER* out);
BOOL QueryPerformanceFrequency(LARGE_INTEGER* out);
ULONGLONG GetTickCount64();
VOID Sleep(DWORD ms);
VOID SleepEx(DWORD ms, BOOL alertable);
BOOL timeBeginPeriod(UINT res_ms);
BOOL timeEndPeriod(UINT res_ms);
void GetSystemTime(SYSTEMTIME* st);
void GetLocalTime(SYSTEMTIME* st);
void GetSystemTimePreciseAsFileTime(FILETIME* ft);
void GetSystemTimeAsFileTime(FILETIME* ft);
BOOL SystemTimeToFileTime(const SYSTEMTIME* st, FILETIME* ft);
BOOL FileTimeToSystemTime(const FILETIME* ft, SYSTEMTIME* st);
inline LONGLONG FileTimeToLL(const FILETIME& ft) { return (LONGLONG)ft.dwHighDateTime << 32 | ft.dwLowDateTime; }
FILETIME LLToFileTime(LONGLONG v);

// MSVC's secure CRT time helpers (errno-style return); same semantics as localtime_r / gmtime_r.
inline int localtime_s(std::tm* out, const std::time_t* t) { return localtime_r(t, out) ? 0 : EINVAL; }
inline int gmtime_s(std::tm* out, const std::time_t* t) { return gmtime_r(t, out) ? 0 : EINVAL; }

// MSVC's environment setter (errno-style return); an empty value unsets the variable, exactly like _putenv_s.
inline int _putenv_s(const char* name, const char* value) {
    if (!name || !*name) return EINVAL;
    if (!value || !*value) return unsetenv(name) == 0 ? 0 : EINVAL;
    return setenv(name, value, 1) == 0 ? 0 : EINVAL;
}

// ---- bcrypt.h subset (services/misc.cpp csrng) -------------------------------------------------------------------------------
using NTSTATUS = int32_t;
#define BCRYPT_USE_SYSTEM_PREFERRED_RNG 0x00000002u
#define BCRYPT_SUCCESS(r) ((NTSTATUS)(r) >= 0)
NTSTATUS BCryptGenRandom(void* algorithm, unsigned char* buffer, ULONG cb_buffer, ULONG flags);

// ---- time zones (services/timezone.cpp builds the game's tz table from these) ----------------------------------------
#define TIME_ZONE_ID_UNKNOWN   0
#define TIME_ZONE_ID_STANDARD  1
#define TIME_ZONE_ID_DAYLIGHT  2
#define TIME_ZONE_ID_INVALID   ((DWORD)0xFFFFFFFFu)
#define MAX_TIME_ZONE_NAME_LEN 256
#define MAX_TOOLS_LENGTH       256

struct TIME_ZONE_INFORMATION {
    LONG Bias;                       // minutes west of UTC
    wchar_t StandardName[32];
    SYSTEMTIME StandardDate;
    LONG StandardBias;
    wchar_t DaylightName[32];
    SYSTEMTIME DaylightDate;
    LONG DaylightBias;
};
struct DYNAMIC_TIME_ZONE_INFORMATION {
    LONG Bias;
    wchar_t StandardName[32];
    SYSTEMTIME StandardDate;
    LONG StandardBias;
    wchar_t DaylightName[32];
    SYSTEMTIME DaylightDate;
    LONG DaylightBias;
    wchar_t TimeZoneKeyName[MAX_TIME_ZONE_NAME_LEN];
    BOOL DynamicDaylightTimeDisabled;
};
DWORD GetDynamicTimeZoneInformation(DYNAMIC_TIME_ZONE_INFORMATION* tzi);
BOOL GetTimeZoneInformationForYear(WORD year, DYNAMIC_TIME_ZONE_INFORMATION* dtzi, TIME_ZONE_INFORMATION* tzi);

// ---- modules / dlopen ------------------------------------------------------------------------------------------------
HMODULE LoadLibraryA(const char* name);
HMODULE LoadLibraryW(const wchar_t* name);
HMODULE LoadLibraryExW(const wchar_t* name, HANDLE file, DWORD flags);
#define LOAD_LIBRARY_SEARCH_SYSTEM32 0x00000800u
#define LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR 0x00000100u
#define LOAD_WITH_ALTERED_SEARCH_PATH 0x00000008u
FARPROC GetProcAddress(HMODULE m, const char* name);
BOOL FreeLibrary(HMODULE m);
HMODULE GetModuleHandleA(const char* name);
HMODULE GetModuleHandleW(const wchar_t* name);
#define GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT 0x00000002u
#define GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS       0x00000004u
BOOL GetModuleHandleExA(DWORD flags, const char* name_or_addr, HMODULE* out);
BOOL GetModuleHandleExW(DWORD flags, const wchar_t* name_or_addr, HMODULE* out);
DWORD GetModuleFileNameA(HMODULE m, char* buf, DWORD size);
DWORD GetModuleFileNameW(HMODULE m, wchar_t* buf, DWORD size);

// Linux shim query (not a Win32 API): if host_addr is exactly one of the shim's own Win32 implementations that
// GetProcAddress hands out, return the Windows module that implementation stands in for ("kernel32.dll" or
// "kernelbase.dll"), else nullptr. diag/symbols.cpp uses it so a frame inside the shim is not attributed to a
// neighbouring symbol of the exe the way Windows would never attribute a kernel32 frame to the exe's map.
const char* win_compat_shim_function(uint64_t host_addr);

// ---- file handle APIs ------------------------------------------------------------------------------------------------
HANDLE CreateFileW(const wchar_t* name, DWORD access, DWORD share, void* sec, DWORD disp, DWORD flags, HANDLE templ);
HANDLE CreateFileA(const char* name, DWORD access, DWORD share, void* sec, DWORD disp, DWORD flags, HANDLE templ);
BOOL ReadFile(HANDLE h, void* buf, DWORD size, DWORD* read_out, OVERLAPPED* ov);
BOOL WriteFile(HANDLE h, const void* buf, DWORD size, DWORD* written, OVERLAPPED* ov);
BOOL SetFilePointerEx(HANDLE h, LARGE_INTEGER off, LARGE_INTEGER* newoff, DWORD origin);
DWORD SetFilePointer(HANDLE h, LONG dist_low, LONG* dist_high, DWORD origin);   // 64-bit offset from dist_high:dist_low
BOOL GetFileSizeEx(HANDLE h, LARGE_INTEGER* size);
BOOL SetEndOfFile(HANDLE h);
// File system control codes (CTL_CODE(FILE_DEVICE_FILE_SYSTEM, ...)); FSCTL_SET_SPARSE is the only one in use.
#define FSCTL_SET_SPARSE 0x00090030u
BOOL DeviceIoControl(HANDLE file, DWORD ioctl_code, void* in_buf, DWORD in_size, void* out_buf, DWORD out_size,
                     DWORD* bytes_returned, void* overlapped);
BOOL FlushFileBuffers(HANDLE h);
DWORD GetFileType(HANDLE h);
#define FILE_TYPE_DISK 0x0001u
#define FILE_TYPE_CHAR 0x0002u
#define FILE_TYPE_PIPE 0x0003u
#define FILE_TYPE_UNKNOWN 0x0000u
BOOL CloseHandle(HANDLE h);
BOOL DeleteFileW(const wchar_t* name);
BOOL DeleteFileA(const char* name);
BOOL CreateDirectoryW(const wchar_t* path, void* sec);
BOOL CreateDirectoryA(const char* path, void* sec);
BOOL RemoveDirectoryW(const wchar_t* path);
DWORD GetFileAttributesW(const wchar_t* path);
DWORD GetFileAttributesA(const char* path);
BOOL GetFileAttributesExW(const wchar_t* path, GET_FILEEX_INFO_LEVELS level, WIN32_FILE_ATTRIBUTE_DATA* out);
BOOL GetFileAttributesExA(const char* path, GET_FILEEX_INFO_LEVELS level, WIN32_FILE_ATTRIBUTE_DATA* out);
BOOL SetFileAttributesA(const char* path, DWORD attrs);
BOOL MoveFileExA(const char* from, const char* to, DWORD flags);
BOOL CopyFileA(const char* from, const char* to, BOOL fail_if_exists);
BOOL MoveFileExW(const wchar_t* from, const wchar_t* to, DWORD flags);
DWORD GetFullPathNameA(const char* path, DWORD buf_size, char* buf, char** file_part);
DWORD GetFullPathNameW(const wchar_t* path, DWORD buf_size, wchar_t* buf, wchar_t** file_part);
DWORD GetTempPathA(DWORD buf_size, char* buf);
DWORD GetTempPathW(DWORD buf_size, wchar_t* buf);
// GetTempFileNameA creates the file (like Windows) and returns the unique number used in the name, 0 on failure;
// buf must have room for MAX_PATH characters.
DWORD GetTempFileNameA(const char* dir, const char* prefix, UINT seed, char* buf);
#define INVALID_FILE_ATTRIBUTES ((DWORD)-1)

// ---- window / pointer polling ----------------------------------------------------------------------------------------
// The boot host polls the Win32 input state instead of consuming an event queue. On Linux these answer from the SDL
// platform layer (nxrt::platform), which pumps SDL on the way through; without the graphics shell they report nothing.
struct POINT { LONG x; LONG y; };
struct RECT { LONG left, top, right, bottom; };
SHORT GetAsyncKeyState(int vk);          // 0x8000 while the key is down, bit 0 set on the poll that first sees it
HWND GetForegroundWindow();              // the window handle while that window has the focus, else null (POSIX: the native_hwnd token)
BOOL GetCursorPos(POINT* pt);            // pointer position, already in client coordinates
BOOL ScreenToClient(HWND h, POINT* pt);  // identity: GetCursorPos already answers in client coordinates
BOOL GetClientRect(HWND h, RECT* rc);

// ---- language ids (services/common.cpp maps the host UI language to a Switch language) -------------------------------
using LANGID = WORD;
#define PRIMARYLANGID(l) ((WORD)(l) & 0x3ffu)
#define SUBLANGID(l)     ((WORD)(l) >> 10)
#define MAKELANGID(p, s) ((WORD)((((WORD)(s)) << 10) | ((WORD)(p))))
#define LANG_NEUTRAL      0x00
#define LANG_ENGLISH      0x09
#define LANG_JAPANESE     0x11
#define LANG_FRENCH       0x0c
#define LANG_GERMAN       0x07
#define LANG_ITALIAN      0x10
#define LANG_SPANISH      0x0a
#define LANG_KOREAN       0x12
#define LANG_DUTCH        0x13
#define LANG_PORTUGUESE   0x16
#define LANG_RUSSIAN      0x19
#define LANG_CHINESE      0x04
#define SUBLANG_ENGLISH_US          0x01
#define SUBLANG_ENGLISH_CAN         0x02
#define SUBLANG_ENGLISH_UK          0x09
#define SUBLANG_FRENCH              0x01
#define SUBLANG_FRENCH_CANADIAN     0x0c
#define SUBLANG_SPANISH             0x01
#define SUBLANG_SPANISH_MODERN      0x03
#define SUBLANG_PORTUGUESE          0x01
#define SUBLANG_PORTUGUESE_BRAZILIAN 0x04
#define SUBLANG_CHINESE_TRADITIONAL 0x01
#define SUBLANG_CHINESE_SIMPLIFIED  0x02
#define SUBLANG_CHINESE_HONGKONG    0x03
#define SUBLANG_CHINESE_MACAU       0x05
LANGID GetUserDefaultUILanguage();   // Linux: parsed from LC_ALL/LC_MESSAGES/LANG (e.g. es_ES.UTF-8)
LANGID GetUserDefaultLangID();
LANGID GetSystemDefaultLangID();

// ---- registry (host_device.cpp reads the BIOS strings; Linux keeps an empty key) -------------------------------------
#define HKEY_LOCAL_MACHINE ((HKEY)(ULONG_PTR)((LONG)0x80000002))
#define HKEY_CURRENT_USER  ((HKEY)(ULONG_PTR)((LONG)0x80000001))
#define RRF_RT_REG_SZ      0x00000002u
#define RRF_RT_REG_DWORD   0x00000010u
LONG RegGetValueA(HKEY key, const char* subkey, const char* value, DWORD flags, DWORD* type, void* data, DWORD* size);
LONG RegGetValueW(HKEY key, const wchar_t* subkey, const wchar_t* value, DWORD flags, DWORD* type, void* data, DWORD* size);

// ---- environment / ini (config loader paths) -------------------------------------------------------------------------
DWORD GetEnvironmentVariableA(const char* name, char* buf, DWORD size);
DWORD GetEnvironmentVariableW(const wchar_t* name, wchar_t* buf, DWORD size);
// Setting an empty/nil value removes the variable, like Windows. Children inherit the result (fork inherits environ).
BOOL SetEnvironmentVariableA(const char* name, const char* value);
BOOL SetEnvironmentVariableW(const wchar_t* name, const wchar_t* value);
inline BOOL SetEnvironmentVariable(const wchar_t* name, const wchar_t* value) { return SetEnvironmentVariableW(name, value); }
DWORD GetPrivateProfileStringA(const char* section, const char* key, const char* def, char* buf, DWORD size, const char* path);
UINT GetGuiResources(HANDLE proc, DWORD flags);
#define GR_GDIOBJECTS   0u
#define GR_USEROBJECTS  1u

// ---- PSAPI / toolhelp (diag/gauge.cpp, diag/memguard.cpp) -------------------------------------------------------------
struct PROCESS_MEMORY_COUNTERS {
    DWORD cb;
    DWORD PageFaultCount;
    SIZE_T PeakWorkingSetSize;
    SIZE_T WorkingSetSize;
    SIZE_T QuotaPeakPagedPoolUsage;
    SIZE_T QuotaPagedPoolUsage;
    SIZE_T QuotaPeakNonPagedPoolUsage;
    SIZE_T QuotaNonPagedPoolUsage;
    SIZE_T PagefileUsage;
    SIZE_T PeakPagefileUsage;
};
struct PROCESS_MEMORY_COUNTERS_EX {
    DWORD cb;
    DWORD PageFaultCount;
    SIZE_T PeakWorkingSetSize;
    SIZE_T WorkingSetSize;
    SIZE_T QuotaPeakPagedPoolUsage;
    SIZE_T QuotaPagedPoolUsage;
    SIZE_T QuotaPeakNonPagedPoolUsage;
    SIZE_T QuotaNonPagedPoolUsage;
    SIZE_T PagefileUsage;
    SIZE_T PeakPagefileUsage;
    SIZE_T PrivateUsage;
};
BOOL GetProcessMemoryInfo(HANDLE proc, PROCESS_MEMORY_COUNTERS* counters, DWORD size);   // from /proc/self (smaps_rollup)
BOOL GetProcessHandleCount(HANDLE proc, DWORD* count);                                  // /proc/self/fd entries
HANDLE CreateToolhelp32Snapshot(DWORD flags, DWORD pid);
#define TH32CS_SNAPTHREAD 0x00000004u
struct THREADENTRY32 {
    DWORD dwSize;
    DWORD cntUsage;
    DWORD th32ThreadID;
    DWORD th32OwnerProcessID;
    LONG tpBasePri;
    LONG tpDeltaPri;
    DWORD dwFlags;
};
BOOL Thread32First(HANDLE snap, THREADENTRY32* entry);
BOOL Thread32Next(HANDLE snap, THREADENTRY32* entry);

// ---- processor topology (kernel/sched.cpp) ----------------------------------------------------------------------------
// RelationProcessorCore entries: one per physical core, GroupMask[0].Mask the hyperthread set, EfficiencyClass high
// for performance cores (Linux: scaled by /sys cpufreq max frequency so a hybrid CPU orders the same way).
enum LOGICAL_PROCESSOR_RELATIONSHIP {
    RelationProcessorCore,
    RelationNumaNode,
    RelationCache,
    RelationProcessorPackage,
    RelationGroup,
    RelationAll = 0xffff
};
struct CACHE_RELATIONSHIP {
    BYTE Level;
    BYTE IsRestricted;
    BYTE Reserved[14];
    DWORD LineSize;
    DWORD CacheSize;
    GROUP_AFFINITY GroupMask;
};
struct NUMA_NODE_RELATIONSHIP {
    DWORD NodeNumber;
    BYTE Reserved[4];
    GROUP_AFFINITY GroupMask;
};
struct PROCESSOR_GROUP_INFO {
    WORD MaximumProcessorCount;
    WORD ActiveProcessorCount;
    BYTE Reserved[32];
    KAFFINITY GroupMask;
};
struct GROUP_RELATIONSHIP {
    BYTE MaximumGroupCount;
    BYTE ActiveGroupCount;
    BYTE Reserved[2];
    PROCESSOR_GROUP_INFO GroupInfo[8];
};
// Windows' PROCESSOR_RELATIONSHIP: the core's hyperthread masks as an array of GROUP_AFFINITY plus the trailing
// EfficiencyClass field (Windows 10 1703+); the codebase reads Processor.GroupCount/GroupMask[0].Group/.Mask/EfficiencyClass.
struct SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX {
    LOGICAL_PROCESSOR_RELATIONSHIP Relationship;
    DWORD Size;
    union {
        // Windows 10 1703+ PROCESSOR_RELATIONSHIP: GroupCount, then EfficiencyClass (higher for the performance
        // cores of a hybrid CPU), then one GROUP_AFFINITY per group; the codebase reads GroupCount /
        // GroupMask[0].Group/.Mask / EfficiencyClass, so mirror those offsets exactly.
        struct {
            BYTE GroupCount;
            BYTE EfficiencyClass;
            BYTE Reserved[6];
            GROUP_AFFINITY GroupMask[];
        } Processor;
        CACHE_RELATIONSHIP Cache;
        NUMA_NODE_RELATIONSHIP NumaNode;
        GROUP_RELATIONSHIP Group;
    };
};
using PSYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX = SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX*;
BOOL GetLogicalProcessorInformationEx(LOGICAL_PROCESSOR_RELATIONSHIP relationship, PSYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX buf, DWORD* len);

#define ALL_PROCESSOR_GROUPS 0xFFFF
WORD GetActiveProcessorCount(WORD group);   // group 0 / ALL_PROCESSOR_GROUPS: the affinity-mask CPU count

// ---- fibers (core/fiber_hle.cpp on Linux: ucontext-based) --------------------------------------------------------------
using PFIBER_START_ROUTINE = void (*)(void*);
HANDLE ConvertThreadToFiber(void* param);
HANDLE ConvertThreadToFiberEx(void* param, DWORD flags);
HANDLE CreateFiber(SIZE_T stack, PFIBER_START_ROUTINE fn, void* arg);
HANDLE CreateFiberEx(SIZE_T stack_commit, SIZE_T stack_reserve, DWORD flags, PFIBER_START_ROUTINE fn, void* arg);
void SwitchToFiber(HANDLE fiber);
void DeleteFiber(HANDLE fiber);
HANDLE GetCurrentFiber();
HANDLE GetFiberData();
#define FIBER_FLAG_FLOAT_SWITCH 0x1u

// ---- waitable timer access rights -------------------------------------------------------------------------------------
#define TIMER_ALL_ACCESS 0x001F0003u

// ---- misc ------------------------------------------------------------------------------------------------------------
DWORD GetLastError();
void SetLastError(DWORD e);
DWORD FormatMessageA(DWORD flags, void* src, DWORD id, DWORD lang, char* buf, DWORD size, void* args);
#define FORMAT_MESSAGE_FROM_SYSTEM 0x00001000u
int MultiByteToWideChar(UINT cp, DWORD flags, const char* mb, int mb_len, wchar_t* wc, int wc_len);
int WideCharToMultiByte(UINT cp, DWORD flags, const wchar_t* wc, int wc_len, char* mb, int mb_len, const char* def, BOOL* used_def);
#define CP_UTF8 65001u
#define CP_ACP 0u
#define MB_ERR_INVALID_CHARS 0x00000008u
#define WC_ERR_INVALID_CHARS 0x00000080u
#define CP_THREAD_ACP 3u

// CRT spellings the codebase uses (kernel/sched.cpp parses hex config values with _strtoui64).
inline unsigned long long _strtoui64(const char* s, char** end, int base) { return std::strtoull(s, end, base); }
inline long long _strtoi64(const char* s, char** end, int base) { return std::strtoll(s, end, base); }
inline int _wcsicmp(const wchar_t* a, const wchar_t* b) { return ::wcscasecmp(a, b); }
inline int _wcsnicmp(const wchar_t* a, const wchar_t* b, size_t n) { return ::wcsncasecmp(a, b, n); }
inline wchar_t* _wcslwr(wchar_t* s) { for (wchar_t* p = s; *p; ++p) *p = static_cast<wchar_t>(::towlower(*p)); return s; }
FILE* _wfsimple_open(const wchar_t* path, const wchar_t* mode);   // implemented in win_compat.cpp (UTF-8 conversion)
// _wfopen: the caller converts the path with WideCharToMultiByte(CP_UTF8) first; fopen takes UTF-8 on Linux.
inline FILE* _wfopen(const wchar_t* path, const wchar_t* mode) { return _wfsimple_open(path, mode); }

// Cross-thread stack sampling is not available natively; diag code guards with this.
#define NXRT_NO_THREAD_SAMPLING 1

// Interlocked shims
inline LONG InterlockedIncrement(LONG* p) { return (LONG)__sync_add_and_fetch((int*)p, 1); }
inline LONG InterlockedDecrement(LONG* p) { return (LONG)__sync_sub_and_fetch((int*)p, 1); }
inline LONG64 InterlockedIncrement64(LONG64* p) { return __sync_add_and_fetch(p, 1); }
inline LONG64 InterlockedDecrement64(LONG64* p) { return __sync_sub_and_fetch(p, 1); }
inline LONG InterlockedExchangeAdd(LONG* p, LONG v) { return (LONG)__sync_fetch_and_add((int*)p, v); }
inline LONG InterlockedCompareExchange(LONG* p, LONG exch, LONG cmp) { return (LONG)__sync_val_compare_and_swap((int*)p, cmp, exch); }
inline void* InterlockedExchangePointer(void** p, void* v) { return __sync_lock_test_and_set(p, v); }
inline void* InterlockedCompareExchangePointer(void** p, void* exch, void* cmp) { return __sync_val_compare_and_swap(p, cmp, exch); }

inline void CopyMemory(void* d, const void* s, SIZE_T n) { __builtin_memcpy(d, s, n); }
inline void MoveMemory(void* d, const void* s, SIZE_T n) { __builtin_memmove(d, s, n); }
inline void ZeroMemory(void* d, SIZE_T n) { __builtin_memset(d, 0, n); }
inline int lstrlenA(const char* s) { int n = 0; while (s[n]) ++n; return n; }
inline int lstrlenW(const wchar_t* s) { int n = 0; while (s[n]) ++n; return n; }

// ---- C++ demangling stand-in (diag/symbols.cpp calls the dbghelp helper) ---------------------------------------------
DWORD UnDecorateSymbolName(const char* name, char* out, DWORD max_len, DWORD flags);
#define UNDNAME_COMPLETE 0x0000u
#define UNDNAME_NONE 0x0004u
#define UNDNAME_NO_ACCESS_SPECIFIERS 0x0080u
#define UNDNAME_NO_ALLOCATION_LANGUAGE 0x0010u
#define UNDNAME_NO_MEMBER_TYPE 0x0200u
#define UNDNAME_NO_ARGUMENTS 0x0008u
#define UNDNAME_NO_MS_KEYWORDS 0x0002u
#define UNDNAME_NO_FUNCTION_RETURNS 0x0004u
#define UNDNAME_NAME_ONLY 0x1000u

// ---- structured-exception emulation (MSVC __try/__except does not exist on GCC/Clang) --------------------------------
// Faults routed through the shim's signal layer can be caught with these macros. A fault that no VEH handler claims
// siglongjmps to the innermost active NX_TRY frame on this thread; the NX_CATCH branch can read the recorded fault
// through nxrt_rec_. Limitations (documented for reviewers): sigsetjmp-based: C++ destructors do NOT run when the
// handler fires, so the try body must live in a function with no live objects that need destruction across the fault
// (the original SEH sites only read the exception record and return error codes).
#include <csetjmp>
// Marks a frame that nxrt_seh_push linked and nxrt_seh_pop has not unlinked yet. The signal layer checks it before
// siglongjmp: a frame whose magic is gone is storage the owning function already returned from, and jumping there
// restores a garbage rip/rsp (see the scope guard below).
#define NX_TRY_FRAME_MAGIC 0x4e585452595f5f31ull   /* "NXTRY__1" */
struct NX_TRY_FRAME {
    sigjmp_buf buf;
    EXCEPTION_RECORD record;
    NX_CONTEXT64 ctx;
    EXCEPTION_POINTERS pointers;   // wired to record/ctx by the signal layer before the jump
    NX_TRY_FRAME* prev;
    volatile unsigned long long magic;   // NX_TRY_FRAME_MAGIC while linked
};
NX_TRY_FRAME* nxrt_seh_push(NX_TRY_FRAME* storage);   // links storage into this thread's try stack, returns storage
void nxrt_seh_pop(NX_TRY_FRAME* frame);               // unlinks
unsigned nxrt_seh_depth();                            // frames currently linked on this thread (tests, diagnostics)

// Unlinks the frame on every exit path. NX_END_TRY pops it explicitly -- a catch body must run with the frame already
// unlinked, as it always has -- and this guard covers the paths that never reach NX_END_TRY: a `return` inside the try
// body or inside the handler. Without it the returned function's stack slot stayed linked as this thread's innermost
// frame, so the next fault longjmp'd into reused storage: XB3's post-prologue transition died inside __longjmp with a
// bogus rip/rsp instead of recovering in the handler.
struct NX_TRY_SCOPE {
    NX_TRY_FRAME* frame;
    explicit NX_TRY_SCOPE(NX_TRY_FRAME* f) noexcept : frame(f) {}
    NX_TRY_SCOPE(const NX_TRY_SCOPE&) = delete;
    NX_TRY_SCOPE& operator=(const NX_TRY_SCOPE&) = delete;
    ~NX_TRY_SCOPE() { pop(); }
    void pop() noexcept {
        if (frame) {
            ::nxrt_seh_pop(frame);
            frame = nullptr;
        }
    }
};

#define NX_TRY                                                        \
    do {                                                              \
        NX_TRY_FRAME nxrt_frame__;                                    \
        NX_TRY_FRAME* nxrt_frame_ = ::nxrt_seh_push(&nxrt_frame__);   \
        NX_TRY_SCOPE nxrt_scope__(nxrt_frame_);                       \
        if (sigsetjmp(nxrt_frame_->buf, 1) == 0) {
#define NX_CATCH                                                      \
        } else {                                                      \
            EXCEPTION_RECORD* nxrt_rec_ = &nxrt_frame_->record;       \
            EXCEPTION_POINTERS* nxrt_ep_ = &nxrt_frame_->pointers;
#define NX_END_TRY                                                    \
        }                                                             \
        nxrt_scope__.pop();                                           \
    } while (0)

// Shorthands for the two SEH filter shapes the codebase uses:
//   NX_SEH_CATCH(handler-expr)          == __except (EXCEPTION_EXECUTE_HANDLER) { ... }
//   NX_SEH_CATCH_IS(code, handler-expr) == __except (GetExceptionCode() == (code) ? EXECUTE : CONTINUE_SEARCH) { ... }
#define NX_SEH_CATCH(HANDLER)         NX_CATCH { HANDLER; } NX_END_TRY
#define NX_SEH_CATCH_IS(CODE, H)      NX_CATCH { if (nxrt_rec_->ExceptionCode != (CODE)) ::nxrt_seh_continue_search(); H; } NX_END_TRY

// Re-offers the fault being handled in an NX_CATCH body to the outer chain (the CONTINUE_SEARCH branch of a
// Windows filter): unlinks this frame and dispatches the same record to the VEH list, outer try frames, filter.
void nxrt_seh_continue_search();

// RaiseException: dispatches the synthetic exception through the same VEH -> NX_TRY -> filter chain as a real fault.
void RaiseException(DWORD code, DWORD flags, DWORD n_args, const ULONG_PTR* args);

#endif  // !_WIN32
