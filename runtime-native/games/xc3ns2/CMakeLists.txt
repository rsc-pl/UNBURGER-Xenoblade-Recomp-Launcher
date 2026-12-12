# SPDX-License-Identifier: GPL-3.0-or-later
# The Xenoblade 3 (Switch 2 Edition) game module (xc3ns2_game.h).
#   nxrt_game_xc3ns2_data   identity, file names (pure data; the launcher links it)
#   nxrt_game_xc3ns2_core   + title facts from main.npdm; the play table when nxrt_gfx is present
#   nxrt_game_xc3ns2        interface alias of the core module (the gfx tests link it)
# The boot body and game data are not here.
set(_g "${CMAKE_CURRENT_SOURCE_DIR}")
set(_rt "${PROJECT_SOURCE_DIR}")

add_library(nxrt_game_xc3ns2_data STATIC "${_g}/xc3ns2_data.cpp")
target_include_directories(nxrt_game_xc3ns2_data PUBLIC "${_rt}/include" "${_rt}/games" "${_g}")
target_compile_features(nxrt_game_xc3ns2_data PUBLIC cxx_std_20)

add_library(nxrt_game_xc3ns2_core STATIC "${_g}/xc3ns2_core.cpp")
# The play-mode table (game::Info::play_defaults) is declared in src/gfx/play/play_types.h. Only the
# header is needed here: the struct is data, and the shared play library supplies its readers.
target_include_directories(nxrt_game_xc3ns2_core PRIVATE "${_rt}/src/gfx")
target_link_libraries(nxrt_game_xc3ns2_core PUBLIC nxrt_game_xc3ns2_data nxrt)

# The scene management (xc3ns2_game.cpp) needs play mode's readers and the NVN viewport publish, so it
# is part of the module only when the graphics library exists. The core-only configuration (the
# launcher's nxrt_tests) then compiles no graphics symbol at all.
if(TARGET nxrt_gfx)
    target_sources(nxrt_game_xc3ns2_core PRIVATE "${_g}/xc3ns2_game.cpp")
    target_include_directories(nxrt_game_xc3ns2_core PRIVATE "${_rt}/src/gfx/play")
    target_compile_definitions(nxrt_game_xc3ns2_core PRIVATE NXRT_XC3_GAME_PLAY=1)
    add_library(nxrt_game_xc3ns2 INTERFACE)
    target_link_libraries(nxrt_game_xc3ns2 INTERFACE nxrt_game_xc3ns2_core)
endif()
