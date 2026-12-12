// SPDX-License-Identifier: GPL-3.0-or-later
// Native boot glue: the two Win32 environment-block calls xc2_boot.cpp uses to log the NXRT_*
// launch switches. The POSIX win_compat shim intentionally does not model GetEnvironmentStringsA,
// so this file supplies a real implementation over `environ` (not a stub: the boot log's
// "launch switches" line is read from it). New file, not an edit of the upstream boot.
#include "nxrt/win_compat.h"

#include <cstdlib>
#include <cstring>

using LPCH = char*;   // matches the boot shim's GetEnvironmentStringsA declaration

extern char** environ;

extern "C" LPCH GetEnvironmentStringsA() {
    size_t n = 0;
    if (environ)
        for (char** e = environ; *e; ++e) n += std::strlen(*e) + 1;
    char* block = static_cast<char*>(std::malloc(n + 1));
    if (!block) return nullptr;
    char* p = block;
    if (environ) {
        for (char** e = environ; *e; ++e) {
            const size_t len = std::strlen(*e) + 1;
            std::memcpy(p, *e, len);
            p += len;
        }
    }
    *p = '\0';
    return block;
}

extern "C" BOOL FreeEnvironmentStringsA(LPCH block) {
    std::free(block);
    return 1;
}
