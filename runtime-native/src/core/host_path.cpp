// SPDX-License-Identifier: GPL-3.0-or-later
#include "nxrt/host_path.h"

#ifdef _WIN32
#include <windows.h>
#else
#include <cstdlib>
#endif

#include <cstring>
#include <utility>

namespace nxrt::host {
namespace {

#ifdef _WIN32
std::wstring to_wide(const std::string& s, UINT cp, DWORD flags) {
    if (s.empty()) return {};
    const int n = MultiByteToWideChar(cp, flags, s.data(), static_cast<int>(s.size()), nullptr, 0);
    if (n <= 0) return {};
    std::wstring w(static_cast<size_t>(n), L'\0');
    MultiByteToWideChar(cp, flags, s.data(), static_cast<int>(s.size()), w.data(), n);
    return w;
}

std::string from_wide(const std::wstring& w) {
    if (w.empty()) return {};
    const int n = WideCharToMultiByte(CP_UTF8, 0, w.data(), static_cast<int>(w.size()), nullptr, 0, nullptr, nullptr);
    if (n <= 0) return {};
    std::string s(static_cast<size_t>(n), '\0');
    WideCharToMultiByte(CP_UTF8, 0, w.data(), static_cast<int>(w.size()), s.data(), n, nullptr, nullptr);
    return s;
}
#endif

}  // namespace

std::filesystem::path path_from_utf8(const std::string& path) {
#ifdef _WIN32
    std::wstring w = to_wide(path, CP_UTF8, MB_ERR_INVALID_CHARS);
    if (w.empty() && !path.empty()) w = to_wide(path, CP_ACP, 0);
    return std::filesystem::path(std::move(w));
#else
    return std::filesystem::path(path);
#endif
}

std::string path_to_utf8(const std::filesystem::path& path) {
#ifdef _WIN32
    const std::wstring w = path.native();
    return from_wide(w);
#else
    return path.string();
#endif
}

std::FILE* fopen_utf8(const std::string& path, const char* mode) {
#ifdef _WIN32
    const std::wstring wpath = path_from_utf8(path).native();
    const std::wstring wmode = to_wide(std::string(mode ? mode : ""), CP_UTF8, 0);
    return _wfopen(wpath.c_str(), wmode.c_str());
#else
    return std::fopen(path.c_str(), mode);
#endif
}

int remove_utf8(const std::string& path) {
#ifdef _WIN32
    const std::wstring wpath = path_from_utf8(path).native();
    return _wremove(wpath.c_str());
#else
    return std::remove(path.c_str());
#endif
}

int rename_utf8(const std::string& from, const std::string& to) {
#ifdef _WIN32
    const std::wstring wfrom = path_from_utf8(from).native();
    const std::wstring wto = path_from_utf8(to).native();
    return _wrename(wfrom.c_str(), wto.c_str());
#else
    return std::rename(from.c_str(), to.c_str());
#endif
}

bool getenv_utf8(const char* name, std::string* value) {
    if (!name) return false;
#ifdef _WIN32
    const std::wstring wname = to_wide(std::string(name), CP_UTF8, 0);
    if (wname.empty()) return false;
    const wchar_t* v = _wgetenv(wname.c_str());
    if (!v) return false;
    if (value) *value = from_wide(std::wstring(v));
    return true;
#else
    const char* v = std::getenv(name);
    if (!v) return false;
    if (value) *value = v;
    return true;
#endif
}

std::string module_path_utf8(void* module) {
#ifdef _WIN32
    HMODULE h = reinterpret_cast<HMODULE>(module);
    std::wstring buf(MAX_PATH, L'\0');
    for (;;) {
        const DWORD n = GetModuleFileNameW(h, buf.data(), static_cast<DWORD>(buf.size()));
        if (n == 0) return {};
        if (n < buf.size()) {
            buf.resize(n);
            return from_wide(buf);
        }
        if (buf.size() >= 32768) {
            buf.resize(n);
            return from_wide(buf);
        }
        buf.resize(buf.size() * 2);
    }
#else
    (void)module;
    return {};
#endif
}

std::string executable_path_utf8() { return module_path_utf8(nullptr); }

std::string executable_dir_utf8() {
    const std::string path = executable_path_utf8();
    if (path.empty()) return {};
    return path_to_utf8(path_from_utf8(path).parent_path());
}

}  // namespace nxrt::host
