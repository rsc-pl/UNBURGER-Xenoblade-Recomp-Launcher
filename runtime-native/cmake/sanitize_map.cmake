# SPDX-License-Identifier: GPL-3.0-or-later
# Replace configured absolute source and build paths in a linker map with neutral prefixes.
# Run after the link with:
#   cmake -DMAP_FILE=<map> -DSOURCE_DIR=<source> -DBUILD_DIR=<build> \
#         -DSANITIZE_PREFIXES=<additional dirs, semicolon separated> -P sanitize_map.cmake
if(NOT DEFINED MAP_FILE OR NOT EXISTS "${MAP_FILE}")
    message(FATAL_ERROR "sanitize_map: map file not found: ${MAP_FILE}")
endif()
file(READ "${MAP_FILE}" _map)
if(DEFINED SOURCE_DIR AND NOT SOURCE_DIR STREQUAL "")
    string(REPLACE "${SOURCE_DIR}" "/build/source" _map "${_map}")
endif()
if(DEFINED BUILD_DIR AND NOT BUILD_DIR STREQUAL "")
    string(REPLACE "${BUILD_DIR}" "/build/out" _map "${_map}")
endif()
foreach(_prefix IN LISTS SANITIZE_PREFIXES)
    if(NOT _prefix STREQUAL "")
        string(REPLACE "${_prefix}" "/build/private" _map "${_map}")
    endif()
endforeach()
file(WRITE "${MAP_FILE}" "${_map}")
