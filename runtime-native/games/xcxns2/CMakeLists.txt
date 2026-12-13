# SPDX-License-Identifier: GPL-3.0-or-later
# The Xenoblade X Definitive Edition (Switch 2 Edition) game module.
#   nxrt_game_xcxns2_data   identity, file names and the title's defaults table (pure data; the
#                           launcher can link it alone)
#   nxrt_game_xcxns2_core   the same identity plus the retail launch profile, the host movie
#                           decoder flag, the character appearance runtime and the factory
#                           keyboard/mouse scheme (links nxrt)
#   nxrt_game_xcxns2        the complete module, for a consumer that wants the core as a whole
# The native boot body, entry points and lift sites live in targets/xcxns2/native/; this module
# stays free of lifted symbols so the shared runtime can build without a game dump.
set(_g "${CMAKE_CURRENT_SOURCE_DIR}")
set(_rt "${PROJECT_SOURCE_DIR}")

add_library(nxrt_game_xcxns2_data STATIC "${_g}/xcxns2_data.cpp")
target_include_directories(nxrt_game_xcxns2_data PUBLIC "${_rt}/include" "${_rt}/games" "${_g}")
target_compile_features(nxrt_game_xcxns2_data PUBLIC cxx_std_20)

add_library(nxrt_game_xcxns2_core STATIC "${_g}/xcxns2_core.cpp" "${_g}/xcxns2_character.cpp"
                                        "${_g}/xcxns2_character_data.cpp" "${_g}/xcxns2_character_overlay.cpp")
# The play-mode table (game::Info::play_defaults) is declared in src/gfx/play/play_types.h. Only
# the header is needed here: the struct is data, and the shared play library supplies its readers.
target_include_directories(nxrt_game_xcxns2_core PRIVATE "${_rt}/src/gfx")
# The effective text table can be stored as an xbc1 zstd member of sts.ard. The graphics build
# links the runtime's pinned zstd; a core-only build keeps the loose-file and raw-member paths and
# reports a zstd member as unreadable instead of guessing.
if(TARGET nxrt_zstd)
    target_link_libraries(nxrt_game_xcxns2_core PRIVATE nxrt_zstd)
    target_compile_definitions(nxrt_game_xcxns2_core PRIVATE NXRT_XCX_HAVE_ZSTD=1)
endif()
target_link_libraries(nxrt_game_xcxns2_core PUBLIC nxrt_game_xcxns2_data nxrt)

# The complete module for the graphics test executable and any host that wants the identity,
# launch profile and play defaults together. There is no separate game-play translation unit, so
# the interface target never depends on nxrt_gfx.
add_library(nxrt_game_xcxns2 INTERFACE)
target_link_libraries(nxrt_game_xcxns2 INTERFACE nxrt_game_xcxns2_core)
