// SPDX-License-Identifier: GPL-3.0-or-later
// The graphics-shell boundary for a build without one (NXRT_BUILD_GFX=OFF, NXRT_WITH_GFX undefined).
//
// A few core files call into src/gfx unconditionally because the call sites are shared with the shell build:
// switch2.cpp notes the HDR layer luminance, movie_vdec.cpp paces film decoding against the GPU serial, and
// video_codec.cpp marks the frames it just wrote. With no shell there is no GPU, no presentation and no texture
// registry, so those calls have a no-op headless implementation here instead of a link error: nothing is in flight,
// the serial is 0 and no texture can become CPU-dirty. Not a stand-in for the real back end (nvn_gpu.cpp /
// nvn_texture_registry.cpp / extras/extras_state.cpp, compiled by cmake/gfx.cmake); it only occupies the
// boundary when that library is not part of the build.
#ifndef NXRT_WITH_GFX

#include <cstdint>

#include "nxrt/extras.h"

namespace nxrt::nvn::be {
namespace gpu {

// The declarations the media files make (movie_vdec.cpp) plus the texture-registry half (video_codec.cpp).
uint64_t last_serial() { return 0; }
bool serial_done(uint64_t) { return true; }   // nothing was submitted, so every serial has completed

}  // namespace gpu

void textures_cpu_wrote(const void*, uint64_t) {}   // no texture registry: no storage to mark dirty
void film_texture_begin_film() {}                   // no registry: no set of textures to watch

}  // namespace nxrt::nvn::be

namespace nxrt::extras {

void hdr_note_layer_luminance(bool, unsigned, unsigned) {}   // no window and no HDR swap chain to describe

}  // namespace nxrt::extras

#endif  // !NXRT_WITH_GFX
