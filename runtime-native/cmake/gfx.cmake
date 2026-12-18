# SPDX-License-Identifier: GPL-3.0-or-later
# Graphics shell (S4b): SDL3 platform + input queue, Vulkan 1.3 device layer, NVN front end, ImGui overlay.
# Built as the static library nxrt_gfx (links nxrt) and the test executable nxrt_gfx_tests (CTest groups gfx_*).
include(${CMAKE_CURRENT_LIST_DIR}/gfx_deps.cmake)

# The minimal vendored subset of the tools repository (tiling tables and the ASTC -> BC7
# transcoder sources). Override NXRT_TOOLS_DIR only to point at a different copy with the same layout.
set(NXRT_TOOLS_DIR "${CMAKE_CURRENT_SOURCE_DIR}/third_party/gfx-tools" CACHE PATH "Vendored gfx-tools subset (tiling/ and textures/)")
if(NOT EXISTS "${NXRT_TOOLS_DIR}/tiling/src/tegra_tiling.cpp")
    message(FATAL_ERROR "vendored gfx-tools not found: set NXRT_TOOLS_DIR to a directory containing tiling/src/tegra_tiling.cpp (looked in ${NXRT_TOOLS_DIR})")
endif()
add_library(nxrt_tiling STATIC "${NXRT_TOOLS_DIR}/tiling/src/tegra_tiling.cpp")
target_include_directories(nxrt_tiling PUBLIC "${NXRT_TOOLS_DIR}/tiling/include")

# ASTC -> BC7 transcoder (tools/textures): the prebuilt static libraries of its ISPC build (scripts/build.ps1 -Ispc there)
# and the decoder DLLs that astc2bc7 loads at run time (copied next to every executable that links nxrt_gfx). Without that build it is
# compiled here from source: bc7e translated to C++ and the astcenc decoder linked in (tools/textures/cmake/a2b_cpp.cmake; no ISPC, no DLLs).
# NXRT_ASTC2BC7=OFF builds without it (src/gfx/nvn/nvn_a2b_off.cpp): for a machine without tools/textures/third_party; ASTC textures then fail.
option(NXRT_ASTC2BC7 "Link the ASTC -> BC7 transcoder of tools/textures (OFF: ASTC textures are not prepared)" ON)
set(NXRT_A2B_DIR "${NXRT_TOOLS_DIR}/textures/build/release" CACHE PATH "Build folder of tools/textures (astc2bc7.lib, bc7e_ispc.lib, astcdec-*.dll)")
set(NXRT_A2B_DLLS "")
if(NXRT_ASTC2BC7)
    include("${NXRT_TOOLS_DIR}/textures/cmake/a2b_cpp.cmake" OPTIONAL)
    set(_nxrt_a2b_src FALSE)
    if(COMMAND a2b_cpp_sources_present)
        a2b_cpp_sources_present(_nxrt_a2b_src)
    endif()
    if(EXISTS "${NXRT_A2B_DIR}/astc2bc7.lib" AND EXISTS "${NXRT_A2B_DIR}/bc7e_ispc.lib")
        add_library(nxrt_astc2bc7 INTERFACE)
        target_include_directories(nxrt_astc2bc7 INTERFACE "${NXRT_TOOLS_DIR}/textures/include")
        target_link_libraries(nxrt_astc2bc7 INTERFACE "${NXRT_A2B_DIR}/astc2bc7.lib" "${NXRT_A2B_DIR}/bc7e_ispc.lib")
        file(GLOB NXRT_A2B_DLLS "${NXRT_A2B_DIR}/astcdec-*-shared.dll")
    elseif(_nxrt_a2b_src)
        message(STATUS "nxrt: ASTC transcoder built from source (bc7e in C++; no ISPC build in ${NXRT_A2B_DIR})")
        a2b_add_cpp_library(nxrt_astc2bc7)
    else()
        message(FATAL_ERROR "no ASTC transcoder: neither the ISPC build of tools/textures in ${NXRT_A2B_DIR} nor its sources (tools/textures/scripts/fetch_third_party.ps1); set NXRT_A2B_DIR, or configure with -DNXRT_ASTC2BC7=OFF")
    endif()
else()
    message(STATUS "nxrt: NXRT_ASTC2BC7=OFF: no ASTC transcoder (ASTC textures are not prepared)")
    add_library(nxrt_astc2bc7 STATIC "${CMAKE_CURRENT_SOURCE_DIR}/src/gfx/nvn/nvn_a2b_off.cpp")
    target_include_directories(nxrt_astc2bc7 PUBLIC "${NXRT_TOOLS_DIR}/textures/include")
endif()
# also for a project that adds the runtime as a subdirectory and copies the DLLs next to its own exe (game-build/fefw)
set(NXRT_A2B_DLLS "${NXRT_A2B_DLLS}" CACHE INTERNAL "astcdec DLLs of the prebuilt ISPC transcoder, copied next to the executables")

file(GLOB_RECURSE NXRT_GFX_SOURCES CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/src/gfx/*.cpp")
list(FILTER NXRT_GFX_SOURCES EXCLUDE REGEX "nvn_gpu_stub[.]cpp$")   # unit-test stand-in of the GPU boundary (scripts/nvn_unit.ps1)
list(FILTER NXRT_GFX_SOURCES EXCLUDE REGEX "nvn_a2b_off[.]cpp$")    # the transcoder's stand-in (NXRT_ASTC2BC7=OFF above)
add_library(nxrt_gfx STATIC ${NXRT_GFX_SOURCES})
# Cross-compiling the Windows build from a case-sensitive host: the NVIDIA Streamline header includes
# <Softpub.h> while the Windows SDK file is named SoftPub.h, so the lookup fails on a case-sensitive
# file system. Generate a case-mapping header in the build tree for that cross build only; a native
# Windows build resolves the name against the SDK directly.
if(WIN32 AND NOT CMAKE_HOST_WIN32)
    set(_nxrt_case_shim "${CMAKE_BINARY_DIR}/include-shims")
    file(MAKE_DIRECTORY "${_nxrt_case_shim}")
    file(WRITE "${_nxrt_case_shim}/Softpub.h" "/* Case-mapping header for the cross build; the SDK names the file SoftPub.h. */\n#pragma once\n#include <SoftPub.h>\n")
    target_include_directories(nxrt_gfx PRIVATE "${_nxrt_case_shim}")
endif()
# The About page of the F1 menu shows the runtime identity this build was made from. The packager
# or CI supplies it explicitly with -DNXRT_BUILD_COMMIT=<identity>; configuration itself never
# queries a version-control system. An empty value reports "unknown".
set(NXRT_BUILD_COMMIT "" CACHE STRING "Runtime identity shown on the About page (empty: unknown)")
if(NXRT_BUILD_COMMIT)
    set(_nxrt_build_commit "${NXRT_BUILD_COMMIT}")
else()
    set(_nxrt_build_commit "unknown")
endif()
set_source_files_properties("${CMAKE_CURRENT_SOURCE_DIR}/src/gfx/play/play_ui_about.cpp"
    PROPERTIES COMPILE_DEFINITIONS "NXRT_BUILD_COMMIT=\"${_nxrt_build_commit}\"")
target_include_directories(nxrt_gfx PUBLIC include src/gfx/nvn/third_party PRIVATE src/gfx src/gfx/nvn)
target_link_libraries(nxrt_gfx PUBLIC nxrt nxrt_volk nxrt_vma nxrt_imgui nxrt_tiling nxrt_astc2bc7 nxrt_zstd SDL3::SDL3-static)
if(UNIX AND NOT APPLE)
    # Native Linux NGX is optional. The launcher may install the SDK into the per-user managed
    # cache; the checkout copy is a developer fallback. Nothing here embeds that absolute path in
    # the binary: the runtime searches its installation, the environment and [dlss] ngx_dir.
    set(_nxrt_ngx_default "${CMAKE_CURRENT_SOURCE_DIR}/../third_party/ngx-sdk")
    if(DEFINED ENV{NXRT_NGX_SDK_DIR} AND NOT "$ENV{NXRT_NGX_SDK_DIR}" STREQUAL "")
        set(_nxrt_ngx_default "$ENV{NXRT_NGX_SDK_DIR}")
    elseif(DEFINED ENV{XDG_CACHE_HOME} AND NOT "$ENV{XDG_CACHE_HOME}" STREQUAL "")
        set(_nxrt_ngx_default "$ENV{XDG_CACHE_HOME}/xenoblade-launcher/ngx-sdk")
    elseif(DEFINED ENV{HOME} AND NOT "$ENV{HOME}" STREQUAL "")
        set(_nxrt_ngx_default "$ENV{HOME}/.cache/xenoblade-launcher/ngx-sdk")
    endif()
    set(NXRT_NGX_SDK_DIR "${_nxrt_ngx_default}" CACHE PATH "NVIDIA NGX Linux SDK directory (include/, lib/libnvsdk_ngx.a, runtime/)")
    if(EXISTS "${NXRT_NGX_SDK_DIR}/include/nvsdk_ngx_vk.h" AND EXISTS "${NXRT_NGX_SDK_DIR}/lib/libnvsdk_ngx.a")
        target_include_directories(nxrt_gfx PRIVATE "${NXRT_NGX_SDK_DIR}/include")
        target_compile_definitions(nxrt_gfx PRIVATE NXRT_HAVE_NGX_LINUX=1)
        target_link_libraries(nxrt_gfx PUBLIC "${NXRT_NGX_SDK_DIR}/lib/libnvsdk_ngx.a")
        message(STATUS "nxrt_gfx: native Linux NVIDIA NGX DLSS enabled from ${NXRT_NGX_SDK_DIR}")
    endif()
endif()
# The core calls into the graphics shell (src/core/switch2.cpp: the HDR layer luminance; src/testtools: the screenshot wait), so whatever
# links nxrt (nxrt_tests, the liftrun_* tests) links nxrt_gfx too, as the game exe does. Static libraries may depend on each other.
target_link_libraries(nxrt INTERFACE nxrt_gfx)
target_compile_definitions(nxrt_gfx PUBLIC VMA_STATIC_VULKAN_FUNCTIONS=0 VMA_DYNAMIC_VULKAN_FUNCTIONS=1)

if(EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/apps/gfx_demo.cpp")
    add_executable(nxrt_gfx_demo "${CMAKE_CURRENT_SOURCE_DIR}/apps/gfx_demo.cpp")
    target_link_libraries(nxrt_gfx_demo PRIVATE nxrt_gfx)
    if(MSVC)
        target_link_options(nxrt_gfx_demo PRIVATE /MAP /DEBUG /STACK:8388608)
    endif()
    foreach(dll ${NXRT_A2B_DLLS})
        add_custom_command(TARGET nxrt_gfx_demo POST_BUILD COMMAND ${CMAKE_COMMAND} -E copy_if_different "${dll}" "$<TARGET_FILE_DIR:nxrt_gfx_demo>")
    endforeach()
endif()

if(NXRT_BUILD_TESTS)
    file(GLOB_RECURSE NXRT_GFX_TEST_SOURCES CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/tests/gfx/*.cpp")
    if(NOT EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/games/mpr")   # the prompt icon test reads Metroid's paks through games/mpr's pak reader
        list(FILTER NXRT_GFX_TEST_SOURCES EXCLUDE REGEX "test_prompts[.]cpp$")
    endif()

    # Title-specific test sources link their own game module and are compiled only into that title's executable.
    # Keeping them out of the shared objects is what lets an XB1, XB2 or XB3 executable link without the XBX module.
    set(NXRT_GFX_TITLE_TEST_FILES
        "${CMAKE_CURRENT_SOURCE_DIR}/tests/gfx/test_play_xc1_defaults.cpp"
        "${CMAKE_CURRENT_SOURCE_DIR}/tests/gfx/test_play_xc2_defaults.cpp"
        "${CMAKE_CURRENT_SOURCE_DIR}/tests/gfx/test_play_xc3_defaults.cpp"
        "${CMAKE_CURRENT_SOURCE_DIR}/tests/gfx/test_play_xcx_defaults.cpp"
        "${CMAKE_CURRENT_SOURCE_DIR}/tests/gfx/test_xcx_platform_contracts.cpp")
    set(NXRT_GFX_SHARED_TEST_SOURCES ${NXRT_GFX_TEST_SOURCES})
    list(REMOVE_ITEM NXRT_GFX_SHARED_TEST_SOURCES ${NXRT_GFX_TITLE_TEST_FILES})

    # One set of shared test objects, linked into the base executable and into each title executable. The test
    # main is compiled per executable because NXRT_TEST_GAME_REGISTER differs between them.
    add_library(nxrt_gfx_test_objects OBJECT ${NXRT_GFX_SHARED_TEST_SOURCES})
    target_include_directories(nxrt_gfx_test_objects PRIVATE tests src/gfx src/gfx/nvn)
    target_link_libraries(nxrt_gfx_test_objects PRIVATE nxrt_gfx)
    target_compile_definitions(nxrt_gfx_test_objects PRIVATE NXRT_GFX_TEST_DATA_DIR="${CMAKE_CURRENT_SOURCE_DIR}/tests/data/gfx")
    if(NOT MSVC)
        # the tests drive the real GPU path; the Windows build maps a private 8 MiB stack and a symbol map
        target_compile_options(nxrt_gfx_test_objects PRIVATE -fno-pie)
    endif()

    # The BC7 reference decoder of bc7enc_rdo (public domain; the same file the setup tool checks its texture cache with): the ASTC texture scene
    # works out its expected picture from the current encoder instead of a stored image (tests/gfx/test_nvn_scene_texture.cpp).
    set(NXRT_BC7_REF_DIR "${NXRT_TOOLS_DIR}/textures/third_party/bc7enc_rdo")
    if(EXISTS "${NXRT_BC7_REF_DIR}/bc7decomp_ref.cpp")
        target_sources(nxrt_gfx_test_objects PRIVATE "${NXRT_BC7_REF_DIR}/bc7decomp_ref.cpp")
        target_include_directories(nxrt_gfx_test_objects PRIVATE "${NXRT_BC7_REF_DIR}")
        target_compile_definitions(nxrt_gfx_test_objects PRIVATE NXRT_HAVE_BC7_REF=1)
    endif()

    # The CTest entries of one executable: one per NXTEST_GROUP of the test sources given after the target name.
    function(nxrt_gfx_register_group_tests target)
        set(groups "")
        foreach(src ${ARGN})
            file(STRINGS "${src}" lines REGEX "^NXTEST_GROUP[(]")
            foreach(l ${lines})
                string(REGEX REPLACE "^NXTEST_GROUP[(]([a-z0-9_]+)[)].*$" "\\1" g "${l}")
                list(APPEND groups ${g})
            endforeach()
        endforeach()
        list(REMOVE_DUPLICATES groups)
        foreach(g ${groups})
            add_test(NAME ${g} COMMAND ${target} ${g} WORKING_DIRECTORY "${CMAKE_CURRENT_BINARY_DIR}")
            set_tests_properties(${g} PROPERTIES TIMEOUT 300 ENVIRONMENT "NXRT_GFX_HIDDEN=1")
        endforeach()
        set(NXRT_GFX_REGISTERED_GROUPS ${groups} PARENT_SCOPE)
    endfunction()

    # The base executable: the shared tests under the canonical XCX registration (linked by the post-module block in
    # CMakeLists.txt); the title-specific test sources live in the per-title executables.
    add_executable(nxrt_gfx_tests "${CMAKE_CURRENT_SOURCE_DIR}/tests/test_main.cpp" $<TARGET_OBJECTS:nxrt_gfx_test_objects>)
    target_include_directories(nxrt_gfx_tests PRIVATE tests src/gfx src/gfx/nvn)
    target_link_libraries(nxrt_gfx_tests PRIVATE nxrt_gfx)
    if(NOT MSVC)
        target_compile_options(nxrt_gfx_tests PRIVATE -fno-pie)
        target_link_options(nxrt_gfx_tests PRIVATE -no-pie)
    endif()
    if(MSVC)
        target_link_options(nxrt_gfx_tests PRIVATE /MAP /STACK:8388608 /DEBUG)
    endif()
    foreach(dll ${NXRT_A2B_DLLS})
        add_custom_command(TARGET nxrt_gfx_tests POST_BUILD COMMAND ${CMAKE_COMMAND} -E copy_if_different "${dll}" "$<TARGET_FILE_DIR:nxrt_gfx_tests>")
    endforeach()

    nxrt_gfx_register_group_tests(nxrt_gfx_tests ${NXRT_GFX_SHARED_TEST_SOURCES})
    set(NXRT_GFX_GROUPS ${NXRT_GFX_REGISTERED_GROUPS})

    # One executable per shipped title, linked with that title's own module and registering it. The shared tests
    # run in each (the play_config/play_engine groups are also registered under the title suffix), and the title's
    # own test sources run only here. Defined as a function because the game module targets are created after this
    # file is included; CMakeLists.txt calls it once the modules exist.
    function(nxrt_gfx_add_title_tests _id _lib _reg)
        if(NOT TARGET ${_lib} OR NOT TARGET nxrt_gfx_test_objects)
            return()
        endif()
        set(_extra "")
        if(_id STREQUAL "xc1de")
            list(APPEND _extra "${CMAKE_CURRENT_SOURCE_DIR}/tests/gfx/test_play_xc1_defaults.cpp")
        elseif(_id STREQUAL "xc2ns2")
            list(APPEND _extra "${CMAKE_CURRENT_SOURCE_DIR}/tests/gfx/test_play_xc2_defaults.cpp")
        elseif(_id STREQUAL "xc3ns2")
            list(APPEND _extra "${CMAKE_CURRENT_SOURCE_DIR}/tests/gfx/test_play_xc3_defaults.cpp")
        elseif(_id STREQUAL "xcxns2")
            list(APPEND _extra "${CMAKE_CURRENT_SOURCE_DIR}/tests/gfx/test_play_xcx_defaults.cpp"
                              "${CMAKE_CURRENT_SOURCE_DIR}/tests/gfx/test_xcx_platform_contracts.cpp")
        endif()
        file(GLOB _game_tests CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/games/${_id}/tests/*.cpp")
        add_executable(nxrt_gfx_tests_${_id} "${CMAKE_CURRENT_SOURCE_DIR}/tests/test_main.cpp"
                                             $<TARGET_OBJECTS:nxrt_gfx_test_objects> ${_extra} ${_game_tests})
        target_include_directories(nxrt_gfx_tests_${_id} PRIVATE tests src/gfx src/gfx/nvn)
        target_link_libraries(nxrt_gfx_tests_${_id} PRIVATE nxrt_gfx ${_lib})
        target_compile_definitions(nxrt_gfx_tests_${_id} PRIVATE NXRT_TEST_GAME_REGISTER=${_reg})
        if(NOT MSVC)
            target_compile_options(nxrt_gfx_tests_${_id} PRIVATE -fno-pie)
            target_link_options(nxrt_gfx_tests_${_id} PRIVATE -no-pie)
        endif()
        if(MSVC)
            target_link_options(nxrt_gfx_tests_${_id} PRIVATE /MAP /STACK:8388608 /DEBUG)
        endif()
        foreach(dll ${NXRT_A2B_DLLS})
            add_custom_command(TARGET nxrt_gfx_tests_${_id} POST_BUILD COMMAND ${CMAKE_COMMAND} -E copy_if_different "${dll}" "$<TARGET_FILE_DIR:nxrt_gfx_tests_${_id}>")
        endforeach()

        nxrt_gfx_register_group_tests(nxrt_gfx_tests_${_id} ${_extra} ${_game_tests})
        # The shared play groups under the title's registration: the base table must work for every title.
        foreach(g play_config play_engine)
            add_test(NAME ${g}_${_id} COMMAND nxrt_gfx_tests_${_id} ${g} WORKING_DIRECTORY "${CMAKE_CURRENT_BINARY_DIR}")
            set_tests_properties(${g}_${_id} PROPERTIES TIMEOUT 300 ENVIRONMENT "NXRT_GFX_HIDDEN=1")
        endforeach()
    endfunction()

    # Timing oracles must not share the machine with another test of this suite.
    foreach(g gfx_limiter gfx_pacing)
        if(TEST ${g})
            set_tests_properties(${g} PROPERTIES RUN_SERIAL TRUE)
        endif()
    endforeach()
    if(TEST gfx_pacing)
        set_tests_properties(gfx_pacing PROPERTIES TIMEOUT 900)   # up to four attempts per case on a busy GPU
    endif()
    message(STATUS "nxrt gfx base test groups (each title executable adds its own): ${NXRT_GFX_GROUPS}")
endif()

# The pre-game launcher (apps/launcher) is plain Win32 and is not part of the product launcher. On Linux
# it is not built; on Windows it is built only when its sources exist and this option is on.
option(NXRT_BUILD_WIN32_LAUNCHER "Build the legacy Win32 pre-game launcher from apps/launcher" OFF)
if(WIN32 AND NXRT_BUILD_WIN32_LAUNCHER)
    if(EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/apps/launcher/main.cpp")
        include(${CMAKE_CURRENT_LIST_DIR}/launcher.cmake)
    else()
        message(FATAL_ERROR "NXRT_BUILD_WIN32_LAUNCHER is ON but apps/launcher/main.cpp is absent")
    endif()
endif()
