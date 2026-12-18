# SPDX-License-Identifier: GPL-3.0-or-later
# Runtime UI-language correction for the upstream XC2 navigation overlay.
#
# The upstream XC2 tree is an immutable reference snapshot. The production correction is a small
# maintained patch in targets/xc2ns2/native/patches/: xc2_nav_overlay.cpp's nav_strings() selects the
# chrome language with nxrt::ui::language() (controls.ini [fps] menu_lang) instead of the title's
# [system] language slot. build_native_boot.sh applies the same patch to the production copy; this
# file applies it to a build-tree copy and runs the real consumer (make_picker_callbacks ->
# nav_strings) under four fresh processes: F1 zh, F1 en, the UNBURGER terminology contract, and an
# unset key whose host-locale case proves the absent key defaults to English regardless of process locale.
#
# The test is deliberately not restricted to the accessor: it calls the patched upstream consumer,
# so an upstream update that breaks the patch fails the gate instead of silently losing the fix.
option(NXRT_XC2_NAV_TEST "Build the XC2 nav-overlay runtime UI-language consumer test (needs the vendored XC2 boot sources)" ON)

if(NXRT_BUILD_TESTS AND NXRT_XC2_NAV_TEST)
    set(NXRT_XC2_UPSTREAM_DIR "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2" CACHE PATH
        "Vendored upstream XC2 boot sources")
    set(_xc2_nav_source "${NXRT_XC2_UPSTREAM_DIR}/src/xc2_nav_overlay.cpp")
    set(_xc2_nav_patch "${CMAKE_CURRENT_SOURCE_DIR}/targets/xc2ns2/native/patches/xc2_nav_overlay-ui-language.diff")
    set(_xc2_nav_patch_tool "${CMAKE_CURRENT_SOURCE_DIR}/targets/xc2ns2/native/apply_upstream_patch.py")
    if(NOT EXISTS "${_xc2_nav_source}")
        message(FATAL_ERROR
            "nxrt: NXRT_XC2_NAV_TEST=ON but the immutable upstream snapshot is missing: ${_xc2_nav_source}. "
            "The snapshot is the read-only reference the production patch is rebased against; set "
            "-DNXRT_XC2_NAV_TEST=OFF only if it has intentionally been removed.")
    endif()

    find_package(Python3 COMPONENTS Interpreter REQUIRED)

    set(_xc2_nav_generated "${CMAKE_CURRENT_BINARY_DIR}/xc2_upstream/xc2_nav_overlay.cpp")
    add_custom_command(
        OUTPUT "${_xc2_nav_generated}"
        COMMAND "${CMAKE_COMMAND}" -E make_directory "${CMAKE_CURRENT_BINARY_DIR}/xc2_upstream"
        COMMAND "${Python3_EXECUTABLE}" "${_xc2_nav_patch_tool}"
                --source "${_xc2_nav_source}"
                --patch "${_xc2_nav_patch}"
                --output "${_xc2_nav_generated}"
        DEPENDS "${_xc2_nav_source}" "${_xc2_nav_patch}" "${_xc2_nav_patch_tool}"
        COMMENT "Applying the maintained runtime UI-language patch to xc2_nav_overlay.cpp"
        VERBATIM)

    add_executable(nxrt_xc2_nav_tests
        "${CMAKE_CURRENT_SOURCE_DIR}/tests/test_main.cpp"
        "${CMAKE_CURRENT_SOURCE_DIR}/tests/xc2/test_xc2_nav_ui_language.cpp"
        "${CMAKE_CURRENT_SOURCE_DIR}/tests/xc2/xc2_nav_mesh_stub.cpp"
        "${_xc2_nav_generated}")
    target_include_directories(nxrt_xc2_nav_tests PRIVATE
        "${CMAKE_CURRENT_SOURCE_DIR}/tests"
        "${NXRT_XC2_UPSTREAM_DIR}/src"
        "${CMAKE_CURRENT_SOURCE_DIR}/targets/xc2ns2/native/windows_shim")
    target_link_libraries(nxrt_xc2_nav_tests PRIVATE nxrt_gfx)
    target_compile_definitions(nxrt_xc2_nav_tests PRIVATE
        NXRT_TEST_DATA_DIR="${CMAKE_CURRENT_SOURCE_DIR}/tests/data")
    if(NOT MSVC)
        target_compile_options(nxrt_xc2_nav_tests PRIVATE -fno-pie)
        target_link_options(nxrt_xc2_nav_tests PRIVATE -no-pie)
    endif()

    # Four CTest entries, four processes: the overlay resolves its table per call, but the runtime
    # terminology cache and the explicit contract are process-wide, so each variant starts clean.
    # The game slot stays Japanese in every case; only [fps] menu_lang and the explicit terminology
    # contract change. The "host" case runs with a Chinese process locale and an unset key to prove
    # absence defaults to English regardless of process locale.
    foreach(_case zh en host unburger)
        add_test(NAME "xc2_nav_ui_language_${_case}"
                 COMMAND nxrt_xc2_nav_tests xc2_nav_ui_language)
        if(_case STREQUAL "zh")
            set(_env "NXRT_NAV_TEST_LANG=zh;LC_ALL=en_US.UTF-8;LANG=en_US.UTF-8")
        elseif(_case STREQUAL "en")
            set(_env "NXRT_NAV_TEST_LANG=en;LC_ALL=ja_JP.UTF-8;LANG=ja_JP.UTF-8")
        elseif(_case STREQUAL "unburger")
            set(_env "NXRT_NAV_TEST_LANG=unburger;NXRT_UI_TERMINOLOGY=unburger;LC_ALL=ja_JP.UTF-8;LANG=ja_JP.UTF-8")
        else()
            set(_env "NXRT_NAV_TEST_LANG=host;LC_ALL=en_US.UTF-8;LANG=en_US.UTF-8")
        endif()
        set_tests_properties("xc2_nav_ui_language_${_case}" PROPERTIES
            TIMEOUT 60
            ENVIRONMENT "${_env}")
    endforeach()
endif()
