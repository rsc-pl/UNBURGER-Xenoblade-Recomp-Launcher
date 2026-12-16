// SPDX-License-Identifier: GPL-3.0-or-later
// Host path conversion and lookup helpers. Windows uses UTF-16 file APIs; elsewhere UTF-8 strings pass through.
#pragma once

#include <cstdio>
#include <filesystem>
#include <string>

namespace nxrt::host {

std::filesystem::path path_from_utf8(const std::string& path);
std::string path_to_utf8(const std::filesystem::path& path);
std::FILE* fopen_utf8(const std::string& path, const char* mode);
int remove_utf8(const std::string& path);
int rename_utf8(const std::string& from, const std::string& to);
bool getenv_utf8(const char* name, std::string* value);
std::string module_path_utf8(void* module);
std::string executable_path_utf8();
std::string executable_dir_utf8();

}  // namespace nxrt::host
