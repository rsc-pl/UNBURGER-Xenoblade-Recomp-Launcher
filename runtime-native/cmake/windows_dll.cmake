# SPDX-License-Identifier: GPL-3.0-or-later
# Per-title runtime DLLs for the native Windows build.
#
# A title runtime is one DLL that holds the shared runtime, the title boot body and the title game
# module; the player's executable holds the lifted modules and a small stub and links the import
# library. Each DLL exports the three per-title control functions plus the shared runtime ABI
# (twelve helper functions and three flat-table data entries) that the lifted code references
# directly; it imports only Windows system libraries (static CRT, no VC++/MinGW runtime DLL),
# clears HIGH_ENTROPY_VA and writes a map whose paths are rewritten to neutral prefixes.
#
# The product build enables this on WIN32 when the graphics shell and the game modules are built.
# The Linux build is untouched: this file is included only from the WIN32 branch of CMakeLists.txt.

# One runtime DLL. Arguments:
#   OUTPUT_NAME  the file stem (xc2_rt -> xc2_rt.dll, xc2_rt.lib, xc2_rt.map)
#   SOURCES      the boot body and the title adapters it needs
#   LIBRARIES    the game module libraries (nxrt_gfx is linked here as well)
#   DEFINITIONS  title build stamp and feature defines
function(nxrt_add_runtime_dll target)
    cmake_parse_arguments(ARG "" "OUTPUT_NAME" "SOURCES;LIBRARIES;DEFINITIONS" ${ARGN})
    if(NOT ARG_OUTPUT_NAME)
        message(FATAL_ERROR "nxrt_add_runtime_dll(${target}): OUTPUT_NAME is required")
    endif()

    add_library(${target} SHARED
        ${ARG_SOURCES}
        "${CMAKE_CURRENT_SOURCE_DIR}/src/core/windows_dll_entry.cpp")
    target_compile_definitions(${target} PRIVATE XC2_RT_DLL=1 NXRT_WITH_GFX=1 ${ARG_DEFINITIONS})
    target_compile_options(${target} PRIVATE /bigobj)
    target_link_libraries(${target} PRIVATE nxrt_gfx ${ARG_LIBRARIES})

    set_target_properties(${target} PROPERTIES
        OUTPUT_NAME "${ARG_OUTPUT_NAME}"
        PREFIX ""
        SUFFIX ".dll")

    set(_map_file "${CMAKE_CURRENT_BINARY_DIR}/${ARG_OUTPUT_NAME}.map")
    # The three per-title control entries are defined with __declspec(dllexport) in the boot body.
    # The lifted code in the player's executable also references the shared runtime ABI directly, so
    # the helpers and the flat-table data must be exported too. They are already defined in the
    # runtime sources; exporting them from the link keeps their spelling unchanged and lets the
    # import library carry the __imp_ forms the generated code links against.
    set(_nxrt_shared_abi_exports
        call_indirect host_import guest_trap guest_unimpl guest_svc guest_mrs guest_msr
        nx_site_inline nx_site_midhook nx_hook_entry stx_diag nx_catch_call)
    set(_nxrt_shared_abi_data nx_fn_flat nx_fn_flat_n nx_fn_flat_host)
    set(_nxrt_shared_abi_flags)
    foreach(_symbol IN LISTS _nxrt_shared_abi_exports)
        list(APPEND _nxrt_shared_abi_flags "/EXPORT:${_symbol}")
    endforeach()
    foreach(_symbol IN LISTS _nxrt_shared_abi_data)
        list(APPEND _nxrt_shared_abi_flags "/EXPORT:${_symbol},DATA")
    endforeach()
    target_link_options(${target} PRIVATE
        /DLL
        /SUBSYSTEM:CONSOLE
        /INCREMENTAL:NO
        /OPT:REF
        /OPT:ICF
        /HIGHENTROPYVA:NO
        /DYNAMICBASE
        /NXCOMPAT
        /STACK:8388608
        "/MAP:${_map_file}"
        ${_nxrt_shared_abi_flags})

    # Rewrite the absolute source/build paths the map records to neutral prefixes. The map is a
    # release artifact next to the DLL and import library.
    add_custom_command(TARGET ${target} POST_BUILD
        COMMAND "${CMAKE_COMMAND}"
            "-DMAP_FILE=${_map_file}"
            "-DSOURCE_DIR=${CMAKE_CURRENT_SOURCE_DIR}"
            "-DBUILD_DIR=${CMAKE_BINARY_DIR}"
            "-DSANITIZE_PREFIXES=${NXRT_MAP_PRIVATE_PREFIXES}"
            -P "${CMAKE_CURRENT_SOURCE_DIR}/cmake/sanitize_map.cmake"
        COMMENT "Sanitizing ${ARG_OUTPUT_NAME}.map")
endfunction()

# The XB3 boot body carries two maintained diffs against the vendored source: the shared screenshot
# change and the binding-engine/mouse-camera change. Apply both to build-tree copies in the same order
# as targets/xc3ns2/native/build_native_boot.sh; the vendored file is not edited. A missing patch or a
# generated-source mismatch stops the build, so the Windows DLL cannot compile the unpatched body.
function(nxrt_xc3_boot_source out)
    set(_source "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc3/src/xc3_boot.cpp")
    set(_shot_patch "${CMAKE_CURRENT_SOURCE_DIR}/targets/xc3ns2/native/patches/xc3_boot-shared-screenshot.diff")
    set(_mouse_patch "${CMAKE_CURRENT_SOURCE_DIR}/targets/xc3ns2/native/patches/xc3_boot-binding-engine-mouse.diff")
    set(_tool "${CMAKE_CURRENT_SOURCE_DIR}/targets/xc3ns2/native/apply_upstream_patch.py")
    foreach(_file IN ITEMS "${_source}" "${_shot_patch}" "${_mouse_patch}" "${_tool}")
        if(NOT EXISTS "${_file}")
            message(FATAL_ERROR "nxrt_xc3_boot_source: missing ${_file}")
        endif()
    endforeach()
    find_package(Python3 COMPONENTS Interpreter REQUIRED)
    set(_directory "${CMAKE_CURRENT_BINARY_DIR}/xc3_upstream")
    set(_shot_generated "${_directory}/xc3_boot.screenshot.cpp")
    set(_generated "${_directory}/xc3_boot.cpp")
    add_custom_command(
        OUTPUT "${_shot_generated}"
        COMMAND "${CMAKE_COMMAND}" -E make_directory "${_directory}"
        COMMAND "${Python3_EXECUTABLE}" "${_tool}"
                --source "${_source}"
                --patch "${_shot_patch}"
                --output "${_shot_generated}"
        DEPENDS "${_source}" "${_shot_patch}" "${_tool}"
        COMMENT "Applying the maintained shared screenshot patch to xc3_boot.cpp"
        VERBATIM)
    add_custom_command(
        OUTPUT "${_generated}"
        COMMAND "${Python3_EXECUTABLE}" "${_tool}"
                --source "${_shot_generated}"
                --patch "${_mouse_patch}"
                --output "${_generated}"
        DEPENDS "${_shot_generated}" "${_mouse_patch}" "${_tool}"
        COMMENT "Applying the maintained binding engine and mouse camera patch to xc3_boot.cpp"
        VERBATIM)
    set(${out} "${_generated}" PARENT_SCOPE)
endfunction()

# The XC2 navigation overlay carries one maintained diff against the vendored source: the runtime
# UI-language correction. Apply it to a build-tree copy, as the Linux boot does; the vendored file is
# not edited. A missing source, patch or applier stops configuration, and the Python interpreter is
# required; a failed patch application stops the build before the DLL compiles the overlay.
function(nxrt_xc2_nav_source out)
    set(_src "${CMAKE_CURRENT_SOURCE_DIR}/vendor/xc2/src/xc2_nav_overlay.cpp")
    set(_patch "${CMAKE_CURRENT_SOURCE_DIR}/targets/xc2ns2/native/patches/xc2_nav_overlay-ui-language.diff")
    set(_tool "${CMAKE_CURRENT_SOURCE_DIR}/targets/xc2ns2/native/apply_upstream_patch.py")
    foreach(_file IN ITEMS "${_src}" "${_patch}" "${_tool}")
        if(NOT EXISTS "${_file}")
            message(FATAL_ERROR "nxrt_xc2_nav_source: missing ${_file}")
        endif()
    endforeach()
    find_package(Python3 COMPONENTS Interpreter REQUIRED)
    set(_generated "${CMAKE_CURRENT_BINARY_DIR}/xc2_upstream/xc2_nav_overlay.cpp")
    add_custom_command(
        OUTPUT "${_generated}"
        COMMAND "${CMAKE_COMMAND}" -E make_directory "${CMAKE_CURRENT_BINARY_DIR}/xc2_upstream"
        COMMAND "${Python3_EXECUTABLE}" "${_tool}" --source "${_src}" --patch "${_patch}" --output "${_generated}"
        DEPENDS "${_src}" "${_patch}" "${_tool}"
        COMMENT "Applying the maintained runtime UI-language patch to xc2_nav_overlay.cpp"
        VERBATIM)
    set(${out} "${_generated}" PARENT_SCOPE)
endfunction()
