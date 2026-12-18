# SPDX-License-Identifier: GPL-3.0-or-later
# nxrt: game-independent runtime skeleton (OS/HLE layer) for the Metroid Prime Remastered static recompilation.
# Build: scripts\build.ps1   (clang-cl + Ninja, Release)   Test: ctest --test-dir build\release
cmake_minimum_required(VERSION 3.25)
# Static MSVC runtime (/MT): players need no Visual C++ Redistributable. Set before project() so every target below, third-party code
# included, uses it; the libraries this one links must agree (a mismatch is a link error).
if(NOT DEFINED CMAKE_MSVC_RUNTIME_LIBRARY)
    set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")
endif()
project(nxrt C CXX)

# Windows builds record source paths in strings that reach the binary: __FILE__ in the audio renderer's
# diagnostic messages and the debug/diagnostic file table. Map source and build directories to
# neutral prefixes on Windows.
if(WIN32)
    if(CMAKE_CXX_COMPILER_ID MATCHES "Clang")
        add_compile_options(
            "-fmacro-prefix-map=${CMAKE_SOURCE_DIR}=/build/source"
            "-fmacro-prefix-map=${CMAKE_BINARY_DIR}=/build/out")
    elseif(MSVC)
        add_compile_options(
            "/pathmap:${CMAKE_SOURCE_DIR}=/build/source"
            "/pathmap:${CMAKE_BINARY_DIR}=/build/out")
    endif()
endif()

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
set(CMAKE_C_STANDARD 11)

if(NOT WIN32 AND NOT UNIX)
    message(FATAL_ERROR "nxrt targets native Windows x64 and Linux x64 only")
endif()

option(NXRT_BUILD_TESTS "Build the nxrt_tests executable and register its CTest entries" ON)

# The generated-code ABI header (Ctx, call_indirect, ...) lives in the recompiler (recomp/include/nxrecomp/).
# runtime-native vendors only that header-only ABI contract (9 headers, no recompiler/toolchain); it looks in the
# local recomp/include, then next to the checkout (../recomp) or, for a git worktree, two levels up (../../recomp).
set(NXRT_RECOMP_INCLUDE "${CMAKE_CURRENT_SOURCE_DIR}/recomp/include" CACHE PATH "Directory that holds nxrecomp/")
if(NOT EXISTS "${NXRT_RECOMP_INCLUDE}/nxrecomp/ctx.h" AND EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/../recomp/include/nxrecomp/ctx.h")
    get_filename_component(_nxrt_ri "${CMAKE_CURRENT_SOURCE_DIR}/../recomp/include" ABSOLUTE)
    set(NXRT_RECOMP_INCLUDE "${_nxrt_ri}" CACHE PATH "Directory that holds nxrecomp/" FORCE)
elseif(NOT EXISTS "${NXRT_RECOMP_INCLUDE}/nxrecomp/ctx.h" AND EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/../../recomp/include/nxrecomp/ctx.h")
    get_filename_component(_nxrt_ri "${CMAKE_CURRENT_SOURCE_DIR}/../../recomp/include" ABSOLUTE)
    set(NXRT_RECOMP_INCLUDE "${_nxrt_ri}" CACHE PATH "Directory that holds nxrecomp/" FORCE)
endif()

if(MSVC AND CMAKE_CXX_COMPILER_ID MATCHES "Clang")
    add_compile_options(/W3 -Wno-unused-parameter -Wno-missing-field-initializers -Wno-cast-function-type-mismatch
                        -Wno-cast-function-type-strict -Wno-language-extension-token)
elseif(CMAKE_CXX_COMPILER_ID MATCHES "GNU|Clang" AND NOT MSVC)
    # native Linux toolchain: keep the noise like the clang-cl build's; #pragma comment(lib) and the Windows headers
    # reaching the compat shim produce otherwise noisy pragmas and attributes.
    add_compile_options(-Wall -Wno-unknown-pragmas -Wno-attributes -Wno-unused-parameter -Wno-missing-field-initializers)
endif()
add_compile_definitions(NOMINMAX WIN32_LEAN_AND_MEAN _CRT_SECURE_NO_WARNINGS _WIN32_WINNT=0x0A00)

# The graphics shell needs the pinned FetchContent sources (SDL3/Vulkan-Headers/volk/VMA/ImGui/zstd) and tools/tiling.
# Without NXRT_BUILD_GFX the runtime library and the kernel/memory/loader/sync tests build without it, so
# NXRT_WITH_GFX is not defined and the shim keeps its no-op fallbacks.
option(NXRT_BUILD_GFX "Build the graphics shell (SDL3 + Vulkan + NVN front end, src/gfx, cmake/gfx.cmake)" OFF)
# Game modules (games/<id>/): the title-specific code a game exe links. The test executables register one of them, so
# the tests of the base run against that game's tables (title facts, sites, probes, hooks) as the game exe does.
# This Linux runtime tree ships all four title adapters (xc1de, xc2ns2, xc3ns2, xcxns2);
# the default build still leaves NXRT_BUILD_GAMES off so a bare runtime build stays game-independent.
# Pass -DNXRT_BUILD_GAMES=ON [-DNXRT_GAMES=xc2ns2;xc3ns2;xc1de;xcxns2] to build a module, and
# -DNXRT_TEST_GAME=<id> to run the tests with it.
option(NXRT_BUILD_GAMES "Build the game modules in games/" OFF)
set(NXRT_GAMES "xc2ns2;xc3ns2;xc1de;xcxns2" CACHE STRING "ids of the game modules to build (games/<id>/), a list")
set(NXRT_TEST_GAME "" CACHE STRING "id of the game module the test executables register (empty: none)")
if(NOT NXRT_BUILD_GAMES OR NOT NXRT_TEST_GAME IN_LIST NXRT_GAMES)
    set(NXRT_TEST_GAME "")      # the test game must be one of the modules built
endif()

file(GLOB_RECURSE NXRT_SOURCES CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/src/*.cpp")
list(FILTER NXRT_SOURCES EXCLUDE REGEX "/src/gfx/")   # the graphics shell is its own library (cmake/gfx.cmake)
# DllMain for the per-title Windows runtime DLL: added explicitly to those WIN32 targets only, never to
# the shared library, so the Linux build and a core-only Windows build do not compile it.
list(FILTER NXRT_SOURCES EXCLUDE REGEX "/src/core/windows_dll_entry\\.cpp$")
add_library(nxrt STATIC ${NXRT_SOURCES})
target_include_directories(nxrt PUBLIC include)
if(EXISTS "${NXRT_RECOMP_INCLUDE}")
    target_include_directories(nxrt PUBLIC "${NXRT_RECOMP_INCLUDE}")
endif()
if(WIN32)
    set(NXRT_WIN32_LIBS
        psapi advapi32 shell32 user32 ole32 oleaut32 dbghelp bcrypt shlwapi
        mfplat mfreadwrite mfuuid windowscodecs uuid hid setupapi winmm avrt crypt32 wintrust dxgi)
    if(MINGW)
        list(APPEND NXRT_WIN32_LIBS xaudio2_9)
    else()
        list(APPEND NXRT_WIN32_LIBS xaudio2)
    endif()
    target_link_libraries(nxrt PUBLIC ${NXRT_WIN32_LIBS})
    # opus (BSD-3-Clause) for the hwopus decoder (src/services/misc.cpp). misc.cpp enables the
    # decoder from __has_include(<opus/opus.h>), so the header and the library must both be
    # present; NXRT_HAVE_LIBOPUS records the configure decision and matches that test. NXRT_OPUS_ROOT
    # names a static x64 install (include/opus, lib/opus.lib) from vcpkg or a source build; without
    # one the service returns silence. The defaults are the x64-windows-static tree of a vcpkg
    # checkout and of $VCPKG_ROOT.
    set(NXRT_OPUS_ROOT "" CACHE PATH
        "static x64 install with opus (include/opus, lib/opus.lib); empty: try the vcpkg defaults")
    set(_nxrt_opus_roots "${NXRT_OPUS_ROOT}" "C:/vcpkg/installed/x64-windows-static")
    if(DEFINED ENV{VCPKG_ROOT})
        list(APPEND _nxrt_opus_roots "$ENV{VCPKG_ROOT}/installed/x64-windows-static")
    endif()
    list(TRANSFORM _nxrt_opus_roots APPEND "/include" OUTPUT_VARIABLE _nxrt_opus_inc)
    list(TRANSFORM _nxrt_opus_roots APPEND "/lib" OUTPUT_VARIABLE _nxrt_opus_lib)
    find_path(NXRT_OPUS_INCLUDE opus/opus.h PATHS ${_nxrt_opus_inc} NO_DEFAULT_PATH)
    find_library(NXRT_OPUS_LIB NAMES opus PATHS ${_nxrt_opus_lib} NO_DEFAULT_PATH)
    if(NXRT_OPUS_INCLUDE AND NXRT_OPUS_LIB)
        message(STATUS "nxrt: opus ${NXRT_OPUS_LIB} (hwopus decoder)")
        target_include_directories(nxrt SYSTEM PRIVATE "${NXRT_OPUS_INCLUDE}")
        target_link_libraries(nxrt PUBLIC "${NXRT_OPUS_LIB}")
        target_compile_definitions(nxrt PRIVATE NXRT_HAVE_LIBOPUS=1)
    else()
        message(STATUS "nxrt: opus not found (looked in: ${_nxrt_opus_roots}): hwopus decodes silence")
        target_compile_definitions(nxrt PRIVATE NXRT_HAVE_LIBOPUS=0)
    endif()
else()
    # the compat shim (src/core/win_compat*.cpp) runs on pthreads, dlfcn and the /proc + signal primitives of libc
    find_package(Threads REQUIRED)
    target_link_libraries(nxrt PUBLIC Threads::Threads ${CMAKE_DL_LIBS})
    # opus (BSD-3-Clause) for the hwopus decoder (src/services/misc.cpp). The code is enabled by __has_include(<opus/opus.h>);
    # on Linux the system library is linked through pkg-config when present.
    find_package(PkgConfig QUIET)
    if(PkgConfig_FOUND)
        pkg_check_modules(NXRT_SYS_OPUS IMPORTED_TARGET opus)
    endif()
    if(NXRT_SYS_OPUS_FOUND)
        target_link_libraries(nxrt PUBLIC PkgConfig::NXRT_SYS_OPUS)
        message(STATUS "nxrt: opus ${NXRT_SYS_OPUS_VERSION} from the system (hwopus decoder)")
    else()
        message(STATUS "nxrt: system opus not found: hwopus decodes silence")
    endif()
    # The SDL3 host audio sink (src/gfx/audio_sdl.cpp) normally comes with the graphics shell. A build without
    # the shell still wants sound: compile the sink into nxrt and let make_xaudio2_sink() install it (see
    # services/audio_xaudio2.cpp). With NXRT_BUILD_GFX the shell owns it, so it is not duplicated here.
    if(NOT NXRT_BUILD_GFX)
        find_package(SDL3 CONFIG QUIET)
        if(SDL3_FOUND)
            target_sources(nxrt PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/src/gfx/audio_sdl.cpp")
            target_link_libraries(nxrt PUBLIC SDL3::SDL3)
            message(STATUS "nxrt: SDL3 ${SDL3_VERSION} host audio sink (no graphics shell)")
        else()
            message(STATUS "nxrt: SDL3 not found: no host audio sink without the graphics shell")
        endif()
    endif()
endif()
# FFmpeg as the hardware movie decoder (src/media/video_ffmpeg.cpp): the emulators do it this way - libavcodec with
# D3D11VA on NVIDIA and Vulkan elsewhere. Off unless a build of FFmpeg is pointed at.
set(NXRT_FFMPEG_DIR "" CACHE PATH "FFmpeg shared build (include/, lib/avcodec.lib) for the hardware movie decoder")
if(NXRT_FFMPEG_DIR AND EXISTS "${NXRT_FFMPEG_DIR}/include/libavcodec/avcodec.h")
    target_include_directories(nxrt PRIVATE "${NXRT_FFMPEG_DIR}/include")
    target_compile_definitions(nxrt PRIVATE NXRT_HAVE_FFMPEG=1)
    target_link_libraries(nxrt PUBLIC "${NXRT_FFMPEG_DIR}/lib/avcodec.lib" "${NXRT_FFMPEG_DIR}/lib/avutil.lib")
    message(STATUS "nxrt: hardware movie decoder from FFmpeg at ${NXRT_FFMPEG_DIR}")
endif()
include(cmake/media_deps.cmake)   # libvpx for the Switch 2 video decoders (optional)

if(NXRT_BUILD_TESTS)
    enable_testing()
    file(GLOB NXRT_TEST_SOURCES CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/tests/*.cpp")
    if(NOT WIN32)
        # tests/test_movie_mf.cpp drives the Media Foundation decoder backend (Windows Media Foundation + bcrypt).
        list(REMOVE_ITEM NXRT_TEST_SOURCES "${CMAKE_CURRENT_SOURCE_DIR}/tests/test_movie_mf.cpp")
    endif()
    # The tests of the test game's own runtime-side code (games/<id>/tests/core) run in the same executable.
    if(NXRT_TEST_GAME)
        file(GLOB NXRT_GAME_CORE_TEST_SOURCES CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/games/${NXRT_TEST_GAME}/tests/core/*.cpp")
        list(APPEND NXRT_TEST_SOURCES ${NXRT_GAME_CORE_TEST_SOURCES})
    endif()
    add_executable(nxrt_tests ${NXRT_TEST_SOURCES})
    target_include_directories(nxrt_tests PRIVATE tests)
    if(NXRT_TEST_GAME STREQUAL "xcxns2")
        # The XBX overlay test reads the title's play table, whose GameDefaults definition lives in src/gfx/play.
        target_include_directories(nxrt_tests PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/src/gfx")
    endif()
    # nxrt calls into the graphics shell (switch2.cpp: HDR metadata, tt_core.cpp: screenshot writes), so the tests link it when it is built
    target_link_libraries(nxrt_tests PRIVATE nxrt $<TARGET_NAME_IF_EXISTS:nxrt_gfx>)
    target_compile_definitions(nxrt_tests PRIVATE NXRT_TEST_DATA_DIR="${CMAKE_CURRENT_SOURCE_DIR}/tests/data")
    # A linker map next to the exe: the crash handler and the watchdog name host code from it. Keep host allocations low
    # (HIGHENTROPYVA:NO) so the guest ranges at 0x71_0000_0000 and up are free; a 64 MiB main stack. On Linux the guest
    # ranges are held with MAP_FIXED_NOREPLACE reservations and ELF symbols carry the names, so neither is needed.
    if(MSVC)
        target_link_options(nxrt_tests PRIVATE /MAP /STACK:67108864 /HIGHENTROPYVA:NO /DEBUG)
    elseif(CMAKE_SYSTEM_NAME STREQUAL "Linux")
        # Keep host allocations low the same way: a non-PIE exe's brk heap starts near 0x400000, so test buffers stay under
        # the 39-bit hipc buffer-descriptor limit (a PIE heap starts at 0x5555_5555_5000, which hipc::build rejects).
        target_compile_options(nxrt_tests PRIVATE -fno-pie)
        target_link_options(nxrt_tests PRIVATE -no-pie)
    endif()

    # One CTest entry per test group; the group names are listed by `nxrt_tests --list`. The list is read at configure
    # time from the NXTEST_GROUP lines of the test sources so that CMake needs no edit when a group is added.
    set(NXRT_GROUPS "")
    foreach(src ${NXRT_TEST_SOURCES})
        file(STRINGS "${src}" lines REGEX "^NXTEST_GROUP\\(")
        foreach(l ${lines})
            string(REGEX REPLACE "^NXTEST_GROUP\\(([a-z0-9_]+)\\).*$" "\\1" g "${l}")
            list(APPEND NXRT_GROUPS ${g})
        endforeach()
    endforeach()
    list(REMOVE_DUPLICATES NXRT_GROUPS)
    foreach(g ${NXRT_GROUPS})
        add_test(NAME ${g} COMMAND nxrt_tests ${g} WORKING_DIRECTORY "${CMAKE_CURRENT_BINARY_DIR}")
        set_tests_properties(${g} PROPERTIES TIMEOUT 120)
    endforeach()
    message(STATUS "nxrt test groups: ${NXRT_GROUPS}")

    # Lifted-code integration tests (tests/lift): need the recompiler, its Python environment and the AArch64 clang.
    option(NXRT_BUILD_LIFT_TESTS "Lift test programs with nxrecomp and run them on the runtime (CTest entries lift_*)" ON)
    if(NXRT_BUILD_LIFT_TESTS AND EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/../recomp/cmake/NxRecomp.cmake"
       AND (EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/../tools/.venv/Scripts/python.exe" OR EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/../tools/.venv/bin/python3"))
        add_subdirectory(tests/lift)
    else()
        message(STATUS "nxrt: lifted-code integration tests (tests/lift) are off: ../recomp or ../tools/.venv not found")
    endif()
endif()

if(NXRT_BUILD_GFX)
    include(cmake/gfx.cmake)
    # The upstream-derived XC2 navigation overlay's runtime UI-language correction: a maintained
    # production patch applied to a build-tree copy, plus the consumer test (cmake/xc2_nav.cmake).
    include(cmake/xc2_nav.cmake)
    # core TUs keep a few calls into the graphics shell (switch2.cpp, testtools/tt_core.cpp); with the shell
    # built those resolve normally, without it those files compile their no-op fallbacks under this macro.
    target_compile_definitions(nxrt PRIVATE NXRT_WITH_GFX=1)
endif()

if(NXRT_BUILD_GAMES)
    foreach(_game ${NXRT_GAMES})
        add_subdirectory(games/${_game})
    endforeach()
endif()

# Per-title runtime DLLs for the native Windows product build: one DLL per title holds the shared
# runtime, the title boot body and the title game module. The three per-title functions in
# include/nxrt/rt_abi.h are control entries. The exported ABI has eighteen names in total: those
# three control functions plus twelve shared helper functions and three flat-table data entries
# that cmake/windows_dll.cmake lists. The player's executable keeps the lifted modules and the
# stub. The Linux build is untouched: this block runs on WIN32 after the graphics shell and the game
# modules exist.
if(WIN32 AND TARGET nxrt_gfx AND NXRT_BUILD_GAMES)
    include(cmake/windows_dll.cmake)
    set(NXRT_RUNTIME_BUILD_STAMP "dev" CACHE STRING "Build stamp the runtime DLL reports to its stub")
    set(NXRT_MAP_PRIVATE_PREFIXES "" CACHE STRING "Extra absolute prefixes to replace in runtime DLL maps (semicolon list)")
    set(_nxrt_dll_includes
        "${CMAKE_CURRENT_SOURCE_DIR}/games"
        "${CMAKE_CURRENT_SOURCE_DIR}/src/gfx"
        "${CMAKE_CURRENT_SOURCE_DIR}/src/gfx/play"
        "${CMAKE_CURRENT_SOURCE_DIR}/src/gfx/nvn"
        "${CMAKE_CURRENT_SOURCE_DIR}/src/gfx/nvn/third_party")

    if("xc2ns2" IN_LIST NXRT_GAMES)
        nxrt_xc2_nav_source(_nxrt_xc2_nav)
        nxrt_add_runtime_dll(xc2_rt
            OUTPUT_NAME xc2_rt
            SOURCES
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/xc2_boot.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/x2_audio301.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/x2_opus301.cpp"
                "${_nxrt_xc2_nav}"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/xc2_nav_mesh.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/xc2_party_overlay.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/xc2_party_switch.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/xc2_prompts.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/xc2_game_state.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/xc2_gfx_enhance.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/xc2_toon_grad.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/xc2_wardrobe.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/voice/xc2_voice_db.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/voice/xc2_voice_director.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/voice/xc2_voice_hooks.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/voice/xc2_voice_overlay.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/voice/xc2_voice_renderer.cpp"
            LIBRARIES nxrt_game_xc2ns2_core
            DEFINITIONS
                XC2_MODULES_7=1
                "XC2_BUILD_STAMP=\"${NXRT_RUNTIME_BUILD_STAMP}\"")
        target_include_directories(xc2_rt PRIVATE
            "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src"
            "${CMAKE_CURRENT_SOURCE_DIR}/games/xc2ns2"
            ${_nxrt_dll_includes})
    endif()

    if("xc3ns2" IN_LIST NXRT_GAMES)
        nxrt_xc3_boot_source(_nxrt_xc3_boot)
        nxrt_add_runtime_dll(xc3_rt
            OUTPUT_NAME xc3_rt
            SOURCES
                "${_nxrt_xc3_boot}"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc3/src/xc3_fixes.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc3/src/x2_audio301.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc3/src/x2_opus301.cpp"
            LIBRARIES nxrt_game_xc3ns2_core
            DEFINITIONS
                XC2_MODULES_7=1
                "XC2_BUILD_STAMP=\"${NXRT_RUNTIME_BUILD_STAMP}\"")
        target_include_directories(xc3_rt PRIVATE
            "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc3/src"
            "${CMAKE_CURRENT_SOURCE_DIR}/games/xc3ns2"
            ${_nxrt_dll_includes})
    endif()

    if("xc1de" IN_LIST NXRT_GAMES)
        nxrt_add_runtime_dll(xc1_rt
            OUTPUT_NAME xc1_rt
            SOURCES
                "${CMAKE_CURRENT_SOURCE_DIR}/targets/xc1de/native/xc1_boot.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc3/src/x2_audio301.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc3/src/x2_opus301.cpp"
            LIBRARIES nxrt_game_xc1de_core
            DEFINITIONS
                "XC1_BUILD_STAMP=\"${NXRT_RUNTIME_BUILD_STAMP}\"")
        target_include_directories(xc1_rt PRIVATE
            "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc3/src"
            "${CMAKE_CURRENT_SOURCE_DIR}/games/xc1de"
            ${_nxrt_dll_includes})
    endif()

    if("xcxns2" IN_LIST NXRT_GAMES)
        nxrt_add_runtime_dll(xcx_rt
            OUTPUT_NAME xcx_rt
            SOURCES
                "${CMAKE_CURRENT_SOURCE_DIR}/targets/xcxns2/native/xcx_boot.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc3/src/x2_audio301.cpp"
                "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc3/src/x2_opus301.cpp"
            LIBRARIES nxrt_game_xcxns2_core
            DEFINITIONS
                "XCX_BUILD_STAMP=\"${NXRT_RUNTIME_BUILD_STAMP}\""
                NXRT_XCX_HAVE_ZSTD=1)
        target_include_directories(xcx_rt PRIVATE
            "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc3/src"
            "${CMAKE_CURRENT_SOURCE_DIR}/games/xcxns2"
            ${_nxrt_dll_includes})
    endif()
endif()


# One graphics test executable per title adapter, created after the modules exist (see nxrt_gfx_add_title_tests in
# cmake/gfx.cmake). Each links only its own module, so a title that names another title's symbol fails at link time
# instead of being hidden by a module the test executable happens to carry.
if(NXRT_BUILD_TESTS AND COMMAND nxrt_gfx_add_title_tests)
    nxrt_gfx_add_title_tests(xc1de nxrt_game_xc1de_core nxrt_register_game_xc1de_core)
    nxrt_gfx_add_title_tests(xc2ns2 nxrt_game_xc2ns2_core nxrt_register_game_xc2ns2_core)
    nxrt_gfx_add_title_tests(xc3ns2 nxrt_game_xc3ns2_core nxrt_register_game_xc3ns2_core)
    nxrt_gfx_add_title_tests(xcxns2 nxrt_game_xcxns2_core nxrt_register_game_xcxns2_core)
endif()
# The launcher's branding and factory settings: the data part of one game module and its launcher.rc (version info, manifest). Without that
# module the launcher builds unbranded, with no resources.
if(TARGET mpr_launcher AND TARGET nxrt_game_${NXRT_LAUNCHER_GAME}_data)
    target_sources(mpr_launcher PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/games/${NXRT_LAUNCHER_GAME}/launcher.rc")
    target_link_libraries(mpr_launcher PRIVATE nxrt_game_${NXRT_LAUNCHER_GAME}_data)
    target_compile_definitions(mpr_launcher PRIVATE NXRT_LAUNCHER_GAME_REGISTER=nxrt_register_game_${NXRT_LAUNCHER_GAME}_data)
    target_link_options(mpr_launcher PRIVATE /MANIFEST:NO)   # launcher.rc carries the manifest
endif()
# Each test executable registers the most of the test game it links: the data part (launcher tests), the core part (runtime tests), the whole
# module (graphics tests). tests/test_main.cpp calls NXRT_TEST_GAME_REGISTER before the first test.
if(NXRT_BUILD_TESTS AND NXRT_TEST_GAME)
    set(_g "${NXRT_TEST_GAME}")
    foreach(pair "nxrt_tests;nxrt_game_${_g}_core;nxrt_register_game_${_g}_core" "nxrt_gfx_tests;nxrt_game_${_g};nxrt_register_game_${_g}"
                 "mpr_launcher_tests;nxrt_game_${_g}_data;nxrt_register_game_${_g}_data")
        list(GET pair 0 exe)
        list(GET pair 1 lib)
        list(GET pair 2 fn)
        if(TARGET ${exe} AND TARGET ${lib})
            target_link_libraries(${exe} PRIVATE ${lib})
            target_compile_definitions(${exe} PRIVATE NXRT_TEST_GAME_REGISTER=${fn})
        endif()
    endforeach()
endif()

