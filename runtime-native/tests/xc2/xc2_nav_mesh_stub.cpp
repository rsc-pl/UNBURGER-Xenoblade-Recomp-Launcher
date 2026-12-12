// SPDX-License-Identifier: GPL-3.0-or-later
// Stand-ins for the XC2 NavMesh loader in the nav-overlay consumer test. make_picker_callbacks()
// turns nav_strings() into PickerStrings and never calls the mesh, so the test does not need the
// player's map archives, a background worker or a guest process.
#include "xc2_nav_mesh.h"

namespace xc2::nav {

void mesh_init(const std::string&) {}
void mesh_shutdown() {}
void mesh_update_and_get(const std::string&, NavVec3, NavVec3, PathResult& out) { out = PathResult{}; }
bool mesh_get_map_landmarks(const std::string&, std::vector<LvbLandmark>&) { return false; }
bool mesh_get_offmap_landmarks(const std::string&, std::vector<OffMapLandmark>&) { return false; }
bool mesh_find_offmap_npc_pos(const std::string&, uint32_t, NavVec3&) { return false; }

}  // namespace xc2::nav
