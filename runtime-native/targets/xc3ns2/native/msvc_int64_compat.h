// SPDX-License-Identifier: GPL-3.0-or-later
// MSVC/clang-cl source-compatibility shim for the unchanged upstream v0.3.6 xc2_boot.cpp on a
// Linux target. On MSVC int64_t is `long long`; on Linux x86-64 it is `long`. The boot source
// calls the parenthesised (std::max)(1LL, int64_t) in one place, which is well-formed under
// MSVC but has conflicting deduced types under libstdc++. These two non-template overloads
// reproduce the MSVC resolution for this translation unit only; they are not part of any public
// header. Nothing else is changed, and the Windows build never sees this file.
#pragma once

#include <algorithm>
#include <cstdint>

namespace std {
inline long long max(long long a, long b) { return a > b ? a : b; }
inline long long max(long a, long long b) { return a > b ? a : b; }
}  // namespace std
