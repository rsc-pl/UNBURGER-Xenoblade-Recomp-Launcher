# SPDX-License-Identifier: GPL-3.0-or-later
# The Xenoblade 1 Definitive Edition (Switch 2 Edition) game module.
#   nxrt_game_xc1de_data   identity and file names (pure data; the launcher links it)
#   nxrt_game_xc1de_core   the same identity plus the retail launch profile and the factory
#                          keyboard/mouse scheme (links nxrt)
# The native boot body, entry points and lift sites live in targets/xc1de/native/; this module
# stays free of lifted symbols so the shared runtime can build without a game dump.
set(_g "${CMAKE_CURRENT_SOURCE_DIR}")
set(_rt "${PROJECT_SOURCE_DIR}")

add_library(nxrt_game_xc1de_data STATIC "${_g}/xc1de_data.cpp")
target_include_directories(nxrt_game_xc1de_data PUBLIC "${_rt}/include" "${_rt}/games" "${_g}")
target_compile_features(nxrt_game_xc1de_data PUBLIC cxx_std_20)

add_library(nxrt_game_xc1de_core STATIC "${_g}/xc1de_core.cpp")
# The play-mode table (game::Info::play_defaults) is declared in src/gfx/play/play_types.h. Only
# the header is needed here: the struct is data, and the shared play library supplies its readers.
target_include_directories(nxrt_game_xc1de_core PRIVATE "${_rt}/src/gfx")
target_link_libraries(nxrt_game_xc1de_core PUBLIC nxrt_game_xc1de_data nxrt)
