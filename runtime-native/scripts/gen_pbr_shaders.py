# Compiles the PBR and lighting compute shaders (GLSL -> SPIR-V) with glslc, validates each with spirv-val,
# and writes src/gfx/extras/pbr_shaders.inc (uint32 arrays).
# Run: python -I scripts/gen_pbr_shaders.py   (exit 1 and no .inc written if any shader fails to compile or validate)
import os, shutil, struct, subprocess, sys, tempfile

root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
out_path = os.path.join(root, "src", "gfx", "extras", "pbr_shaders.inc")


def tool(env, name):
    if os.environ.get(env):
        return os.environ[env]
    sdk = os.path.join(r"C:\VulkanSDK\1.4.363.0\Bin", name + ".exe")
    if os.path.exists(sdk):
        return sdk
    found = shutil.which(name)
    if not found:
        sys.stderr.write("%s not found (set %s)\n" % (name, env))
        sys.exit(1)
    return found


DEPTH_LINEARIZE_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_depth;
layout(set = 0, binding = 1, r32f) writeonly uniform image2D u_lin_depth;

layout(push_constant) uniform Push {
    vec4 inv_size;     // x: 1/w, y: 1/h, z: w, w: h
    vec4 proj_zw;      // x: p22, y: p23, z: p32, w: zsgn
    vec4 zmap;         // x: scale (1 or 2), y: bias (0 or -1), z: has_proj (1 or 0), w: rev_z (1 or 0)
    vec4 fallback_nf;  // x: near, y: far, z: 0, w: 0
} pc;

void main() {
    ivec2 p = ivec2(gl_GlobalInvocationID.xy);
    if (p.x >= int(pc.inv_size.z) || p.y >= int(pc.inv_size.w)) return;
    float d = texelFetch(u_depth, p, 0).r;
    float dist = 10000.0;
    if (pc.zmap.z > 0.5) {
        float ndc_z = d * pc.zmap.x + pc.zmap.y;
        float denom = ndc_z * pc.proj_zw.z - pc.proj_zw.x;
        if (abs(denom) > 1e-7) {
            float vz = pc.proj_zw.y / denom;
            dist = clamp(pc.proj_zw.w * vz, 0.01, 50000.0);
        }
    } else {
        float n = pc.fallback_nf.x;
        float f = pc.fallback_nf.y;
        float z = pc.zmap.w > 0.5 ? (1.0 - d) : d;
        dist = (n * f) / max(f - z * (f - n), 1e-6);
    }
    imageStore(u_lin_depth, p, vec4(dist, 0.0, 0.0, 0.0));
}
"""

PREP_HALF_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_scene;
layout(set = 0, binding = 1) uniform sampler2D u_lin_depth;
layout(set = 0, binding = 2, rgba16f) writeonly uniform image2D u_radiance_half;
layout(set = 0, binding = 3, r32f) writeonly uniform image2D u_lin_depth_half;

layout(push_constant) uniform Push {
    vec4 dims;    // x: half_w, y: half_h, z: 1/half_w, w: 1/half_h
    vec4 params;  // x: firefly_clamp, yzw: unused
} pc;

void main() {
    ivec2 hp = ivec2(gl_GlobalInvocationID.xy);
    if (hp.x >= int(pc.dims.x) || hp.y >= int(pc.dims.y)) return;

    vec2 uv = (vec2(hp) + 0.5) * pc.dims.zw;
    vec3 c = textureLod(u_scene, uv, 0.0).rgb;
    if (any(isnan(c)) || any(isinf(c))) c = vec3(0.0);
    c = max(c, vec3(0.0));
    float max_lum = max(pc.params.x, 1.0);
    float max_c = max(max(c.r, c.g), c.b);
    if (max_c > max_lum) c *= (max_lum / max_c);
    imageStore(u_radiance_half, hp, vec4(c, 1.0));

    float z = textureLod(u_lin_depth, uv, 0.0).r;
    imageStore(u_lin_depth_half, hp, vec4(z, 0.0, 0.0, 0.0));
}
"""

SKY_PROBE_COMP = r"""#version 450
layout(local_size_x = 16, local_size_y = 16) in;

layout(set = 0, binding = 0) uniform sampler2D u_radiance_half;
layout(set = 0, binding = 1) uniform sampler2D u_lin_depth_half;
layout(set = 0, binding = 2) uniform sampler2D u_sky_probe_prev;
layout(set = 0, binding = 3) uniform sampler2D u_late_depth;
layout(set = 0, binding = 4, rgba32f) writeonly uniform image2D u_sky_probe_curr;

layout(push_constant) uniform Push {
    vec4 dims;        // x: half_w, y: half_h, z: 1/half_w, w: 1/half_h
    vec4 proj_xy;     // x: |p32|/p00, y: |p32|/|p11|, z: jit_x, w: jit_y
    vec4 inv_v_row0;  // xyz: row 0 of inv(view) rotation
    vec4 inv_v_row1;  // xyz: row 1 of inv(view) rotation
    vec4 inv_v_row2;  // xyz: row 2 of inv(view) rotation
    vec4 params;      // x: reset_probe, y: smooth_alpha, z: cam_valid, w: unused
    vec4 inv_v_trans; // xyz: camera world pos, w: valid
    vec4 late_depth;  // rational depth transform, all zero when unavailable
} pc;

shared vec4 s_zen[256];
shared vec4 s_hor[256];
shared vec4 s_gnd[256];
shared vec4 s_sun[256];
shared vec4 s_sea_y[256];
shared vec4 s_sea_c[256];

vec3 uv_to_view(vec2 uv, float dist) {
    vec2 ndc = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    return vec3((ndc.x - pc.proj_xy.z) * dist * pc.proj_xy.x,
                (ndc.y - pc.proj_xy.w) * dist * pc.proj_xy.y,
                -dist);
}

void main() {
    uint tid = gl_LocalInvocationID.y * 16u + gl_LocalInvocationID.x;
    vec2 uv = (vec2(gl_LocalInvocationID.xy) + 0.5) / 16.0;

    float z = textureLod(u_lin_depth_half, uv, 0.0).r;
    vec3 c = textureLod(u_radiance_half, uv, 0.0).rgb;

    vec3 dir_vs = normalize(uv_to_view(uv, 1.0));
    vec3 dir_ws = (pc.params.z > 0.5)
        ? normalize(vec3(dot(pc.inv_v_row0.xyz, dir_vs),
                         dot(pc.inv_v_row1.xyz, dir_vs),
                         dot(pc.inv_v_row2.xyz, dir_vs)))
        : dir_vs;

    vec4 zen = vec4(0.0);
    vec4 hor = vec4(0.0);
    vec4 gnd = vec4(0.0);
    vec4 sun = vec4(0.0);

    if (z > 1800.0) {
        if (dir_ws.y > 0.30) {
            zen = vec4(c, 1.0);
        } else if (dir_ws.y > -0.15) {
            hor = vec4(c, 1.0);
        }
        float luma = dot(c, vec3(0.2126, 0.7152, 0.0722));
        float sw = pow(clamp(luma, 0.001, 6.0), 4.0) * smoothstep(-0.05, 0.10, dir_ws.y);
        sun = vec4(dir_ws * sw, sw);
    } else if (z > 0.05) {
        gnd = vec4(c, 1.0);
    }

    vec4 sea_y = vec4(0.0);
    vec4 sea_c = vec4(0.0);
    if (pc.late_depth.x != 0.0 && pc.params.z > 0.5 && pc.inv_v_trans.w > 0.5) {
        float ld = textureLod(u_late_depth, uv, 0.0).r;
        float denom = ld * pc.late_depth.y + pc.late_depth.z;
        float vz = (abs(denom) > 1e-7) ? (pc.late_depth.x / denom) : -1.0;
        bool is_sea = (vz > 2.0 && vz < 1800.0) && (z <= 0.01 || vz + max(0.02, z * 0.002) < z);
        if (is_sea) {
            vec3 p_vs = uv_to_view(uv, vz);
            float wy = pc.inv_v_trans.y + dot(pc.inv_v_row1.xyz, p_vs);
            float wt = 1.0 / (1.0 + vz * 0.003);
            sea_y = vec4(wy * wt, wt, 0.0, 1.0);
            sea_c = vec4(max(c, vec3(0.0)) * wt, wt);
        }
    }

    s_zen[tid] = zen;
    s_hor[tid] = hor;
    s_gnd[tid] = gnd;
    s_sun[tid] = sun;
    s_sea_y[tid] = sea_y;
    s_sea_c[tid] = sea_c;
    barrier();

    if (tid == 0u) {
        vec4 z_acc = vec4(0.0), h_acc = vec4(0.0), g_acc = vec4(0.0), s_acc = vec4(0.0);
        vec4 sy_acc = vec4(0.0), sc_acc = vec4(0.0);
        for (uint i = 0u; i < 256u; ++i) {
            z_acc += s_zen[i];
            h_acc += s_hor[i];
            g_acc += s_gnd[i];
            s_acc += s_sun[i];
            sy_acc += s_sea_y[i];
            sc_acc += s_sea_c[i];
        }

        bool rst = pc.params.x > 0.5;
        vec4 p_zen = texelFetch(u_sky_probe_prev, ivec2(0, 0), 0);
        vec4 p_hor = texelFetch(u_sky_probe_prev, ivec2(1, 0), 0);
        vec4 p_gnd = texelFetch(u_sky_probe_prev, ivec2(2, 0), 0);
        vec4 p_sun = texelFetch(u_sky_probe_prev, ivec2(3, 0), 0);
        vec4 p_sea_y = texelFetch(u_sky_probe_prev, ivec2(4, 0), 0);
        vec4 p_sea_c = texelFetch(u_sky_probe_prev, ivec2(5, 0), 0);

        vec3 def_zen = vec3(0.25, 0.45, 0.85);
        vec3 def_hor = vec3(0.65, 0.75, 0.88);
        vec3 def_gnd = vec3(0.18, 0.20, 0.16);
        vec3 def_sun = normalize(vec3(0.45, 0.72, 0.52));

        vec3 b_zen = rst ? def_zen : p_zen.rgb;
        vec3 b_hor = rst ? def_hor : p_hor.rgb;
        vec3 b_gnd = rst ? def_gnd : p_gnd.rgb;
        vec3 b_sun = rst ? def_sun : (length(p_sun.xyz) > 0.1 ? normalize(p_sun.xyz) : def_sun);
        float b_lum = rst ? 0.5 : p_sun.w;

        float a = rst ? 1.0 : clamp(pc.params.y, 0.01, 1.0);
        float sky_cnt = z_acc.w + h_acc.w;
        float sky_frac = clamp(sky_cnt / 256.0, 0.0, 1.0);

        vec3 out_hor = (h_acc.w > 0.5) ? mix(b_hor, h_acc.rgb / h_acc.w, a)
                                       : ((z_acc.w > 0.5 && rst) ? (z_acc.rgb / z_acc.w) : b_hor);
        vec3 out_zen = (z_acc.w > 0.5) ? mix(b_zen, z_acc.rgb / z_acc.w, a)
                                       : ((h_acc.w > 0.5 && rst) ? out_hor : b_zen);
        vec3 out_gnd = (g_acc.w > 0.5) ? mix(b_gnd, g_acc.rgb / g_acc.w, a) : b_gnd;

        vec3 out_sun = b_sun;
        float out_lum = b_lum;
        if (sky_cnt > 0.5 && s_acc.w > 1e-4 && length(s_acc.xyz) > 1e-4) {
            vec3 cand_dir = normalize(s_acc.xyz);
            out_sun = normalize(mix(b_sun, cand_dir, clamp(a * (0.4 + sky_frac * 2.0), 0.02, 1.0)));
            float cand_lum = clamp(pow(s_acc.w / max(sky_cnt, 1.0), 0.25), 0.0, 4.0);
            out_lum = mix(b_lum, cand_lum, a);
        }

        float out_sea_y = (rst || p_sea_y.y < 0.5) ? 0.0 : p_sea_y.x;
        float out_sea_v = (rst || pc.late_depth.x == 0.0) ? 0.0 : p_sea_y.y;
        vec3 out_sea_c = (rst || p_sea_c.w < 0.5) ? out_hor : p_sea_c.rgb;
        if (sy_acc.w >= 3.0 && sy_acc.y > 1e-4) {
            float cand_y = sy_acc.x / sy_acc.y;
            vec3 cand_c = sc_acc.rgb / max(sc_acc.w, 1e-4);
            float sa = (rst || p_sea_y.y < 0.5) ? 1.0 : 0.14;
            out_sea_y = mix(out_sea_y, cand_y, sa);
            out_sea_c = mix(out_sea_c, cand_c, sa);
            out_sea_v = 1.0;
        }

        imageStore(u_sky_probe_curr, ivec2(0, 0), vec4(out_zen, sky_frac));
        imageStore(u_sky_probe_curr, ivec2(1, 0), vec4(out_hor, 1.0));
        imageStore(u_sky_probe_curr, ivec2(2, 0), vec4(out_gnd, 1.0));
        imageStore(u_sky_probe_curr, ivec2(3, 0), vec4(out_sun, out_lum));
        imageStore(u_sky_probe_curr, ivec2(4, 0), vec4(out_sea_y, out_sea_v, 0.0, 0.0));
        imageStore(u_sky_probe_curr, ivec2(5, 0), vec4(out_sea_c, out_sea_v));
    }
}
"""

SSGI_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_lin_depth;
layout(set = 0, binding = 1) uniform sampler2D u_gbuf_nom;
layout(set = 0, binding = 2) uniform sampler2D u_gbuf_etc;
layout(set = 0, binding = 3) uniform sampler2D u_radiance_half;
layout(set = 0, binding = 4, rgba16f) writeonly uniform image2D u_gi_raw;

layout(push_constant) uniform Push {
    vec4 dims;     // x: half_w, y: half_h, z: 1/half_w, w: 1/half_h
    vec4 proj_xy;  // x: |p32|/p00, y: |p32|/|p11|, z: jit_x, w: jit_y
    vec4 params0;  // x: radius, y: falloff_mul, z: frame_idx, w: temporal_on
    vec4 params1;  // x: ssgi_enable, y: gi_radius_mul, z: flip_nom_y, w: emissive_boost
} pc;

const float PI = 3.14159265359;

float ign(vec2 p, float frame) {
    vec2 pf = p + vec2(frame * 5.588238, frame * 5.588238);
    return fract(52.9829189 * fract(dot(pf, vec2(0.06711056, 0.00583715))));
}

vec3 uv_to_view(vec2 uv, float dist) {
    vec2 ndc = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    return vec3((ndc.x - pc.proj_xy.z) * dist * pc.proj_xy.x,
                (ndc.y - pc.proj_xy.w) * dist * pc.proj_xy.y,
                -dist);
}

vec3 unpack_normal(vec2 g) {
    float nx = g.x * 2.0 - 1.0;
    float ny = g.y * 2.0 - 1.0;
    if (pc.params1.z > 0.5) ny = -ny;
    float nz = sqrt(max(1.0 - nx * nx - ny * ny, 0.0));
    return normalize(vec3(nx, ny, nz));
}

void main() {
    ivec2 hp = ivec2(gl_GlobalInvocationID.xy);
    if (hp.x >= int(pc.dims.x) || hp.y >= int(pc.dims.y)) return;

    vec2 uv = (vec2(hp) + 0.5) * pc.dims.zw;
    float center_z = textureLod(u_lin_depth, uv, 0.0).r;
    if (center_z <= 0.01 || center_z > 2000.0) {
        imageStore(u_gi_raw, hp, vec4(0.0, 0.0, 0.0, 1.0));
        return;
    }

    vec4 etc = textureLod(u_gbuf_etc, uv, 0.0);
    vec2 nom_rg = textureLod(u_gbuf_nom, uv, 0.0).rg;
    uint mat_id = uint(etc.a * 255.0 + 0.1) & 3u;
    if ((mat_id == 0u && center_z > 120.0) || (nom_rg.x + nom_rg.y) < 0.002) {
        imageStore(u_gi_raw, hp, vec4(0.0, 0.0, 0.0, 1.0));
        return;
    }

    vec3 view_pos = uv_to_view(uv, center_z);
    vec3 view_dir = normalize(-view_pos);
    vec3 normal_vs = unpack_normal(nom_rg);

    float radius = max(pc.params0.x, 0.1);
    float screen_radius_px = (radius / max(center_z * pc.proj_xy.x, 0.01)) * 0.5 * pc.dims.x;
    if (screen_radius_px < 1.5) {
        imageStore(u_gi_raw, hp, vec4(0.0, 0.0, 0.0, 1.0));
        return;
    }
    bool do_gi = pc.params1.x > 0.5;
    float march_radius_px = do_gi ? min(screen_radius_px * 1.4, 136.0) : min(screen_radius_px, 96.0);

    float rot_f = (pc.params0.w > 0.5) ? pc.params0.z : 0.0;
    float noise_slice = ign(vec2(hp), rot_f);
    float noise_step = ign(vec2(hp) + vec2(17.0, 31.0), rot_f);

    const int kSlices = 4;
    const int kSteps = 6;
    float vis_sum = 0.0;
    vec3 gi_sum = vec3(0.0);
    float falloff_range = radius * max(pc.params0.y, 0.2);
    float falloff_from = radius * 0.35;
    float gi_max_d = radius * max(pc.params1.y, 1.0);

    for (int s = 0; s < kSlices; ++s) {
        float phi = (float(s) + noise_slice) * (PI / float(kSlices));
        vec2 omega = vec2(cos(phi), sin(phi));
        vec3 dir_vs = vec3(omega.x, omega.y, 0.0);
        vec3 ortho_dir = dir_vs - dot(dir_vs, view_dir) * view_dir;
        vec3 axis = normalize(cross(view_dir, ortho_dir));
        vec3 proj_n = normal_vs - axis * dot(normal_vs, axis);
        float proj_n_len = length(proj_n);
        float sign_n = sign(dot(ortho_dir, proj_n));
        float cos_n = clamp(dot(proj_n, view_dir) / max(proj_n_len, 1e-5), -1.0, 1.0);
        float n_angle = sign_n * acos(cos_n);

        float max_h[2];
        max_h[0] = n_angle - PI * 0.5;
        max_h[1] = n_angle + PI * 0.5;
        float h0 = cos(max_h[0]);
        float h1 = cos(max_h[1]);

        for (int side = 0; side < 2; ++side) {
            float dir_sign = (side == 0) ? 1.0 : -1.0;
            float c_horizon = -1.0;
            float gi_horizon = -1.0;
            vec2 step_uv = vec2(omega.x, -omega.y) * dir_sign * pc.dims.zw;

            for (int i = 0; i < kSteps; ++i) {
                float t = (float(i) + noise_step) / float(kSteps);
                t = t * t;
                vec2 sample_uv = uv + step_uv * (1.2 + t * march_radius_px);
                if (any(lessThan(sample_uv, vec2(0.0))) || any(greaterThan(sample_uv, vec2(1.0)))) continue;

                float sz = textureLod(u_lin_depth, sample_uv, 0.0).r;
                vec3 s_pos = uv_to_view(sample_uv, sz);
                vec3 delta = s_pos - view_pos;
                float d_len = length(delta);
                if (d_len < 1e-4) continue;

                float sh_raw = dot(delta, view_dir) / d_len;
                float weight = clamp((falloff_from + falloff_range - d_len) / max(falloff_range, 1e-4), 0.0, 1.0);
                if (d_len > radius * 1.35) weight = 0.0;
                float sh = mix(-1.0, sh_raw, weight);
                c_horizon = max(c_horizon, sh);

                if (do_gi && sz > 0.01 && sz < 1500.0 && d_len < gi_max_d && sh_raw > gi_horizon) {
                    vec3 dir = delta / d_len;
                    float cos_in = max(dot(normal_vs, dir), 0.0);
                    if (cos_in > 1e-4) {
                        vec3 s_nom = unpack_normal(textureLod(u_gbuf_nom, sample_uv, 0.0).rg);
                        float cos_out = clamp(dot(s_nom, -dir) * 0.65 + 0.35, 0.0, 1.0);
                        float d_h = max(sh_raw - max(gi_horizon, -0.25), 0.0);
                        vec3 s_rad = textureLod(u_radiance_half, sample_uv, 0.0).rgb;
                        if (pc.params1.w > 0.001) {
                            float r_peak = max(s_rad.r, max(s_rad.g, s_rad.b));
                            float r_min = min(s_rad.r, min(s_rad.g, s_rad.b));
                            float r_sat = (r_peak - r_min) / max(r_peak, 1e-4);
                            float em_w = smoothstep(0.22, 0.95, r_peak) * mix(0.65, 1.65, smoothstep(0.12, 0.50, r_sat));
                            s_rad = min(s_rad * (1.0 + em_w * pc.params1.w * 3.0), vec3(12.0));
                        }
                        float dist_att = 1.0 / (1.0 + d_len * d_len * 0.12);
                        float gi_w = clamp((gi_max_d - d_len) / max(gi_max_d * 0.4, 0.1), 0.0, 1.0);
                        gi_sum += s_rad * (cos_in * cos_out * d_h * gi_w * dist_att);
                    }
                    gi_horizon = sh_raw;
                }
            }

            float h_angle = acos(clamp(c_horizon, -1.0, 1.0));
            if (side == 0) {
                h1 = n_angle + clamp(h_angle - n_angle, -PI * 0.5, PI * 0.5);
            } else {
                h0 = n_angle + clamp(-h_angle - n_angle, -PI * 0.5, PI * 0.5);
            }
        }

        float arc0 = (cos_n + 2.0 * h0 * sin(n_angle) - cos(2.0 * h0 - n_angle)) * 0.25;
        float arc1 = (cos_n + 2.0 * h1 * sin(n_angle) - cos(2.0 * h1 - n_angle)) * 0.25;
        float slice_vis = proj_n_len * (arc0 + arc1);
        vis_sum += clamp(slice_vis, 0.0, 1.0);
    }

    float ao = clamp(vis_sum / float(kSlices), 0.0, 1.0);
    float dist_fade = (1.0 - smoothstep(350.0, 1400.0, center_z)) * smoothstep(1.5, 4.5, screen_radius_px);
    ao = mix(1.0, ao, dist_fade);
    vec3 gi_rgb = do_gi ? (gi_sum * (2.2 / float(kSlices)) * dist_fade) : vec3(0.0);
    imageStore(u_gi_raw, hp, vec4(gi_rgb, ao));
}
"""

CONTACT_SHADOWS_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_lin_depth;
layout(set = 0, binding = 1) uniform sampler2D u_gbuf_nom;
layout(set = 0, binding = 2) uniform sampler2D u_gbuf_etc;
layout(set = 0, binding = 3) uniform sampler2D u_sky_probe;
layout(set = 0, binding = 4, r16f) writeonly uniform image2D u_shadow_raw;

layout(set = 0, binding = 5, std140) uniform CsLightsUbo {
    vec4 dims;
    vec4 proj_xy;
    vec4 inv_v_row0;
    vec4 inv_v_row1;
    vec4 inv_v_row2;
    vec4 inv_v_trans;
    vec4 manual_sun_ws;
    vec4 engine_sun_dir;
    vec4 engine_sun_col;
    vec4 engine_amb_col;
    vec4 engine_char_dir;
    vec4 pt_pos_rad[8];
    vec4 pt_col_int[8];
    vec4 cfg0;
    vec4 cfg1;
    vec4 cfg2;
    vec4 cfg3;
    vec4 cfg4;
    vec4 cfg5;
    vec4 cfg6;
    vec4 cfg7;
    vec4 cfg8;
    vec4 cfg9;             // x: char_shadow_weight, y: char_armor_spec, z: cs_full_res, w: moon_strength
    vec4 cfg10;            // x: relink_char_light_couple, y: macro_variation, z: micro_normal_strength, w: delight_strength
    vec4 cfg11;            // x: atmo_height_fog, y: crystal_refract_strength, z: volumetric_strength, w: froxel_active
} cs_ubo;

layout(push_constant) uniform Push {
    vec4 dims;          // x: half_w, y: half_h, z: 1/half_w, w: 1/half_h
    vec4 proj_xy;       // x: |p32|/p00, y: |p32|/|p11|, z: jit_x, w: jit_y
    vec4 light_dir_vs;  // xyz: normalized manual/engine view-space dir toward light, or point pos_vs when params.w > 2.5; w: ray_len
    vec4 v_row0;        // xyz: view rotation row 0, w: cam_valid
    vec4 v_row1;        // xyz: view rotation row 1, w: point_light_radius (when params.w > 2.5)
    vec4 v_row2;        // xyz: view rotation row 2
    vec4 params;        // x: thickness, y: frame_idx, z: flip_nom_y, w: mode (0=manual, 1=sky_probe, 2=engine_dir, 3=engine_pt)
} pc;

float ign(vec2 p, float frame) {
    vec2 pf = p + vec2(frame * 5.588238, frame * 5.588238);
    return fract(52.9829189 * fract(dot(pf, vec2(0.06711056, 0.00583715))));
}

vec3 uv_to_view(vec2 uv, float dist) {
    vec2 ndc = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    return vec3((ndc.x - pc.proj_xy.z) * dist * pc.proj_xy.x,
                (ndc.y - pc.proj_xy.w) * dist * pc.proj_xy.y,
                -dist);
}

vec2 view_to_uv(vec3 vpos) {
    float dist = max(-vpos.z, 0.01);
    float ndc_x = vpos.x / (dist * pc.proj_xy.x) + pc.proj_xy.z;
    float ndc_y = vpos.y / (dist * pc.proj_xy.y) + pc.proj_xy.w;
    return vec2(ndc_x * 0.5 + 0.5, 0.5 - ndc_y * 0.5);
}

vec3 unpack_normal(vec2 g) {
    float nx = g.x * 2.0 - 1.0;
    float ny = g.y * 2.0 - 1.0;
    if (pc.params.z > 0.5) ny = -ny;
    float nz = sqrt(max(1.0 - nx * nx - ny * ny, 0.0));
    return normalize(vec3(nx, ny, nz));
}

vec3 vs_to_ws_vec_cs(vec3 v) {
    if (cs_ubo.inv_v_row0.w < 0.5) return v;
    return vec3(dot(cs_ubo.inv_v_row0.xyz, v),
                dot(cs_ubo.inv_v_row1.xyz, v),
                dot(cs_ubo.inv_v_row2.xyz, v));
}

vec3 ws_to_vs_vec_cs(vec3 v) {
    if (pc.v_row0.w < 0.5) return v;
    return vec3(dot(pc.v_row0.xyz, v),
                dot(pc.v_row1.xyz, v),
                dot(pc.v_row2.xyz, v));
}

void main() {
    ivec2 hp = ivec2(gl_GlobalInvocationID.xy);
    if (hp.x >= int(pc.dims.x) || hp.y >= int(pc.dims.y)) return;

    vec2 uv = (vec2(hp) + 0.5) * pc.dims.zw;
    float center_z = textureLod(u_lin_depth, uv, 0.0).r;
    if (center_z <= 0.01 || center_z > 1500.0) {
        imageStore(u_shadow_raw, hp, vec4(1.0, 0.0, 0.0, 0.0));
        return;
    }

    uint mat_id = uint(textureLod(u_gbuf_etc, uv, 0.0).a * 255.0 + 0.1) & 3u;
    if (mat_id == 0u && center_z > 120.0) {
        imageStore(u_shadow_raw, hp, vec4(1.0, 0.0, 0.0, 0.0));
        return;
    }

    vec3 normal_vs = unpack_normal(textureLod(u_gbuf_nom, uv, 0.0).rg);
    vec3 view_pos = uv_to_view(uv, center_z);
    vec3 ldir = normalize(pc.light_dir_vs.xyz);
    float pt_fade = 1.0;
    float max_pt_dist = 1e6;
    bool is_night_pt = false;
    bool is_night_moon = false;
    if (pc.params.w > 2.5) {
        float pt_night_w = 1.0 - smoothstep(0.0, 0.15, clamp(cs_ubo.engine_sun_dir.w, 0.0, 1.0));
        if (pt_night_w <= 0.001) {
            imageStore(u_shadow_raw, hp, vec4(1.0, 0.0, 0.0, 0.0));
            return;
        }
        int n_pts = (cs_ubo.inv_v_trans.w > 0.5) ? clamp(int(cs_ubo.engine_char_dir.w + 0.5), 0, 8) : 0;
        if (n_pts > 0) {
            vec3 world_pos = cs_ubo.inv_v_trans.xyz + vs_to_ws_vec_cs(view_pos);
            vec3 N_ws = normalize(vs_to_ws_vec_cs(normal_vs));
            float best_score = 0.0;
            vec3 best_to_l_ws = vec3(0.0, 1.0, 0.0);
            float best_dist = 1.0;
            float best_rad = 1.0;
            for (int i = 0; i < n_pts; ++i) {
                vec3 to_l = cs_ubo.pt_pos_rad[i].xyz - world_pos;
                float dist2 = dot(to_l, to_l);
                float rad = max(cs_ubo.pt_pos_rad[i].w, 0.25);
                if (rad > 45.0 && cs_ubo.pt_col_int[i].w < 0.15) continue;
                if (dist2 >= rad * rad || dist2 <= 1e-5) continue;
                vec3 L_ws = to_l * inversesqrt(dist2);
                float nl = dot(N_ws, L_ws);
                if (nl <= 0.02) continue;
                float d = sqrt(dist2);
                float ratio = d / rad;
                float r2 = ratio * ratio;
                float win = clamp(1.0 - r2 * r2, 0.0, 1.0);
                float att = (win * win) / (1.0 + dist2 / max(rad * rad * 0.22, 1.0));
                float sc = cs_ubo.pt_col_int[i].w * att * nl;
                if (sc > best_score) {
                    best_score = sc;
                    best_to_l_ws = to_l;
                    best_dist = d;
                    best_rad = rad;
                }
            }
            if (best_score > 0.008) {
                is_night_pt = true;
                ldir = normalize(ws_to_vs_vec_cs(best_to_l_ws));
                max_pt_dist = best_dist;
                pt_fade = (1.0 - smoothstep(best_rad * 0.72, best_rad, best_dist)) * pt_night_w;
            } else if (cs_ubo.cfg9.w > 0.001 && cs_ubo.engine_sun_dir.y > 0.08) {
                is_night_moon = true;
                ldir = normalize(ws_to_vs_vec_cs(cs_ubo.engine_sun_dir.xyz));
                max_pt_dist = 1e6;
                pt_fade = pt_night_w * clamp(cs_ubo.cfg9.w * 0.85, 0.0, 0.78) * smoothstep(0.08, 0.22, cs_ubo.engine_sun_dir.y);
            } else {
                imageStore(u_shadow_raw, hp, vec4(1.0, 0.0, 0.0, 0.0));
                return;
            }
        } else if (cs_ubo.cfg9.w > 0.001 && cs_ubo.engine_sun_dir.y > 0.08) {
            is_night_moon = true;
            ldir = normalize(ws_to_vs_vec_cs(cs_ubo.engine_sun_dir.xyz));
            max_pt_dist = 1e6;
            pt_fade = pt_night_w * clamp(cs_ubo.cfg9.w * 0.85, 0.0, 0.78) * smoothstep(0.08, 0.22, cs_ubo.engine_sun_dir.y);
        } else {
            imageStore(u_shadow_raw, hp, vec4(1.0, 0.0, 0.0, 0.0));
            return;
        }
    } else if (pc.params.w > 1.5) {
        ldir = normalize(pc.light_dir_vs.xyz);
        pt_fade = smoothstep(0.15, 0.65, clamp(cs_ubo.engine_sun_dir.w, 0.0, 1.0));
        if (pt_fade <= 0.001) {
            imageStore(u_shadow_raw, hp, vec4(1.0, 0.0, 0.0, 0.0));
            return;
        }
    } else if (pc.params.w > 0.5) {
        vec4 sp = texelFetch(u_sky_probe, ivec2(3, 0), 0);
        vec3 virtual_vs = normalize(vec3(0.28, 0.86, 0.42));
        if (sp.w > 0.15 && length(sp.xyz) > 0.5) {
            vec3 sun_ws = normalize(sp.xyz);
            vec3 auto_vs = (pc.v_row0.w > 0.5)
                ? vec3(dot(pc.v_row0.xyz, sun_ws), dot(pc.v_row1.xyz, sun_ws), dot(pc.v_row2.xyz, sun_ws))
                : sun_ws;
            if (length(auto_vs) > 0.5) {
                float sun_w = smoothstep(0.15, 0.28, sp.w);
                ldir = normalize(mix(virtual_vs, normalize(auto_vs), sun_w));
            } else {
                ldir = virtual_vs;
            }
        } else {
            ldir = virtual_vs;
        }
    }

    float n_dot_l = dot(normal_vs, ldir);
    if (n_dot_l <= 0.01) {
        imageStore(u_shadow_raw, hp, vec4(1.0, 0.0, 0.0, 0.0));
        return;
    }

    vec3 ray_start = view_pos + normal_vs * (0.012 * clamp(center_z * 0.1, 0.2, 3.5));
    vec2 end_uv = view_to_uv(ray_start + ldir * max(center_z * 0.25, 0.5));
    vec2 screen_delta = end_uv - uv;
    float screen_len = length(screen_delta);
    if (screen_len < 1e-5) {
        imageStore(u_shadow_raw, hp, vec4(1.0, 0.0, 0.0, 0.0));
        return;
    }

    float world_ray_len = is_night_pt
        ? min(clamp(max(3.2, pc.light_dir_vs.w * center_z * 4.5), 3.2, 6.5), max_pt_dist)
        : (is_night_moon
            ? clamp(max(2.6, pc.light_dir_vs.w * center_z * 3.2), 2.6, 7.0)
            : min(clamp(pc.light_dir_vs.w * center_z * 1.35, 0.12, 8.0), max_pt_dist));
    int n_steps = is_night_pt ? 32 : (is_night_moon ? 28 : 24);
    float jitter = ign(vec2(hp), 0.0);
    float max_occ = 0.0;
    float base_thick = max(pc.params.x, 0.02);

    for (int i = 0; i < n_steps; ++i) {
        float u = (float(i) + 0.25 + 0.75 * jitter) / float(n_steps);
        float t = (is_night_pt || is_night_moon) ? (u * (0.60 + 0.40 * u)) : (u * (0.45 + 0.55 * u));
        vec3 sample_pos_vs = ray_start + ldir * (t * world_ray_len);
        float ray_dist = -sample_pos_vs.z;
        if (ray_dist <= 0.01) break;

        vec2 suv = view_to_uv(sample_pos_vs);
        if (any(lessThan(suv, vec2(0.002))) || any(greaterThan(suv, vec2(0.998)))) break;

        float scene_dist = textureLod(u_lin_depth, suv, 0.0).r;
        float depth_diff = ray_dist - scene_dist;
        float seg_thick = mix(0.35, is_night_pt ? 2.0 : 1.8, smoothstep(0.06, 0.28, t));
        float thickness = (is_night_pt || is_night_moon)
            ? (base_thick * (0.35 + 0.06 * ray_dist) * seg_thick)
            : (base_thick * (0.30 + 0.055 * ray_dist) * (0.65 + 0.60 * t));
        float min_bias = (0.010 + 0.0022 * ray_dist) * (1.0 + 0.6 * (1.0 - n_dot_l));
        if (depth_diff > min_bias && depth_diff < thickness) {
            float edge = 1.0 - smoothstep(0.78, 1.0, t);
            float soft_in = smoothstep(min_bias, min_bias + 0.035, depth_diff);
            float soft_out = 1.0 - smoothstep(thickness * ((is_night_pt || is_night_moon) ? 0.65 : 0.55), thickness, depth_diff);
            max_occ = max(max_occ, soft_in * soft_out * edge);
        }
    }

    float n_fade = smoothstep(0.01, 0.18, n_dot_l);
    float dist_fade = 1.0 - smoothstep(180.0, 900.0, center_z);
    float vis = 1.0 - clamp(max_occ * n_fade * dist_fade * pt_fade, 0.0, 1.0);
    imageStore(u_shadow_raw, hp, vec4(vis, 0.0, 0.0, 0.0));
}
"""

COMP_UBO_BODY = r"""    vec4 dims;             // x: w, y: h, z: 1/w, w: 1/h
    vec4 proj_xy;          // x: |p32|/p00, y: |p32|/|p11|, z: jit_x, w: jit_y
    vec4 inv_v_row0;       // xyz: row 0 of inv(view) rotation, w: cam_valid
    vec4 inv_v_row1;       // xyz: row 1 of inv(view) rotation
    vec4 inv_v_row2;       // xyz: row 2 of inv(view) rotation
    vec4 inv_v_trans;      // xyz: camera world pos, w: inv_v_trans valid
    vec4 manual_sun_ws;    // xyz: normalized manual sun world dir, w: auto_sun
    vec4 engine_sun_dir;   // xyz: engine sun dir (toward sun), w: smoothed sun_weight [0, 1]
    vec4 engine_sun_col;   // rgb: engine sun color, a: sun_intensity
    vec4 engine_amb_col;   // rgb: engine ambient color, a: snapshot_valid
    vec4 engine_char_dir;  // xyz: engine char/toon key dir, w: point_light_count
    vec4 pt_pos_rad[8];    // xyz: world pos, w: radius
    vec4 pt_col_int[8];    // rgb: linear color, a: intensity
    vec4 cfg0;             // x: gtao_strength, y: cs_strength, z: toon_protection, w: split_x
    vec4 cfg1;             // x: debug_view, y: gtao_enable, z: cs_enable, w: ssgi_enable
    vec4 cfg2;             // x: ssgi_strength, y: ssgi_saturation, z: ssr_enable, w: ssr_strength
    vec4 cfg3;             // x: ibl_enable, y: ibl_strength, z: wetness, w: skylight_enable
    vec4 cfg4;             // x: skylight_strength, y: shadow_contrast, z: atmo_enable, w: atmo_strength
    vec4 cfg5;             // x: (retired atmo_density), y: (retired atmo_sun_halo), z: (retired atmo_start_dist), w: (retired relink_mode)
    vec4 cfg6;             // x: relink_ao_tint, y: relink_shadow_tint, z: relink_shadow_sat, w: relink_terminator_sss
    vec4 cfg7;             // x: relink_rim_strength, y: relink_rim_width, z: relink_rough_floor, w: relink_metal_boost
    vec4 cfg8;             // x: (unused - was the Mat=3 foliage SSS strength), y: relink_black_lift, z: shadow_mask_valid, w: point_light_pbr_strength
    vec4 cfg9;             // x: char_shadow_weight, y: char_armor_spec, z: cs_full_res, w: moon_strength
    vec4 cfg10;            // x: relink_char_light_couple, y: macro_variation, z: micro_normal_strength, w: delight_strength
    vec4 cfg11;            // x: atmo_height_fog, y: crystal_refract_strength, z: volumetric_strength, w: froxel_active
    vec4 csm_m0[4];        // LightViewProj cascade 0
    vec4 csm_m1[4];        // LightViewProj cascade 1
    vec4 csm_m2[4];        // LightViewProj cascade 2
    vec4 csm_dist;         // x: d0, y: d1, z: d2, w: csm_valid
    vec4 csm_bias;         // x: b0, y: b1, z: b2, w: convention_flags
    vec4 toon_cfg;         // x: ramp mode (0 off, 1 finished rgb, 2 base albedo), y: strength, z: DLC table, w: day-weight override (-1 = auto)
    vec4 eye_cfg2;         // x: environment colour (engine ambient + local GI), y: iris refraction/limbal, z: lid + sclera
    vec4 late_depth;       // rational depth transform, all zero when unavailable
    vec4 eye_cfg3;         // x: sky reflection, y: limbal/pupil layer contrast, z: highlight level, w: continuous time (s)
    // ---- Gen-2 Material Remap & Unified Lighting (M0/M1/M2) ----
    vec4 gen2_mat_cfg;         // x: enabled, y: show_hit_mask, z: highlight_rule (-1 = all), w: version
    vec4 gen2_rule_match[8];   // x: enabled, y: flags, z: match_etc_b, w: etc_b
    vec4 gen2_rule_gate[8];    // x: r0_min, y: r0_max, z: m0_min, w: m0_max
    vec4 gen2_rule_adj[8];     // x: rough_scale, y: rough_bias, z: rough_min, w: rough_max
    vec4 gen2_rule_ext[8];     // x: metal_bias, y: spec_scale, z: 0, w: 0
    vec4 gen2_light_cfg0;      // x: enabled, y: pt_diffuse_scale, z: pt_spec_scale, w: native_light_dedup
    vec4 gen2_light_cfg1;      // x: night_ambient_floor, y: indoor_outdoor_blend, z: cloud_sea_shore_fog, w: 0
    // ---- Gen-2 M3 Stylized Character Sub-Material & Shading ----
    vec4 gen2_char_cfg0;       // x: enabled, y: show_submat_mask, z: skin_sss_strength, w: skin_shadow_lift
    vec4 gen2_char_cfg1;       // x: hair_spec_strength, y: hair_stability, z: cloth_sheen_strength, w: cloth_shadow_sat
    vec4 gen2_char_cfg2;       // x: armor_spec_boost, y: shadow_ramp_strength, z: rim_strength, w: rim_width
    vec4 gen2_char_cfg3;       // x: contact_shadow_boost, y: skin_ssss_radius, z: hair_aniso_strand, w: face_shadow_softness
    // ---- Gen-2 M4 World Atmosphere & Environmental Response ----
    vec4 gen2_world_cfg0;      // x: enabled, y: eff_wetness, z: rain_roughness_drop, w: rain_albedo_darken
    vec4 gen2_world_cfg1;      // x: rain_puddle_strength, y: aerial_strength, z: aerial_start_dist, w: aerial_height_falloff
    vec4 gen2_world_cfg2;      // x: foliage_translucency, y: foliage_softness, z: water_crystal_boost, w: cloud_sea_relief
    vec4 gen2_world_cfg3;      // x: cloud_sea_transmittance, y: rock_triplanar_strength, z: rock_slope_detail, w: foliage_depth_detail
"""

GEN2_MATERIAL_GLSL = r"""
struct Gen2MatResult {
    uint flags;
    uint etc_b;
    uint mat_id;
    float r0;
    float m0;
    float r1;
    float m1;
    float spec_scale;
    int hit_rule;
};

Gen2MatResult pbr_eval_material(vec4 getc) {
    Gen2MatResult res;
    res.flags = uint(getc.a * 255.0 + 0.1);
    res.etc_b = uint(clamp(floor(getc.b * 255.0 + 0.5), 0.0, 255.0));
    res.mat_id = res.flags & 3u;
    res.m0 = getc.r;
    res.r0 = clamp(1.0 - getc.g, 0.04, 0.995);
    res.r1 = res.r0;
    res.m1 = res.m0;
    res.spec_scale = 1.0;
    res.hit_rule = -1;

    bool want_eval = (ubo.gen2_mat_cfg.x > 0.5) || (ubo.gen2_mat_cfg.y > 0.5);
    if (!want_eval) return res;
    // Characters (mat_id == 2), character accessories (mat_id == 3), and sky (flags == 0) are strictly protected.
    if (res.mat_id == 2u || res.mat_id == 3u || res.flags == 0u) return res;

    for (int i = 0; i < 8; ++i) {
        vec4 rm = ubo.gen2_rule_match[i];
        if (rm.x < 0.5) continue;
        uint want_flags = uint(rm.y + 0.5);
        if (res.flags != want_flags) continue;
        if (rm.z > 0.5) {
            uint want_b = uint(rm.w + 0.5);
            if (res.etc_b != want_b) continue;
        }
        vec4 rg = ubo.gen2_rule_gate[i];
        if (res.r0 < rg.x || res.r0 > rg.y) continue;
        if (res.m0 < rg.z || res.m0 > rg.w) continue;
        res.hit_rule = i;
        if (ubo.gen2_mat_cfg.x > 0.5) {
            vec4 ra = ubo.gen2_rule_adj[i];
            vec4 re = ubo.gen2_rule_ext[i];
            float rmin = clamp(ra.z, 0.04, 0.995);
            float rmax = clamp(max(ra.w, rmin), 0.04, 0.995);
            res.r1 = clamp(res.r0 * ra.x + ra.y, rmin, rmax);
            res.m1 = clamp(res.m0 + re.x, 0.0, 1.0);
            res.spec_scale = max(re.y, 0.0);
        }
        break;
    }
    return res;
}

struct Gen2CharSubmat {
    float eye;
    float hair;
    float metal;
    float skin;
    float cloth;
};

Gen2CharSubmat pbr_eval_char_submat(uint mat_id, uint flags, uint toon_row, float roughness, float metalness,
                                    float center_z, float raw_albedo_luma, float char_metal, float char_skin) {
    Gen2CharSubmat s;
    bool is_acc_metal = (mat_id == 3u);
    s.eye = (!is_acc_metal && toon_row == 1u && metalness < 0.15 && center_z < 8.0 && raw_albedo_luma > 0.015) ? 1.0 : 0.0;
    // Hair: flags&0x40 (excluding 0x52 with 0x10 bit) OR known character hair toon rows (4=Pyra, 6=Rex/Nia, 7=Driver Nia, 122=Blade Nia hair [flags&0x10==0], 123=Mythra, 181=DLC Blade Nia).
    // Real hair has m0 ~ 0.00; tightening metalness < 0.08 excludes Blade Nia DLC dress (m0=0.271), Mythra boots (0x52, m0=0.125), and NS2 Mythra dress (0x42, B=234, m0=0.157).
    bool hair_row = (toon_row == 4u || toon_row == 6u || toon_row == 7u || toon_row == 123u || toon_row == 181u ||
                     (toon_row == 122u && (flags & 0x10u) == 0u));
    bool hair_flag = ((flags & 0x40u) != 0u && (flags & 0x10u) == 0u && toon_row != 234u);
    s.hair = (!is_acc_metal && (hair_flag || hair_row) && metalness < 0.08 && s.eye < 0.5) ? 1.0 : 0.0;
    // High-roughness fabric (e.g. Nia dress r0=0.902, m0=0.443) is cloth, not shiny metal armor.
    s.metal = is_acc_metal ? 1.0 : ((s.eye < 0.5 && s.hair < 0.5) ? char_metal * (1.0 - smoothstep(0.76, 0.86, roughness)) : 0.0);
    float skin_row = (!is_acc_metal && (toon_row == 2u || toon_row == 5u) && metalness < 0.05 && roughness > 0.85) ? 1.0 : 0.0;
    // Exclude known warm-colored cloth/fur rows (B=15 Driver Nia jumpsuit, B=228 Nopon fur / Pyra plush cloak) from RGB skin heuristic.
    float eff_char_skin = (toon_row == 15u || toon_row == 228u) ? 0.0 : char_skin;
    s.skin = (!is_acc_metal && s.eye < 0.5 && s.hair < 0.5) ? max(eff_char_skin, skin_row) * (1.0 - s.metal) : 0.0;
    s.cloth = clamp(1.0 - s.eye - s.hair - s.metal - s.skin, 0.0, 1.0);
    return s;
}
"""

SSR_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_lin_depth;
layout(set = 0, binding = 1) uniform sampler2D u_gbuf_nom;
layout(set = 0, binding = 2) uniform sampler2D u_gbuf_etc;
layout(set = 0, binding = 3) uniform sampler2D u_radiance_half;
layout(set = 0, binding = 4, rgba16f) writeonly uniform image2D u_ssr_raw;
layout(set = 0, binding = 5, std140) uniform CompUbo {
""" + COMP_UBO_BODY + r"""} ubo;
""" + GEN2_MATERIAL_GLSL + r"""
layout(push_constant) uniform Push {
    vec4 dims;     // x: half_w, y: half_h, z: 1/half_w, w: 1/half_h
    vec4 proj_xy;  // x: |p32|/p00, y: |p32|/|p11|, z: jit_x, w: jit_y
    vec4 params0;  // x: max_roughness, y: frame_idx, z: temporal_on, w: toon_protection
    vec4 params1;  // x: thickness, y: max_dist, z: flip_nom_y, w: unused
} pc;

float ign(vec2 p, float frame) {
    vec2 pf = p + vec2(frame * 5.588238, frame * 5.588238);
    return fract(52.9829189 * fract(dot(pf, vec2(0.06711056, 0.00583715))));
}

vec3 uv_to_view(vec2 uv, float dist) {
    vec2 ndc = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    return vec3((ndc.x - pc.proj_xy.z) * dist * pc.proj_xy.x,
                (ndc.y - pc.proj_xy.w) * dist * pc.proj_xy.y,
                -dist);
}

vec2 view_to_uv(vec3 vpos) {
    float dist = max(-vpos.z, 0.01);
    float ndc_x = vpos.x / (dist * pc.proj_xy.x) + pc.proj_xy.z;
    float ndc_y = vpos.y / (dist * pc.proj_xy.y) + pc.proj_xy.w;
    return vec2(ndc_x * 0.5 + 0.5, 0.5 - ndc_y * 0.5);
}

vec3 unpack_normal(vec2 g) {
    float nx = g.x * 2.0 - 1.0;
    float ny = g.y * 2.0 - 1.0;
    if (pc.params1.z > 0.5) ny = -ny;
    float nz = sqrt(max(1.0 - nx * nx - ny * ny, 0.0));
    return normalize(vec3(nx, ny, nz));
}

void main() {
    ivec2 hp = ivec2(gl_GlobalInvocationID.xy);
    if (hp.x >= int(pc.dims.x) || hp.y >= int(pc.dims.y)) return;

    vec2 uv = (vec2(hp) + 0.5) * pc.dims.zw;
    float center_z = textureLod(u_lin_depth, uv, 0.0).r;
    if (center_z <= 0.01 || center_z > 800.0) {
        imageStore(u_ssr_raw, hp, vec4(0.0));
        return;
    }

    vec4 getc = textureLod(u_gbuf_etc, uv, 0.0);
    Gen2MatResult gm = pbr_eval_material(getc);
    float metalness = gm.m1;
    float roughness = gm.r1;
    uint flags = gm.flags;
    uint mat_id = gm.mat_id;
    if (mat_id == 2u && metalness < 0.45 && pc.params0.w > 0.2) {
        imageStore(u_ssr_raw, hp, vec4(0.0));
        return;
    }

    vec3 view_pos = uv_to_view(uv, center_z);
    vec3 V = normalize(-view_pos);
    vec3 N = unpack_normal(textureLod(u_gbuf_nom, uv, 0.0).rg);
    if (ubo.gen2_world_cfg0.x > 0.5 && ubo.gen2_world_cfg0.y > 0.005 && mat_id == 1u) {
        float n_ws_y = dot(ubo.inv_v_row1.xyz, N);
        float m4_wet = ubo.gen2_world_cfg0.y * smoothstep(0.25, 0.80, n_ws_y) * (1.0 - smoothstep(120.0, 350.0, center_z));
        roughness = mix(roughness, 0.06, m4_wet * clamp(ubo.gen2_world_cfg0.z, 0.0, 1.0));
    }
    if (roughness > pc.params0.x) {
        imageStore(u_ssr_raw, hp, vec4(0.0));
        return;
    }
    vec3 R = reflect(-V, N);
    if (R.z > 0.85) {
        imageStore(u_ssr_raw, hp, vec4(0.0));
        return;
    }

    float rot_f = (pc.params0.z > 0.5) ? pc.params0.y : 0.0;
    vec3 up = abs(R.z) < 0.99 ? vec3(0.0, 0.0, 1.0) : vec3(1.0, 0.0, 0.0);
    vec3 T = normalize(cross(up, R));
    vec3 B = cross(R, T);
    float j1 = ign(vec2(hp), rot_f) - 0.5;
    float j2 = ign(vec2(hp) + vec2(19.0, 37.0), rot_f) - 0.5;
    float j_ray = ign(vec2(hp) + vec2(41.0, 13.0), rot_f);
    float cone = roughness * roughness * 0.30;
    R = normalize(R + (T * j1 + B * j2) * cone);
    if (R.z > 0.85) {
        imageStore(u_ssr_raw, hp, vec4(0.0));
        return;
    }

    const int kSteps = 24;
    float max_ray_len = min(center_z * 2.5 + 4.0, pc.params1.y);
    vec3 ray_start = view_pos + N * (0.03 * clamp(center_z * 0.08, 0.2, 3.0));
    vec3 prev_pos = ray_start;
    bool hit = false;
    vec2 hit_uv = uv;
    float hit_t = 0.0;

    for (int i = 0; i < kSteps; ++i) {
        float t = pow((float(i) + 0.15 + 0.85 * j_ray) / float(kSteps), 1.5);
        vec3 sample_pos = ray_start + R * (t * max_ray_len);
        float ray_dist = -sample_pos.z;
        if (ray_dist <= 0.02) break;

        vec2 suv = view_to_uv(sample_pos);
        if (any(lessThan(suv, vec2(0.002))) || any(greaterThan(suv, vec2(0.998)))) break;

        float scene_dist = textureLod(u_lin_depth, suv, 0.0).r;
        float depth_diff = ray_dist - scene_dist;
        float thick = max(pc.params1.x, 0.05) * (0.5 + 0.08 * ray_dist);
        if (depth_diff > 0.015 && depth_diff < thick) {
            vec3 lo = prev_pos;
            vec3 hi = sample_pos;
            vec2 best_uv = suv;
            for (int r = 0; r < 4; ++r) {
                vec3 mid = (lo + hi) * 0.5;
                vec2 muv = view_to_uv(mid);
                if (any(lessThan(muv, vec2(0.002))) || any(greaterThan(muv, vec2(0.998)))) break;
                float mz = textureLod(u_lin_depth, muv, 0.0).r;
                if (-mid.z > mz) {
                    hi = mid;
                    best_uv = muv;
                } else {
                    lo = mid;
                }
            }
            hit = true;
            hit_uv = best_uv;
            hit_t = t;
            break;
        }
        prev_pos = sample_pos;
    }

    if (!hit) {
        imageStore(u_ssr_raw, hp, vec4(0.0));
        return;
    }

    vec3 hit_nom = unpack_normal(textureLod(u_gbuf_nom, hit_uv, 0.0).rg);
    if (dot(hit_nom, -R) < -0.3) {
        imageStore(u_ssr_raw, hp, vec4(0.0));
        return;
    }

    vec2 edge_d = min(hit_uv, 1.0 - hit_uv);
    float edge_fade = smoothstep(0.0, 0.08, min(edge_d.x, edge_d.y));
    float ray_fade = 1.0 - smoothstep(0.75, 1.0, hit_t);
    float rough_fade = 1.0 - smoothstep(pc.params0.x * 0.65, pc.params0.x, roughness);
    float cam_fade = 1.0 - smoothstep(0.55, 0.85, R.z);
    float dist_fade = 1.0 - smoothstep(250.0, 750.0, center_z);
    float alpha = clamp(edge_fade * ray_fade * rough_fade * cam_fade * dist_fade, 0.0, 1.0);
    vec3 refl = textureLod(u_radiance_half, hit_uv, 0.0).rgb;
    imageStore(u_ssr_raw, hp, vec4(refl, alpha));
}
"""

TEMPORAL_DENOISE_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_lin_depth_curr;
layout(set = 0, binding = 1) uniform sampler2D u_lin_depth_prev;
layout(set = 0, binding = 2) uniform sampler2D u_gi_raw;
layout(set = 0, binding = 3) uniform sampler2D u_gi_hist_prev;
layout(set = 0, binding = 4) uniform sampler2D u_ssr_raw;
layout(set = 0, binding = 5) uniform sampler2D u_ssr_hist_prev;
layout(set = 0, binding = 6) uniform sampler2D u_gbuf_vel;
layout(set = 0, binding = 7, rgba16f) writeonly uniform image2D u_gi_hist_curr;
layout(set = 0, binding = 8, rgba16f) writeonly uniform image2D u_ssr_hist_curr;

layout(push_constant) uniform Push {
    vec4 dims;          // x: half_w, y: half_h, z: 1/half_w, w: 1/half_h
    vec4 curr_proj_xy;  // x: |p32|/p00, y: |p32|/|p11|, z: jit_x, w: jit_y
    vec4 prev_proj_xy;  // x: |p32|/p00, y: |p32|/|p11|, z: jit_x, w: jit_y
    vec4 c2p_row0;
    vec4 c2p_row1;
    vec4 c2p_row2;
    vec4 params;        // x: blend_alpha, y: reset_history, z: disocc_thresh, w: 0=off, 1=camera-only, 2=gtVelocity dynamic MV
} pc;

vec3 uv_to_view_proj(vec2 uv, float dist, vec4 pxy) {
    vec2 ndc = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    return vec3((ndc.x - pxy.z) * dist * pxy.x,
                (ndc.y - pxy.w) * dist * pxy.y,
                -dist);
}

vec2 view_to_uv_proj(vec3 vpos, vec4 pxy) {
    float dist = max(-vpos.z, 0.01);
    float ndc_x = vpos.x / (dist * pxy.x) + pxy.z;
    float ndc_y = vpos.y / (dist * pxy.y) + pxy.w;
    return vec2(ndc_x * 0.5 + 0.5, 0.5 - ndc_y * 0.5);
}

void main() {
    ivec2 hp = ivec2(gl_GlobalInvocationID.xy);
    ivec2 max_p = ivec2(int(pc.dims.x) - 1, int(pc.dims.y) - 1);
    if (hp.x > max_p.x || hp.y > max_p.y) return;

    vec4 gi_cur = texelFetch(u_gi_raw, hp, 0);
    vec4 ssr_cur = texelFetch(u_ssr_raw, hp, 0);
    if (pc.params.w < 0.5 || pc.params.y > 0.5) {
        imageStore(u_gi_hist_curr, hp, gi_cur);
        imageStore(u_ssr_hist_curr, hp, ssr_cur);
        return;
    }

    vec2 uv = (vec2(hp) + 0.5) * pc.dims.zw;
    float curr_z = texelFetch(u_lin_depth_curr, hp, 0).r;
    if (curr_z <= 0.01 || curr_z > 2000.0) {
        imageStore(u_gi_hist_curr, hp, gi_cur);
        imageStore(u_ssr_hist_curr, hp, ssr_cur);
        return;
    }

    vec3 p_curr = uv_to_view_proj(uv, curr_z, pc.curr_proj_xy);
    vec3 p_prev = vec3(dot(pc.c2p_row0, vec4(p_curr, 1.0)),
                       dot(pc.c2p_row1, vec4(p_curr, 1.0)),
                       dot(pc.c2p_row2, vec4(p_curr, 1.0)));
    float exp_prev_z = -p_prev.z;
    vec2 cam_prev_uv = view_to_uv_proj(p_prev, pc.prev_proj_xy);
    vec2 prev_uv = cam_prev_uv;
    float dyn_t = 0.0;
    if (pc.params.w > 1.5) {
        vec2 raw_mv = textureLod(u_gbuf_vel, uv, 0.0).rg;
        if (!(any(isnan(raw_mv)) || any(isinf(raw_mv))) && dot(raw_mv, raw_mv) < 4.0) {
            vec2 vel_prev_uv = uv + raw_mv * 0.5;
            float dyn_px = length((vel_prev_uv - cam_prev_uv) * pc.dims.xy);
            dyn_t = clamp((dyn_px - 0.35) * 0.30, 0.0, 1.0);
            prev_uv = vel_prev_uv;
        }
    }

    bool valid = exp_prev_z > 0.01 &&
                 all(greaterThanEqual(prev_uv, vec2(0.002))) &&
                 all(lessThanEqual(prev_uv, vec2(0.998)));
    if (valid) {
        float prev_z = textureLod(u_lin_depth_prev, prev_uv, 0.0).r;
        float rel_diff = abs(prev_z - exp_prev_z) / max(exp_prev_z, 0.1);
        float disocc_th = mix(pc.params.z, 0.16, dyn_t);
        if (rel_diff > disocc_th) valid = false;
    }

    if (!valid) {
        imageStore(u_gi_hist_curr, hp, gi_cur);
        imageStore(u_ssr_hist_curr, hp, ssr_cur);
        return;
    }

    vec4 gi_m1 = vec4(0.0), gi_m2 = vec4(0.0);
    vec4 ssr_m1 = vec4(0.0), ssr_m2 = vec4(0.0);
    for (int dy = -1; dy <= 1; ++dy) {
        for (int dx = -1; dx <= 1; ++dx) {
            ivec2 sp = clamp(hp + ivec2(dx, dy), ivec2(0), max_p);
            vec4 g = texelFetch(u_gi_raw, sp, 0);
            vec4 r = texelFetch(u_ssr_raw, sp, 0);
            gi_m1 += g;
            gi_m2 += g * g;
            ssr_m1 += r;
            ssr_m2 += r * r;
        }
    }
    vec4 gi_mu = gi_m1 / 9.0;
    vec4 gi_sig = sqrt(max(gi_m2 / 9.0 - gi_mu * gi_mu, vec4(0.0)));
    vec4 ssr_mu = ssr_m1 / 9.0;
    vec4 ssr_sig = sqrt(max(ssr_m2 / 9.0 - ssr_mu * ssr_mu, vec4(0.0)));

    float clamp_k = mix(1.25, 0.80, dyn_t);
    vec4 gi_prev = clamp(textureLod(u_gi_hist_prev, prev_uv, 0.0), gi_mu - clamp_k * gi_sig, gi_mu + clamp_k * gi_sig);
    vec4 ssr_prev = clamp(textureLod(u_ssr_hist_prev, prev_uv, 0.0), ssr_mu - clamp_k * ssr_sig, ssr_mu + clamp_k * ssr_sig);

    float alpha = clamp(mix(pc.params.x, 0.30, dyn_t), 0.02, 1.0);
    imageStore(u_gi_hist_curr, hp, mix(gi_prev, gi_cur, alpha));
    imageStore(u_ssr_hist_curr, hp, mix(ssr_prev, ssr_cur, alpha));
}
"""

CSM_COPY_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_src;
layout(set = 0, binding = 1, r32f) writeonly uniform image2D u_dst;

layout(push_constant) uniform Push {
    vec4 dims; // dst_w, dst_h, 1/dst_w, 1/dst_h
} pc;

void main() {
    ivec2 p = ivec2(gl_GlobalInvocationID.xy);
    ivec2 sz = ivec2(pc.dims.xy + 0.5);
    if (p.x >= sz.x || p.y >= sz.y) return;
    vec2 uv = (vec2(p) + 0.5) * pc.dims.zw;
    float d = textureLod(u_src, uv, 0.0).r;
    imageStore(u_dst, p, vec4(d, 0.0, 0.0, 1.0));
}
"""

FROXEL_INJECT_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8, local_size_z = 1) in;

layout(set = 0, binding = 0) uniform sampler2D u_csm0;
layout(set = 0, binding = 1) uniform sampler2D u_csm1;
layout(set = 0, binding = 2) uniform sampler2D u_csm2;
layout(set = 0, binding = 3) uniform sampler2D u_sky_probe;
layout(set = 0, binding = 4) uniform sampler3D u_froxel_prev;
layout(set = 0, binding = 5, rgba16f) writeonly uniform image3D u_froxel_curr;

layout(set = 0, binding = 6, std140) uniform CompUbo {
    vec4 dims;
    vec4 proj_xy;
    vec4 inv_v_row0;
    vec4 inv_v_row1;
    vec4 inv_v_row2;
    vec4 inv_v_trans;
    vec4 manual_sun_ws;
    vec4 engine_sun_dir;
    vec4 engine_sun_col;
    vec4 engine_amb_col;
    vec4 engine_char_dir;
    vec4 pt_pos_rad[8];
    vec4 pt_col_int[8];
    vec4 cfg0;
    vec4 cfg1;
    vec4 cfg2;
    vec4 cfg3;
    vec4 cfg4;
    vec4 cfg5;
    vec4 cfg6;
    vec4 cfg7;
    vec4 cfg8;
    vec4 cfg9;
    vec4 cfg10;
    vec4 cfg11;
    vec4 csm_m0[4];
    vec4 csm_m1[4];
    vec4 csm_m2[4];
    vec4 csm_dist;
    vec4 csm_bias;
} ubo;

layout(push_constant) uniform Push {
    vec4 c2p_row0;
    vec4 c2p_row1;
    vec4 c2p_row2;
    vec4 prev_proj_xy;   // x: |p32|/p00, y: |p32|/|p11|, z: jit_x, w: jit_y
    vec4 vol_params;     // x: density, y: anisotropy, z: pt_boost, w: height_falloff
    vec4 vol_misc;       // x: z_near, y: z_far, z: frame_jitter, w: reset_history
    vec4 grid_dims;      // x: 160, y: 90, z: 64, w: 1/64
} pc;

float ign3(ivec3 p) {
    vec3 f = vec3(p);
    return fract(52.9829189 * fract(dot(f, vec3(0.06711056, 0.00583715, 0.13274122))));
}

vec3 vs_to_ws_vec_f(vec3 v) {
    if (ubo.inv_v_row0.w < 0.5) return v;
    return vec3(dot(ubo.inv_v_row0.xyz, v),
                dot(ubo.inv_v_row1.xyz, v),
                dot(ubo.inv_v_row2.xyz, v));
}

vec3 csm_proj_vs_f(vec4 m[4], vec3 view_pos) {
    return (m[0] * view_pos.x + m[1] * view_pos.y + m[2] * view_pos.z + m[3]).xyz;
}

float sample_csm_vol(vec3 view_pos) {
    if (ubo.csm_dist.w < 0.5) return 0.0;

    vec3 p0 = csm_proj_vs_f(ubo.csm_m0, view_pos);
    if (all(greaterThanEqual(p0.xy, vec2(0.002))) && all(lessThanEqual(p0.xy, vec2(0.998))) &&
        p0.z >= 0.0 && p0.z <= 1.0) {
        float sd = textureLod(u_csm0, p0.xy, 0.0).r;
        float b = max(ubo.csm_bias.x * 2.5, 0.00045);
        return (sd >= 0.9999 || (p0.z - b) <= sd) ? 1.0 : 0.0;
    }

    vec3 p1 = csm_proj_vs_f(ubo.csm_m1, view_pos);
    if (all(greaterThanEqual(p1.xy, vec2(0.002))) && all(lessThanEqual(p1.xy, vec2(0.998))) &&
        p1.z >= 0.0 && p1.z <= 1.0) {
        float sd = textureLod(u_csm1, p1.xy, 0.0).r;
        float b = max(ubo.csm_bias.y * 2.0, 0.00075);
        return (sd >= 0.9999 || (p1.z - b) <= sd) ? 1.0 : 0.0;
    }

    vec3 p2 = csm_proj_vs_f(ubo.csm_m2, view_pos);
    if (all(greaterThanEqual(p2.xy, vec2(0.002))) && all(lessThanEqual(p2.xy, vec2(0.998))) &&
        p2.z >= 0.0 && p2.z <= 1.0) {
        float sd = textureLod(u_csm2, p2.xy, 0.0).r;
        float b = max(ubo.csm_bias.z * 1.5, 0.00150);
        return (sd >= 0.9999 || (p2.z - b) <= sd) ? 1.0 : 0.0;
    }

    return 1.0;
}

float hg_phase(float cos_t, float g) {
    float g2 = g * g;
    float denom = max(1.0 + g2 - 2.0 * g * cos_t, 0.03);
    return (1.0 - g2) / (12.5663706 * pow(denom, 1.5));
}

void main() {
    ivec3 gid = ivec3(gl_GlobalInvocationID.xyz);
    ivec3 gsz = ivec3(pc.grid_dims.xyz + 0.5);
    if (gid.x >= gsz.x || gid.y >= gsz.y || gid.z >= gsz.z) return;

    vec2 uv = (vec2(gid.xy) + 0.5) / pc.grid_dims.xy;
    float z_near = pc.vol_misc.x;
    float z_far = pc.vol_misc.y;
    float log_ratio = log(z_far / z_near);
    float t_c = (float(gid.z) + 0.5) * pc.grid_dims.w;
    float dist_c = z_near * exp(log_ratio * t_c);
    float jit = fract(ign3(gid) + pc.vol_misc.z);
    float t_jit = (float(gid.z) + jit) * pc.grid_dims.w;
    float dist_jit = z_near * exp(log_ratio * t_jit);

    vec2 ndc = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    vec3 view_dir_u = vec3(ndc.x * ubo.proj_xy.x, ndc.y * ubo.proj_xy.y, -1.0);
    vec3 view_pos_c = view_dir_u * dist_c;
    vec3 view_pos_jit = view_dir_u * dist_jit;
    vec3 cam_ws = (ubo.inv_v_trans.w > 0.5) ? ubo.inv_v_trans.xyz : vec3(0.0);
    vec3 ray_vs_dir = vs_to_ws_vec_f(view_dir_u);
    vec3 world_pos_c = (ubo.inv_v_trans.w > 0.5) ? (cam_ws + ray_vs_dir * dist_c) : view_pos_c;

    float dy = (ubo.inv_v_trans.w > 0.5) ? max(world_pos_c.y - ubo.inv_v_trans.y + 12.0, 0.0) : 0.0;
    float height_w = exp(-dy * pc.vol_params.w);
    float sigma_t = 0.0026 * pc.vol_params.x * height_w;

    bool have_eng = (ubo.engine_amb_col.a > 0.5);
    vec3 sun_dir_ws = (ubo.manual_sun_ws.w > 0.5 && have_eng)
        ? normalize(ubo.engine_sun_dir.xyz)
        : normalize(ubo.manual_sun_ws.xyz);
    float sun_w = have_eng ? clamp(ubo.engine_sun_dir.w, 0.0, 1.0) : 1.0;

    vec3 ray_ws = normalize(ray_vs_dir);
    float cos_t = dot(ray_ws, sun_dir_ws);
    float g_fwd = clamp(pc.vol_params.y, 0.10, 0.92);
    float phase_fwd = min(hg_phase(cos_t, g_fwd), 2.8);
    float fwd_gate = smoothstep(-0.15, 0.55, cos_t);
    float phase = phase_fwd * (0.18 + 1.05 * fwd_gate) + 0.018 * (0.35 + 0.65 * fwd_gate);

    float sun_elev = clamp(sun_dir_ws.y, 0.0, 1.0);
    float golden_w = 1.0 - smoothstep(0.18, 0.62, sun_elev);
    float elev_gain = mix(1.0, 1.75, golden_w);

    vec3 sun_raw = have_eng
        ? max(ubo.engine_sun_col.rgb * ubo.engine_sun_col.a, vec3(0.0))
        : vec3(3.5, 3.2, 2.8);
    vec3 sun_col = (sun_raw / (vec3(1.0) + sun_raw * 0.55)) * 0.60;
    float sun_luma = max(dot(sun_col, vec3(0.2126, 0.7152, 0.0722)), 1e-4);
    vec3 warm_tint = mix(vec3(1.04, 1.01, 0.94), vec3(1.22, 0.96, 0.68), golden_w);
    sun_col = max(mix(vec3(sun_luma), sun_col * warm_tint, 1.20), vec3(0.0));
    float sun_vis = sample_csm_vol(view_pos_jit);

    float shaft_dist_fade = exp(-dist_c * 0.022);
    float sun_sigma = 0.0048 * pc.vol_params.x * height_w * shaft_dist_fade * elev_gain;
    vec3 scat_per_m = sun_col * (sun_vis * phase * sun_w * sun_sigma);

    if (ubo.cfg9.w > 0.001 && sun_w < 0.25 && have_eng && ubo.engine_sun_dir.y > 0.08) {
        float night_w = (1.0 - smoothstep(0.0, 0.25, sun_w)) * smoothstep(0.08, 0.22, ubo.engine_sun_dir.y);
        float moon_vis = (ubo.csm_dist.w > 0.5) ? mix(0.45, 1.0, sun_vis) : 0.65;
        vec3 moon_col = vec3(0.12, 0.20, 0.35) * clamp(ubo.cfg9.w, 0.0, 2.0);
        scat_per_m += moon_col * (moon_vis * phase * night_w * (0.0018 * pc.vol_params.x * height_w * shaft_dist_fade));
    }

    int n_pts = clamp(int(ubo.engine_char_dir.w + 0.5), 0, 8);
    if (pc.vol_params.z > 0.001 && ubo.inv_v_trans.w > 0.5 && n_pts > 0) {
        float dist_a = z_near * exp(log_ratio * ((float(gid.z) + 0.25) * pc.grid_dims.w));
        float dist_b = z_near * exp(log_ratio * ((float(gid.z) + 0.75) * pc.grid_dims.w));
        vec3 wp_a = cam_ws + ray_vs_dir * dist_a;
        vec3 wp_b = cam_ws + ray_vs_dir * dist_b;
        vec3 pt_in = vec3(0.0);
        for (int i = 0; i < n_pts; ++i) {
            vec3 pt_pos = ubo.pt_pos_rad[i].xyz;
            float pt_rad = max(ubo.pt_pos_rad[i].w, 0.5);
            if (pt_rad > 45.0 && ubo.pt_col_int[i].w < 0.15) continue;
            float halo_rad = clamp(pt_rad * 0.38, 1.2, 5.5);
            vec3 raw_lcol = max(ubo.pt_col_int[i].rgb, vec3(0.0));
            float lmax = max(raw_lcol.r, max(raw_lcol.g, raw_lcol.b));
            if (lmax < 1e-4) continue;
            vec3 pt_col = raw_lcol / (1.0 + lmax * 0.25);
            float e_sum = 0.0;
            for (int s = 0; s < 2; ++s) {
                vec3 wp_s = (s == 0) ? wp_a : wp_b;
                vec3 dvec = pt_pos - wp_s;
                float d = length(dvec);
                if (d < halo_rad) {
                    float u = d / halo_rad;
                    float win = clamp(1.0 - u * u, 0.0, 1.0);
                    float att = (win * win * win) / (1.0 + 1.25 * d * d);
                    float pt_cos = dot(ray_ws, dvec / max(d, 1e-4));
                    float pt_phase = mix(0.45, 0.95, clamp(pt_cos * 0.5 + 0.5, 0.0, 1.0));
                    e_sum += att * pt_phase;
                }
            }
            if (e_sum > 0.0) {
                pt_in += pt_col * (0.5 * e_sum);
            }
        }
        float dens_scale = mix(0.45, 1.45, clamp(pc.vol_params.x * 0.5, 0.0, 1.0));
        vec3 pt_scat = pt_in * (0.12 * pc.vol_params.z * dens_scale);
        scat_per_m += pt_scat / (vec3(1.0) + pt_scat * 6.0);
    }

    vec4 cur_val = vec4(scat_per_m, sigma_t);

    if (pc.vol_misc.w < 0.5) {
        vec4 vp4 = vec4(view_pos_c, 1.0);
        vec3 prev_vs = vec3(dot(pc.c2p_row0, vp4), dot(pc.c2p_row1, vp4), dot(pc.c2p_row2, vp4));
        float prev_dist = -prev_vs.z;
        if (prev_dist > z_near * 0.85 && prev_dist < z_far * 1.05) {
            vec2 pndc = vec2(prev_vs.x / max(prev_dist * pc.prev_proj_xy.x, 1e-5),
                             prev_vs.y / max(prev_dist * pc.prev_proj_xy.y, 1e-5));
            vec2 puv = vec2(pndc.x * 0.5 + 0.5, 0.5 - pndc.y * 0.5);
            float pt = log(clamp(prev_dist, z_near, z_far) / z_near) / log_ratio;
            if (all(greaterThanEqual(puv, vec2(0.0))) && all(lessThanEqual(puv, vec2(1.0))) && pt >= 0.0 && pt <= 1.0) {
                vec4 prev_val = textureLod(u_froxel_prev, vec3(puv, pt), 0.0);
                cur_val = mix(prev_val, cur_val, 0.14);
            }
        }
    }

    imageStore(u_froxel_curr, gid, max(cur_val, vec4(0.0)));
}
"""

FROXEL_INTEGRATE_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8, local_size_z = 1) in;

layout(set = 0, binding = 0) uniform sampler3D u_froxel_curr;
layout(set = 0, binding = 1, rgba16f) writeonly uniform image3D u_froxel_acc;

layout(push_constant) uniform Push {
    vec4 params;  // x: 160, y: 90, z: z_near, w: z_far
    vec4 params2; // x: sun_w
} pc;

void main() {
    ivec2 p = ivec2(gl_GlobalInvocationID.xy);
    if (p.x >= int(pc.params.x + 0.5) || p.y >= int(pc.params.y + 0.5)) return;

    float z_near = pc.params.z;
    float z_far = pc.params.w;
    float ratio = z_far / z_near;
    ivec2 gmax = ivec2(int(pc.params.x + 0.5) - 1, int(pc.params.y + 0.5) - 1);
    float day_w = clamp(pc.params2.x, 0.0, 1.0);
    const vec3 luma_w = vec3(0.2126, 0.7152, 0.0722);
    float ray_shadow_seen = 0.0;

    vec3 accum_rgb = vec3(0.0);
    float accum_trans = 1.0;

    for (int iz = 0; iz < 64; ++iz) {
        float z0 = z_near * pow(ratio, float(iz) / 64.0);
        float z1 = z_near * pow(ratio, float(iz + 1) / 64.0);
        float ds = max(z1 - z0, 0.01);

        vec4 cell = texelFetch(u_froxel_curr, ivec3(p, iz), 0);
        float sigma = max(cell.a, 0.0);
        float slice_trans = exp(-sigma * ds);
        vec3 slice_scat = cell.rgb * (1.0 - slice_trans) / max(sigma, 1e-5);

        if (day_w > 0.05 && iz < 48) {
            float c_l = dot(cell.rgb, luma_w);
            float l0 = dot(texelFetch(u_froxel_curr, ivec3(clamp(p + ivec2(-3, 0), ivec2(0), gmax), iz), 0).rgb, luma_w);
            float l1 = dot(texelFetch(u_froxel_curr, ivec3(clamp(p + ivec2( 3, 0), ivec2(0), gmax), iz), 0).rgb, luma_w);
            float l2 = dot(texelFetch(u_froxel_curr, ivec3(clamp(p + ivec2( 0,-3), ivec2(0), gmax), iz), 0).rgb, luma_w);
            float l3 = dot(texelFetch(u_froxel_curr, ivec3(clamp(p + ivec2( 0, 3), ivec2(0), gmax), iz), 0).rgb, luma_w);
            float n_min = min(min(l0, l1), min(l2, l3));
            float n_max = max(max(l0, l1), max(l2, l3));
            if (c_l < 0.25 * n_max && n_max > 0.0004) {
                ray_shadow_seen = min(ray_shadow_seen + 0.14, 1.0);
            }
            float edge_c = clamp((c_l - n_min) / max(c_l, 0.0004), 0.0, 1.0);
            float shaft_boost = mix(1.0, 2.35, clamp(max(edge_c, ray_shadow_seen * 0.75), 0.0, 1.0) * day_w);
            slice_scat *= shaft_boost;
        }

        accum_rgb += accum_trans * slice_scat;
        accum_trans *= slice_trans;

        imageStore(u_froxel_acc, ivec3(p, iz), vec4(accum_rgb, accum_trans));
    }
}
"""

COMPOSITE_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_scene;
layout(set = 0, binding = 1) uniform sampler2D u_gbuf_col;
layout(set = 0, binding = 2) uniform sampler2D u_gbuf_etc;
layout(set = 0, binding = 3) uniform sampler2D u_gbuf_nom;
layout(set = 0, binding = 4) uniform sampler2D u_lin_depth;
layout(set = 0, binding = 5) uniform sampler2D u_gi_hist;
layout(set = 0, binding = 6) uniform sampler2D u_shadow_raw;
layout(set = 0, binding = 7) uniform sampler2D u_ssr_hist;
layout(set = 0, binding = 8) uniform sampler2D u_sky_probe;
layout(set = 0, binding = 9) uniform sampler2D u_shadow_mask;
layout(set = 0, binding = 10) uniform sampler2D u_csm0;
layout(set = 0, binding = 11) uniform sampler2D u_csm1;
layout(set = 0, binding = 12) uniform sampler2D u_csm2;
layout(set = 0, binding = 13) uniform sampler3D u_froxel_acc;
layout(set = 0, binding = 14) uniform sampler2D u_late_depth;
layout(set = 0, binding = 15) uniform sampler3D u_cloud_vol_3d;
layout(set = 0, binding = 16, rgba16f) writeonly uniform image2D u_out;

layout(set = 0, binding = 17, std140) uniform CompUbo {
""" + COMP_UBO_BODY + r"""} ubo;
""" + GEN2_MATERIAL_GLSL + r"""
// The official XC2 toon gradient LUTs, uploaded once by the runtime: 4 tables (day / night / DLC day / DLC night) of
// 512 columns (lighting u) x 256 rows (toon id) RGBA8, each texel one uint with R in the low byte.
layout(set = 0, binding = 18, std430) readonly buffer ToonGradBuf {
    uint toon_grad_words[];
} tgrad;

const uint kToonGradW = 512u;
const uint kToonGradH = 256u;

vec3 toon_grad_sample(uint table, uint row, float u) {
    float xf = clamp(u, 0.0, 1.0) * float(kToonGradW - 1u);
    uint x0 = uint(xf);
    uint x1 = min(x0 + 1u, kToonGradW - 1u);
    float fx = xf - float(x0);
    uint base = (table * kToonGradH + min(row, kToonGradH - 1u)) * kToonGradW;
    vec3 c0 = unpackUnorm4x8(tgrad.toon_grad_words[base + x0]).rgb;
    vec3 c1 = unpackUnorm4x8(tgrad.toon_grad_words[base + x1]).rgb;
    return mix(c0, c1, fx);
}

// day_w in [0,1] mixes the night table (0) with the day table (1); dlc picks the toon_dlc_grad pair.
vec3 toon_grad_color(uint row, float u, float day_w, bool dlc) {
    uint t0 = dlc ? 2u : 0u;
    vec3 g_day = toon_grad_sample(t0, row, u);
    vec3 g_night = toon_grad_sample(t0 + 1u, row, u);
    return mix(g_night, g_day, clamp(day_w, 0.0, 1.0));
}

// The runtime can force the day/night table mix (toon_cfg.w >= 0) so the night ramp can be judged in daylight; a
// negative value follows the engine's sun weight. This moves the table choice only, not the surrounding lighting.
float toon_grad_day_w(float auto_w) {
    return (ubo.toon_cfg.w >= 0.0) ? clamp(ubo.toon_cfg.w, 0.0, 1.0) : clamp(auto_w, 0.0, 1.0);
}

// XC3's hair "SNN" (symmetric nearest neighbour) post filter: compare a pixel with a pair of opposite neighbours and
// keep the one closer in colour, horizontally only (the game's own performance optimisation, see the research repo's
// hair page). Here it smooths the scene base under hair pixels before the character shading, so 4.5e's anisotropic
// highlight stays sharp on top of a calmer base. The row list is the subset of XC2 hair material ids that no non-hair
float hash21(vec2 p) {
    vec3 p3 = fract(vec3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return fract((p3.x + p3.y) * p3.z);
}

float vnoise2(vec2 p) {
    vec2 i = floor(p);
    vec2 f = fract(p);
    vec2 u = f * f * (3.0 - 2.0 * f);
    float a = hash21(i);
    float b = hash21(i + vec2(1.0, 0.0));
    float c = hash21(i + vec2(0.0, 1.0));
    float d = hash21(i + vec2(1.0, 1.0));
    return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

// Analytical 2D quintic-Hermite value noise: returns vec3(value [0..1], d/dx, d/dy)
vec3 vnoise2_grad(vec2 p) {
    vec2 i = floor(p);
    vec2 f = fract(p);
    vec2 u  = f * f * f * (f * (f * 6.0 - 15.0) + 10.0);
    vec2 du = 30.0 * f * f * (f * (f - 2.0) + 1.0);
    float a = hash21(i);
    float b = hash21(i + vec2(1.0, 0.0));
    float c = hash21(i + vec2(0.0, 1.0));
    float d = hash21(i + vec2(1.0, 1.0));
    float k1 = b - a;
    float k2 = c - a;
    float k3 = a - b - c + d;
    float val = a + k1 * u.x + k2 * u.y + k3 * u.x * u.y;
    vec2 grad = du * vec2(k1 + k3 * u.y, k2 + k3 * u.x);
    return vec3(val, grad);
}

// Anti-aliased 3-band domain-warped geological rock height (zero-mean) + analytical 2D gradient:
// Domain warping breaks axis-aligned corduroy/parallel lines into organic broken rock shelves & facets.
// Band 0: warped tilted strata/ledges (~0.48-0.72 m^-1, visible up to ~180 m)
// Band 1: rotated chiseled rock facets (~1.65 m^-1, visible up to ~55 m)
// Band 2: fine mineral grain (~5.2 m^-1, visible up to ~16 m)
vec3 rock_plane_eval(vec2 uv_p, vec2 strata_scale, float w0, float w1, float w2) {
    float h = 0.0;
    vec2 g = vec2(0.0);

    // Organic low-frequency domain warp (destroys regular grid / parallel stripe alignment)
    vec2 warp = vec2(
        vnoise2(uv_p * 0.24 + vec2(3.1, 7.4)),
        vnoise2(uv_p * 0.24 + vec2(17.9, 11.2))
    ) - vec2(0.5);

    if (w0 > 0.005) {
        const mat2 rot12 = mat2(0.9781, -0.2079, 0.2079, 0.9781);
        vec2 p0 = (rot12 * (uv_p + warp * vec2(1.45, 0.95))) * strata_scale;
        vec3 n0 = vnoise2_grad(p0);
        float d0 = n0.x * 2.0 - 1.0;
        float r0_abs = sqrt(d0 * d0 + 0.035);
        float r0 = 1.0 - r0_abs;
        vec2 g0_lin = transpose(rot12) * (n0.yz * strata_scale);
        vec2 dr0 = (-2.0 * d0 / r0_abs) * g0_lin;
        h += (mix(n0.x, r0, 0.50) - 0.50) * (0.48 * w0);
        g += mix(g0_lin, dr0, 0.50) * (0.48 * w0);
    }
    if (w1 > 0.005) {
        const mat2 rot47 = mat2(0.6820, -0.7314, 0.7314, 0.6820);
        vec2 p1 = (rot47 * (uv_p + warp * 0.55)) * 1.65 + vec2(13.7, 7.3);
        vec3 n1 = vnoise2_grad(p1);
        float d1 = n1.x * 2.0 - 1.0;
        float r1_abs = sqrt(d1 * d1 + 0.035);
        float r1 = 1.0 - r1_abs;
        vec2 g1_uv = transpose(rot47) * (n1.yz * 1.65);
        vec2 dr1 = (-2.0 * d1 / r1_abs) * g1_uv;
        h += (mix(n1.x, r1, 0.55) - 0.50) * (0.36 * w1);
        g += mix(g1_uv, dr1, 0.55) * (0.24 * w1);
    }
    if (w2 > 0.005) {
        const mat2 rotm31 = mat2(0.8572, 0.5150, -0.5150, 0.8572);
        vec3 n2 = vnoise2_grad((rotm31 * uv_p) * 5.2 + vec2(29.1, 19.8));
        vec2 g2_uv = transpose(rotm31) * (n2.yz * 5.2);
        h += (n2.x - 0.50) * (0.16 * w2);
        g += g2_uv * (0.075 * w2);
    }
    return vec3(h, g);
}

// Anti-aliased 2-band domain-warped grass clump / blade-cluster relief (zero-mean) + analytical 2D gradient:
// Band 0: meadow tuft/clump undulation (~1.15 m^-1, visible up to ~95 m)
// Band 1: fine blade-cluster micro-tufts (~3.8 m^-1, visible up to ~30 m)
vec3 grass_tuft_eval(vec2 uv_p, float w0, float w1) {
    float h = 0.0;
    vec2 g = vec2(0.0);
    vec2 warp = vec2(
        vnoise2(uv_p * 0.35 + vec2(5.2, 13.7)),
        vnoise2(uv_p * 0.35 + vec2(19.4, 2.8))
    ) - vec2(0.5);
    if (w0 > 0.005) {
        const mat2 rot23 = mat2(0.9205, -0.3907, 0.3907, 0.9205);
        vec2 p0 = (rot23 * (uv_p + warp * 0.65)) * 1.15;
        vec3 n0 = vnoise2_grad(p0);
        float d0 = n0.x * 2.0 - 1.0;
        float d0_abs = sqrt(d0 * d0 + 0.08);
        float dome = 1.0 - d0_abs;
        vec2 g0 = transpose(rot23) * (n0.yz * 1.15);
        vec2 dd0 = (-2.0 * d0 / d0_abs) * g0;
        h += mix(n0.x - 0.50, dome - 0.55, 0.45) * (0.58 * w0);
        g += mix(g0, dd0, 0.45) * (0.42 * w0);
    }
    if (w1 > 0.005) {
        const mat2 rotm58 = mat2(0.5299, 0.8480, -0.8480, 0.5299);
        vec2 p1 = (rotm58 * (uv_p + warp * 0.25)) * 3.80 + vec2(17.1, 23.9);
        vec3 n1 = vnoise2_grad(p1);
        vec2 g1 = transpose(rotm58) * (n1.yz * 3.80);
        h += (n1.x - 0.50) * (0.42 * w1);
        g += g1 * (0.18 * w1);
    }
    return vec3(h, g);
}

// Activision GTAO multi-bounce approximation, Jimenez et al. 2016 ("Practical Realtime Strategies for Accurate
// Indirect Occlusion"). The six-line expression follows Community Shaders' MultiBounceAO (package/Shaders/Common/
// Shading.hlsli, GPL-3.0); see THIRD_PARTY_NOTICES.md.
vec3 multi_bounce_ao(vec3 albedo, float ao) {
    vec3 a = 2.0404 * albedo - 0.3324;
    vec3 b = -4.7951 * albedo + 0.6417;
    vec3 c = 2.7552 * albedo + 0.6903;
    return max(vec3(ao), ((ao * a + b) * ao + c) * ao);
}

vec3 uv_to_view(vec2 uv, float dist) {
    vec2 ndc = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    return vec3((ndc.x - ubo.proj_xy.z) * dist * ubo.proj_xy.x,
                (ndc.y - ubo.proj_xy.w) * dist * ubo.proj_xy.y,
                -dist);
}

vec3 vs_to_ws_vec(vec3 v) {
    if (ubo.inv_v_row0.w < 0.5) return v;
    return vec3(dot(ubo.inv_v_row0.xyz, v),
                dot(ubo.inv_v_row1.xyz, v),
                dot(ubo.inv_v_row2.xyz, v));
}

vec3 vs_to_ws(vec3 v) {
    if (ubo.inv_v_row0.w < 0.5) return v;
    return normalize(vs_to_ws_vec(v));
}

vec3 unpack_normal(vec2 g) {
    float nx = g.x * 2.0 - 1.0;
    float ny = g.y * 2.0 - 1.0;
    float nz = sqrt(max(1.0 - nx * nx - ny * ny, 0.0));
    return normalize(vec3(nx, ny, nz));
}

void bilateral_sample(vec2 uv, float center_z, out vec4 out_gi, out vec4 out_ssr) {
    vec2 half_texel = ubo.dims.zw * 2.0;
    float w_sum = 0.0;
    vec4 gi_sum = vec4(0.0);
    vec4 ssr_sum = vec4(0.0);
    float z_scale = 1.0 / max(center_z * 0.05, 0.05);

    for (int dy = -1; dy <= 1; ++dy) {
        for (int dx = -1; dx <= 1; ++dx) {
            vec2 suv = clamp(uv + vec2(float(dx), float(dy)) * half_texel, vec2(0.0), vec2(1.0));
            float sz = textureLod(u_lin_depth, suv, 0.0).r;
            float dz = abs(sz - center_z) * z_scale;
            float w = exp(-dz * dz) * ((dx == 0 && dy == 0) ? 1.5 : 1.0);
            gi_sum += textureLod(u_gi_hist, suv, 0.0) * w;
            ssr_sum += textureLod(u_ssr_hist, suv, 0.0) * w;
            w_sum += w;
        }
    }
    float inv_w = 1.0 / max(w_sum, 1e-5);
    out_gi = gi_sum * inv_w;
    out_ssr = ssr_sum * inv_w;
}

float sample_contact_shadow(vec2 uv, float center_z, vec3 center_N, bool full_res) {
    if (center_z <= 0.01 || center_z > 1500.0) return 1.0;
    vec2 step_uv = full_res ? ubo.dims.zw : (ubo.dims.zw * 2.0);
    float z_scale = 1.0 / max(center_z * 0.018, 0.025);
    float w_sum = 0.0;
    float cs_sum = 0.0;

    for (int dy = -1; dy <= 1; ++dy) {
        for (int dx = -1; dx <= 1; ++dx) {
            vec2 suv = clamp(uv + vec2(float(dx), float(dy)) * step_uv, vec2(0.0), vec2(1.0));
            float sz = textureLod(u_lin_depth, suv, 0.0).r;
            vec3 sample_N = unpack_normal(textureLod(u_gbuf_nom, suv, 0.0).rg);
            float dz = abs(sz - center_z) * z_scale;
            float w_sp = (dx == 0 && dy == 0) ? 1.5 : ((dx == 0 || dy == 0) ? 1.0 : 0.7);
            float w_z = exp(-dz * dz);
            float w_n = pow(max(dot(center_N, sample_N), 0.0), 8.0);
            float w = w_sp * w_z * w_n;
            cs_sum += textureLod(u_shadow_raw, suv, 0.0).r * w;
            w_sum += w;
        }
    }
    return cs_sum / max(w_sum, 1e-5);
}

vec3 hdr_debug_map(vec3 c) {
    vec3 v = max(c, vec3(0.0));
    return (v / (vec3(1.0) + v)) * 0.55;
}

bool draw_light_swatches(ivec2 p, vec3 sun_dir_ws, float sun_w, out vec3 sw_out) {
    sw_out = vec3(0.0);
    if (p.y < 16 || p.y >= 52 || p.x < 16) return false;
    int n_pts = clamp(int(ubo.engine_char_dir.w + 0.5), 0, 8);
    int total_slots = 3 + n_pts;
    int rel_x = p.x - 16;
    int slot = rel_x / 36;
    if (slot >= total_slots || (rel_x % 36) >= 32) return false;
    if (slot == 0) sw_out = sun_dir_ws * 0.5 + 0.5;
    else if (slot == 1) sw_out = mix(vec3(0.20, 0.02, 0.02), ubo.engine_sun_col.rgb * ubo.engine_sun_col.a, sun_w);
    else if (slot == 2) sw_out = ubo.engine_amb_col.rgb;
    else sw_out = ubo.pt_col_int[slot - 3].rgb;
    return true;
}

vec3 csm_proj_vs(vec4 m[4], vec3 view_pos) {
    return (m[0] * view_pos.x + m[1] * view_pos.y + m[2] * view_pos.z + m[3]).xyz;
}

float sample_csm_3d(vec3 view_pos, out int cascade_idx, out vec3 dbg_uvz) {
    cascade_idx = -1;
    dbg_uvz = vec3(0.0);
    if (ubo.csm_dist.w < 0.5) return 1.0;

    vec3 p0 = csm_proj_vs(ubo.csm_m0, view_pos);
    if (all(greaterThanEqual(p0.xy, vec2(0.002))) && all(lessThanEqual(p0.xy, vec2(0.998))) &&
        p0.z >= 0.0 && p0.z <= 1.0) {
        cascade_idx = 0;
        dbg_uvz = p0;
        float sd = textureLod(u_csm0, p0.xy, 0.0).r;
        return (sd >= 0.9999 || (p0.z - ubo.csm_bias.x) <= sd) ? 1.0 : 0.0;
    }

    vec3 p1 = csm_proj_vs(ubo.csm_m1, view_pos);
    if (all(greaterThanEqual(p1.xy, vec2(0.002))) && all(lessThanEqual(p1.xy, vec2(0.998))) &&
        p1.z >= 0.0 && p1.z <= 1.0) {
        cascade_idx = 1;
        dbg_uvz = p1;
        float sd = textureLod(u_csm1, p1.xy, 0.0).r;
        return (sd >= 0.9999 || (p1.z - ubo.csm_bias.y) <= sd) ? 1.0 : 0.0;
    }

    vec3 p2 = csm_proj_vs(ubo.csm_m2, view_pos);
    if (all(greaterThanEqual(p2.xy, vec2(0.002))) && all(lessThanEqual(p2.xy, vec2(0.998))) &&
        p2.z >= 0.0 && p2.z <= 1.0) {
        cascade_idx = 2;
        dbg_uvz = p2;
        float sd = textureLod(u_csm2, p2.xy, 0.0).r;
        return (sd >= 0.9999 || (p2.z - ubo.csm_bias.z) <= sd) ? 1.0 : 0.0;
    }

    return 1.0;
}

vec4 sample_froxel(vec2 uv, float dist) {
    float z_near = 0.5;
    float z_far = 260.0;
    float fz = log(clamp(dist, z_near, z_far) / z_near) / log(z_far / z_near);
    return textureLod(u_froxel_acc, vec3(uv, clamp(fz, 0.0, 1.0)), 0.0);
}

float late_depth_to_z(float d) {
    float denom = d * ubo.late_depth.y + ubo.late_depth.z;
    if (abs(denom) <= 1e-7) return -1.0;
    return ubo.late_depth.x / denom;
}

// Enhance XC2 Cloud Sea surface (drawn by f55686deaf0d98a0 into u_late_depth) with
// multi-scale crest/trough volume relief and dual-lobe Henyey-Greenstein sun transmittance.
vec3 enhance_cloud_sea(vec3 base_col, vec2 uv, float visible_z, float opaque_z,
                       vec3 sun_dir_ws, vec3 zen, float sun_w) {
    if (ubo.gen2_world_cfg0.x <= 0.5) return base_col;
    float relief_str = clamp(ubo.gen2_world_cfg2.w, 0.0, 1.5);
    float trans_str  = clamp(ubo.gen2_world_cfg3.x, 0.0, 1.5);
    if (relief_str <= 0.005 && trans_str <= 0.005) return base_col;

    vec3 P_vs = uv_to_view(uv, visible_z);
    vec3 view_dir_ws = vs_to_ws(normalize(P_vs));

    // Reconstruct smooth 3D cloud-wave normal from u_late_depth with silhouette-safe one-sided pick
    vec2 px = ubo.dims.zw * 2.0;
    float zR = late_depth_to_z(textureLod(u_late_depth, clamp(uv + vec2(px.x, 0.0), vec2(0.0), vec2(1.0)), 0.0).r);
    float zL = late_depth_to_z(textureLod(u_late_depth, clamp(uv - vec2(px.x, 0.0), vec2(0.0), vec2(1.0)), 0.0).r);
    float zD = late_depth_to_z(textureLod(u_late_depth, clamp(uv + vec2(0.0, px.y), vec2(0.0), vec2(1.0)), 0.0).r);
    float zU = late_depth_to_z(textureLod(u_late_depth, clamp(uv - vec2(0.0, px.y), vec2(0.0), vec2(1.0)), 0.0).r);

    float dR = (zR > 0.05) ? abs(zR - visible_z) : 1e9;
    float dL = (zL > 0.05) ? abs(zL - visible_z) : 1e9;
    float dD = (zD > 0.05) ? abs(zD - visible_z) : 1e9;
    float dU = (zU > 0.05) ? abs(zU - visible_z) : 1e9;
    float z_tol = visible_z * 0.08 + 0.5;
    vec3 cloud_N = vec3(0.0, 1.0, 0.0);
    if (min(dR, dL) < z_tol && min(dD, dU) < z_tol) {
        vec3 dPdx = (dR <= dL)
            ? (uv_to_view(uv + vec2(px.x, 0.0), zR) - P_vs)
            : (P_vs - uv_to_view(uv - vec2(px.x, 0.0), zL));
        vec3 dPdy = (dD <= dU)
            ? (uv_to_view(uv + vec2(0.0, px.y), zD) - P_vs)
            : (P_vs - uv_to_view(uv - vec2(0.0, px.y), zU));
        vec3 n_vs = cross(dPdy, dPdx);
        float nlen = length(n_vs);
        if (nlen > 1e-5) {
            n_vs /= nlen;
            if (dot(n_vs, -P_vs) < 0.0) n_vs = -n_vs;
            vec3 n_ws = vs_to_ws(n_vs);
            float dist_fade = 1.0 - smoothstep(180.0, 1400.0, visible_z);
            cloud_N = normalize(mix(vec3(0.0, 1.0, 0.0), n_ws, dist_fade * 0.85));
        }
    }

    // Multi-scale local crest/trough relief from rendered cloud luminance
    vec3 luma_w = vec3(0.2126, 0.7152, 0.0722);
    float c_luma = dot(base_col, luma_w);
    vec2 t1 = ubo.dims.zw * 3.0;
    vec2 t2 = ubo.dims.zw * 9.0;
    float avg_near = 0.25 * (
        dot(textureLod(u_scene, clamp(uv + vec2( t1.x, 0.0), vec2(0.0), vec2(1.0)), 0.0).rgb, luma_w) +
        dot(textureLod(u_scene, clamp(uv - vec2( t1.x, 0.0), vec2(0.0), vec2(1.0)), 0.0).rgb, luma_w) +
        dot(textureLod(u_scene, clamp(uv + vec2(0.0,  t1.y), vec2(0.0), vec2(1.0)), 0.0).rgb, luma_w) +
        dot(textureLod(u_scene, clamp(uv - vec2(0.0,  t1.y), vec2(0.0), vec2(1.0)), 0.0).rgb, luma_w)
    );
    float avg_wide = 0.25 * (
        dot(textureLod(u_scene, clamp(uv + vec2( t2.x,  t2.y), vec2(0.0), vec2(1.0)), 0.0).rgb, luma_w) +
        dot(textureLod(u_scene, clamp(uv + vec2(-t2.x,  t2.y), vec2(0.0), vec2(1.0)), 0.0).rgb, luma_w) +
        dot(textureLod(u_scene, clamp(uv + vec2( t2.x, -t2.y), vec2(0.0), vec2(1.0)), 0.0).rgb, luma_w) +
        dot(textureLod(u_scene, clamp(uv + vec2(-t2.x, -t2.y), vec2(0.0), vec2(1.0)), 0.0).rgb, luma_w)
    );
    float local_avg = mix(avg_near, avg_wide, 0.55);
    float relief = clamp((c_luma - local_avg) / max(local_avg, 0.06), -0.45, 0.45);

    // Optical thickness proxy (thins smoothly near island/titan shorelines) & near-camera fade
    float thickness = (opaque_z > 0.01) ? clamp((opaque_z - visible_z) / 35.0, 0.0, 1.0) : 1.0;
    float near_fade = smoothstep(2.0, 18.0, visible_z);
    float mask = thickness * near_fade;

    // Directional volume relief: cool sky-tinted troughs vs sunlit crests
    float ndl = dot(cloud_N, sun_dir_ws);
    float wrap_lit = clamp((ndl + 0.45) / 1.45, 0.0, 1.0);
    float sun_elev = clamp(sun_dir_ws.y, -0.2, 1.0);
    float sunset_w = smoothstep(0.02, 0.35, 1.0 - abs(sun_elev - 0.14) * 3.0) * smoothstep(-0.05, 0.06, sun_elev);
    float day_w = smoothstep(-0.05, 0.18, sun_elev);
    vec3 sun_tint_day = mix(vec3(1.00, 0.96, 0.88), vec3(1.00, 0.62, 0.32), sunset_w * 0.78);
    vec3 moon_tint = vec3(0.55, 0.72, 1.00);
    vec3 light_tint = mix(moon_tint, sun_tint_day, day_w);

    vec3 zen_norm = zen / max(max(zen.r, max(zen.g, zen.b)), 0.05);
    vec3 sky_shadow = mix(zen_norm * 0.85, vec3(0.72, 0.82, 0.98), 0.50);
    float trough_w = clamp(-relief * 1.6 + (1.0 - wrap_lit) * 0.35, 0.0, 1.0);
    float crest_w  = clamp( relief * 1.8 + wrap_lit * 0.25, 0.0, 1.0);

    vec3 out_col = base_col;
    out_col *= mix(vec3(1.0), mix(vec3(0.84), sky_shadow * 0.92, 0.45), trough_w * relief_str * 0.42 * mask);
    out_col *= (1.0 + crest_w * (0.14 + 0.12 * day_w) * relief_str * mask);

    // Dual-lobe Henyey-Greenstein forward scattering + silver lining on translucent cloud ridges
    float cos_theta = dot(view_dir_ws, sun_dir_ws);
    float g1 = 0.48;
    float g2 = 0.82;
    float hg1 = (1.0 - g1 * g1) / (12.56637 * pow(max(1.0 + g1 * g1 - 2.0 * g1 * cos_theta, 0.04), 1.5));
    float hg2 = (1.0 - g2 * g2) / (12.56637 * pow(max(1.0 + g2 * g2 - 2.0 * g2 * cos_theta, 0.04), 1.5));
    float broad_scatter = clamp(hg1 * 0.65, 0.0, 1.2);
    float silver_lobe   = clamp(hg2 * 0.12, 0.0, 1.8);
    float edge_trans = clamp(0.45 + relief * 1.4 + (1.0 - thickness) * 0.35, 0.12, 1.35);
    float weather_atten = mix(1.0, 0.42, clamp(ubo.gen2_world_cfg0.y, 0.0, 1.0));
    float light_energy = mix(0.22, 1.0, day_w) * mix(0.55, 1.0, sun_w) * weather_atten;

    float luma_anchor = clamp(c_luma, 0.06, 1.25);
    vec3 scatter_add = light_tint * (broad_scatter * 0.24 + silver_lobe * edge_trans * 0.42)
                     * trans_str * light_energy * luma_anchor * mask;
    out_col += scatter_add / (vec3(1.0) + max(out_col, vec3(0.0)) * 0.75);

    return max(out_col, vec3(0.0));
}

// Zero-Noise 3D Volumetric Coastal Mist on opaque cliffs/beaches/piers:
// Analytically intersects the camera ray with the live Cloud Sea mist slab [sea_level_y - 4m, sea_level_y + mist_top]
// using exact per-frame sea_level_y & mean Cloud Sea color from u_sky_probe(4..5, 0).
// Zero screen-space neighbor probing, zero display noise, zero foreground halos!
vec3 apply_volumetric_shore_mist(vec3 in_col, ivec2 pix, vec2 uv, float center_z, vec3 world_pos,
                                 vec3 sun_dir_ws, float sun_w) {
    if (ubo.gen2_world_cfg0.x <= 0.5 || ubo.late_depth.x == 0.0) return in_col;
    float shore_str = clamp(ubo.gen2_light_cfg1.z, 0.0, 1.5);
    if (shore_str <= 0.005 || center_z <= 3.0 || center_z >= 1100.0) return in_col;

    vec4 sea_info = texelFetch(u_sky_probe, ivec2(4, 0), 0);
    if (sea_info.y < 0.5) return in_col;
    float sea_y = sea_info.x;
    float mist_top = 8.0 + 11.0 * shore_str;
    float y_lo = sea_y - 4.0;
    float y_hi = sea_y + mist_top;

    // Fast vertical slab reject
    vec3 ro = ubo.inv_v_trans.xyz;
    if (ro.y > y_hi && world_pos.y > y_hi) return in_col;
    if (ro.y < y_lo && world_pos.y < y_lo) return in_col;

    vec3 rd = normalize(vs_to_ws_vec(uv_to_view(uv, 1.0)));
    float t0 = 2.0;
    float t1 = center_z;
    if (abs(rd.y) > 1e-4) {
        float ta = (y_lo - ro.y) / rd.y;
        float tb = (y_hi - ro.y) / rd.y;
        t0 = max(t0, min(ta, tb));
        t1 = min(t1, max(ta, tb));
    }
    if (t1 <= t0 + 0.25) return in_col;

    // Clamp max march segment so grazing horizontal rays stay crisp and fast
    t1 = min(t1, t0 + 90.0);
    float dt = (t1 - t0) / 8.0;
    float ign = fract(52.9829189 * fract(dot(vec2(pix), vec2(0.06711056, 0.00583715))));
    float time_s = ubo.eye_cfg3.w;
    vec3 wind = vec3(time_s * 0.009, 0.0, time_s * 0.0055);
    float h_scale = 4.2 + 3.8 * shore_str;

    float od = 0.0;
    for (int i = 0; i < 8; ++i) {
        float t = t0 + (float(i) + ign) * dt;
        vec3 P = ro + rd * t;
        float h_above = max(P.y - sea_y, 0.0);
        float h_env = exp(-h_above / h_scale) * smoothstep(mist_top, mist_top * 0.25, h_above);
        vec4 vn = textureLod(u_cloud_vol_3d, P * vec3(0.014, 0.028, 0.014) + wind, 0.0);
        float wisp = mix(0.45, 1.15, vn.r * 0.65 + vn.g * 0.35);
        od += h_env * wisp * dt * (0.018 * shore_str);
    }

    float mist_a = clamp(1.0 - exp(-od), 0.0, 0.62);
    if (mist_a <= 0.002) return in_col;

    vec3 sea_col = max(texelFetch(u_sky_probe, ivec2(5, 0), 0).rgb, vec3(0.03));
    float sun_elev = clamp(sun_dir_ws.y, -0.2, 1.0);
    float day_w = smoothstep(-0.05, 0.18, sun_elev);
    float cos_t = clamp(dot(rd, sun_dir_ws), -1.0, 1.0);
    float fwd = pow(max(cos_t, 0.0), 4.0) * 0.25 * day_w * sun_w;
    vec3 mist_col = sea_col * (1.04 + fwd);
    float dist_w = smoothstep(3.0, 10.0, center_z) * (1.0 - smoothstep(650.0, 1100.0, center_z));
    return mix(in_col, mist_col, mist_a * dist_w);
}

// Apply foreground scattering even where distant materials skip surface relighting.
// Otherwise a far silhouette cuts a hole in a nearby light shaft.
vec3 composite_volume(vec3 color, vec2 uv, float depth) {
    if (ubo.cfg11.w <= 0.5 || ubo.cfg11.z <= 0.001) return color;
    vec4 fvol = sample_froxel(uv, depth);
    float strength = ubo.cfg11.z * smoothstep(0.35, 1.5, depth);
    vec3 scatter = max(fvol.rgb * strength, vec3(0.0));
    float trans = mix(1.0, fvol.a, clamp(strength * 0.15, 0.0, 0.28));
    return color * trans + scatter / (vec3(1.0) + scatter * 1.4);
}

vec3 flags7_palette(uint v) {
    // Eight distinct colours for the low three bits of the material flags byte (debug view 20, middle band).
    if (v == 0u) return vec3(0.22, 0.22, 0.24);
    if (v == 1u) return vec3(0.15, 0.85, 0.30);
    if (v == 2u) return vec3(0.10, 0.80, 0.95);
    if (v == 3u) return vec3(0.95, 0.85, 0.15);
    if (v == 4u) return vec3(0.85, 0.20, 0.75);
    if (v == 5u) return vec3(0.25, 0.35, 0.95);
    if (v == 6u) return vec3(0.95, 0.50, 0.12);
    return vec3(0.95, 0.95, 0.95);
}

void main() {
    ivec2 p = ivec2(gl_GlobalInvocationID.xy);
    if (p.x >= int(ubo.dims.x) || p.y >= int(ubo.dims.y)) return;

    vec2 uv = (vec2(p) + 0.5) * ubo.dims.zw;
    vec4 scene = texelFetch(u_scene, p, 0);

    if (uv.x > ubo.cfg0.w) {
        if (abs(uv.x - ubo.cfg0.w) < ubo.dims.z * 1.5) {
            imageStore(u_out, p, vec4(0.95, 0.25, 0.35, 1.0));
        } else {
            imageStore(u_out, p, scene);
        }
        return;
    }

    vec4 gcol = textureLod(u_gbuf_col, uv, 0.0);
    vec4 getc = textureLod(u_gbuf_etc, uv, 0.0);
    vec4 gnom = textureLod(u_gbuf_nom, uv, 0.0);
    float center_z = textureLod(u_lin_depth, uv, 0.0).r;

    vec4 gi_sample = vec4(0.0, 0.0, 0.0, 1.0);
    vec4 ssr_sample = vec4(0.0);
    bilateral_sample(uv, center_z, gi_sample, ssr_sample);
    vec3 center_N = unpack_normal(gnom.rg);
    float cs = sample_contact_shadow(uv, center_z, center_N, ubo.cfg9.z > 0.5);
    float ao = clamp(gi_sample.a, 0.0, 1.0);
    vec4 sm = textureLod(u_shadow_mask, uv, 0.0);
    bool have_sm = (ubo.cfg8.z > 0.5);
    float sun_vis = have_sm ? clamp(min(sm.r, min(sm.g, sm.b)), 0.0, 1.0) : 1.0;

    vec3 zen = max(texelFetch(u_sky_probe, ivec2(0, 0), 0).rgb, vec3(0.02));
    vec3 hor = max(texelFetch(u_sky_probe, ivec2(1, 0), 0).rgb, vec3(0.05));
    vec3 gnd = max(texelFetch(u_sky_probe, ivec2(2, 0), 0).rgb, vec3(0.02));
    vec4 sun_p = texelFetch(u_sky_probe, ivec2(3, 0), 0);
    bool have_engine_lights = (ubo.engine_amb_col.w > 0.5);
    float sun_w = have_engine_lights ? clamp(ubo.engine_sun_dir.w, 0.0, 1.0) : 0.0;
    vec3 eng_sun_d = normalize(ubo.engine_sun_dir.xyz);
    vec3 eng_chr_d = normalize(ubo.engine_char_dir.xyz);
    vec3 blended_d = mix(eng_chr_d, eng_sun_d, smoothstep(0.02, 0.25, sun_w));
    vec3 eng_dir_ws = (length(blended_d) > 1e-4) ? normalize(blended_d) : eng_sun_d;
    vec3 sun_dir_ws = (ubo.manual_sun_ws.w > 0.5)
        ? (have_engine_lights
            ? eng_dir_ws
            : ((sun_p.w > 0.15 && length(sun_p.xyz) > 0.5) ? normalize(sun_p.xyz) : normalize(ubo.manual_sun_ws.xyz)))
        : normalize(ubo.manual_sun_ws.xyz);

    int dbg = int(ubo.cfg1.x + 0.5);
    // The Cloud Sea is drawn after the opaque G-buffer. The scene already
    // includes it, so enhance cloud volume relief & sun transmittance, then integrate foreground volume.
    if (dbg == 0 && ubo.late_depth.x != 0.0) {
        float visible_z = late_depth_to_z(textureLod(u_late_depth, uv, 0.0).r);
        bool cloud_in_front = (visible_z > 0.05 && visible_z < 50000.0) &&
                              (center_z <= 0.01 || visible_z + max(0.01, center_z * 0.001) < center_z);
        if (cloud_in_front) {
            vec3 cloud_col = enhance_cloud_sea(scene.rgb, uv, visible_z, center_z, sun_dir_ws, zen, sun_w);
            imageStore(u_out, p, vec4(composite_volume(cloud_col, uv, visible_z), scene.a));
            return;
        }
    }
    if (dbg > 0 && dbg <= 10) {
        if (dbg == 9) {
            imageStore(u_out, p, vec4(hdr_debug_map(gi_sample.rgb * ubo.cfg2.x), 1.0));
            return;
        }
        if (dbg == 10) {
            imageStore(u_out, p, vec4(hdr_debug_map(ssr_sample.rgb * ssr_sample.a * ubo.cfg2.w), 1.0));
            return;
        }

        vec3 vis = scene.rgb;
        if (dbg == 1) {
            vis = gcol.rgb;
        } else if (dbg == 2) {
            vis = unpack_normal(gnom.rg) * 0.5 + 0.5;
        } else if (dbg == 3) {
            vis = vec3(clamp(1.0 - getc.g, 0.04, 0.995));
        } else if (dbg == 4) {
            vis = vec3(getc.r);
        } else if (dbg == 5) {
            uint flags = uint(getc.a * 255.0 + 0.1);
            uint mid = flags & 3u;
            if (mid == 0u) vis = vec3(0.25, 0.25, 0.28);
            else if (mid == 1u) vis = vec3(0.20, 0.85, 0.35);
            else if (mid == 2u) vis = vec3(0.15, 0.80, 0.95);
            else vis = vec3(0.95, 0.75, 0.15);
        } else if (dbg == 6) {
            vis = vec3(ao);
        } else if (dbg == 7) {
            vis = vec3(cs);
        } else if (dbg == 8) {
            vis = vec3(clamp(log2(1.0 + center_z) / 10.0, 0.0, 1.0));
        }
        imageStore(u_out, p, vec4(pow(max(vis, vec3(0.0)), vec3(2.2)) * 0.35, 1.0));
        return;
    }

    if (dbg == 15) {
        if (p.y >= 16 && p.y < 52 && p.x >= 16 && p.x < 88) {
            int rel_x = p.x - 16;
            if ((rel_x % 36) < 32) {
                int slot = rel_x / 36;
                vec3 st_col = (slot == 0)
                    ? (have_sm ? vec3(0.05, 0.85, 0.20) : vec3(0.85, 0.05, 0.05))
                    : vec3(sun_vis);
                imageStore(u_out, p, vec4(hdr_debug_map(st_col), 1.0));
                return;
            }
        }
        imageStore(u_out, p, vec4(pow(max(sm.rgb, vec3(0.0)), vec3(2.2)) * 0.35, 1.0));
        return;
    }

    if (center_z <= 0.01 || center_z > 2000.0) {
        if (dbg == 14) {
            vec3 sw;
            if (draw_light_swatches(p, sun_dir_ws, sun_w, sw)) {
                imageStore(u_out, p, vec4(hdr_debug_map(sw), 1.0));
                return;
            }
            imageStore(u_out, p, vec4(scene.rgb * 0.18, 1.0));
            return;
        }
        if (dbg == 11) {
            // Top-left 4 swatches show live Sky Probe: Zenith | Horizon | Ground | Sun Dir
            if (p.y >= 16 && p.y < 52 && p.x >= 16 && p.x < 160) {
                int slot = (p.x - 16) / 36;
                vec3 sw = (slot == 0) ? zen : (slot == 1) ? hor : (slot == 2) ? gnd : (sun_dir_ws * 0.5 + 0.5);
                imageStore(u_out, p, vec4(hdr_debug_map(sw), 1.0));
                return;
            }
            imageStore(u_out, p, vec4(0.0, 0.0, 0.0, 1.0));
            return;
        }
        if (dbg == 12 || dbg == 16 || dbg == 19) {
            imageStore(u_out, p, vec4(0.0, 0.0, 0.0, 1.0));
            return;
        }
        if (dbg == 17) {
            if (p.y >= 16 && p.y < 52 && p.x >= 16 && p.x < 160) {
                int rel_x = p.x - 16;
                if ((rel_x % 36) < 32) {
                    int slot = rel_x / 36;
                    vec3 sw = (slot == 0) ? ((ubo.csm_dist.w > 0.5) ? vec3(0.05, 0.85, 0.20) : vec3(0.85, 0.05, 0.05))
                            : (slot == 1) ? vec3(0.15, 0.85, 0.95)
                            : (slot == 2) ? vec3(0.95, 0.85, 0.15)
                                          : vec3(0.95, 0.45, 0.15);
                    imageStore(u_out, p, vec4(hdr_debug_map(sw), 1.0));
                    return;
                }
            }
            imageStore(u_out, p, vec4(scene.rgb * 0.18, 1.0));
            return;
        }
        if (dbg == 18) {
            if (p.y >= 16 && p.y < 52 && p.x >= 16 && p.x < 52) {
                vec3 sw = (ubo.cfg11.w > 0.5) ? vec3(0.05, 0.85, 0.20) : vec3(0.85, 0.05, 0.05);
                imageStore(u_out, p, vec4(hdr_debug_map(sw), 1.0));
                return;
            }
            vec4 fvol = (ubo.cfg11.w > 0.5) ? sample_froxel(uv, 260.0) : vec4(0.0, 0.0, 0.0, 1.0);
            imageStore(u_out, p, vec4(hdr_debug_map(fvol.rgb * 2.5), 1.0));
            return;
        }
        vec3 sky_out = dbg == 0 ? composite_volume(scene.rgb, uv, 260.0) : scene.rgb;
        imageStore(u_out, p, vec4(max(sky_out, vec3(0.0)), scene.a));
        return;
    }

    if (dbg == 18) {
        if (p.y >= 16 && p.y < 52 && p.x >= 16 && p.x < 52) {
            vec3 sw = (ubo.cfg11.w > 0.5) ? vec3(0.05, 0.85, 0.20) : vec3(0.85, 0.05, 0.05);
            imageStore(u_out, p, vec4(hdr_debug_map(sw), 1.0));
            return;
        }
        vec4 fvol = (ubo.cfg11.w > 0.5) ? sample_froxel(uv, center_z) : vec4(0.0, 0.0, 0.0, 1.0);
        float near_w = smoothstep(0.35, 1.5, center_z);
        imageStore(u_out, p, vec4(hdr_debug_map(fvol.rgb * 2.5 * near_w), 1.0));
        return;
    }

    if (dbg == 17) {
        if (p.y >= 16 && p.y < 52 && p.x >= 16 && p.x < 160) {
            int rel_x = p.x - 16;
            if ((rel_x % 36) < 32) {
                int slot = rel_x / 36;
                vec3 sw = (slot == 0) ? ((ubo.csm_dist.w > 0.5) ? vec3(0.05, 0.85, 0.20) : vec3(0.85, 0.05, 0.05))
                        : (slot == 1) ? vec3(0.15, 0.85, 0.95)
                        : (slot == 2) ? vec3(0.95, 0.85, 0.15)
                                      : vec3(0.95, 0.45, 0.15);
                imageStore(u_out, p, vec4(hdr_debug_map(sw), 1.0));
                return;
            }
        }
        vec3 view_pos = uv_to_view(uv, center_z);
        int casc = -1;
        vec3 dbg_uvz = vec3(0.0);
        float csm_vis = sample_csm_3d(view_pos, casc, dbg_uvz);
        bool sm_lit = (!have_sm) || (sm.r > 0.5);
        bool csm_lit = (csm_vis > 0.5);
        vec3 casc_tint = (casc == 0) ? vec3(0.68, 0.84, 0.88)
                       : (casc == 1) ? vec3(0.86, 0.84, 0.66)
                       : (casc == 2) ? vec3(0.84, 0.72, 0.88)
                                     : vec3(0.50, 0.50, 0.50);
        vec3 vis_col;
        if (casc < 0) {
            vis_col = vec3(0.35, 0.35, 0.12);
        } else if (csm_lit && sm_lit) {
            vis_col = casc_tint;
        } else if (!csm_lit && !sm_lit) {
            vis_col = vec3(0.12, 0.16, 0.28);
        } else if (!csm_lit && sm_lit) {
            vis_col = vec3(0.10, 0.90, 0.20); // CSM shadowed, native SunShadowMask lit
        } else {
            vis_col = vec3(0.90, 0.15, 0.75); // CSM lit, native SunShadowMask shadowed (char/cloud/mismatch)
        }
        imageStore(u_out, p, vec4(hdr_debug_map(vis_col), 1.0));
        return;
    }

    if (dbg == 14) {
        vec3 sw;
        if (draw_light_swatches(p, sun_dir_ws, sun_w, sw)) {
            imageStore(u_out, p, vec4(hdr_debug_map(sw), 1.0));
            return;
        }
        vec3 view_pos = uv_to_view(uv, center_z);
        vec3 world_pos = (ubo.inv_v_trans.w > 0.5) ? (ubo.inv_v_trans.xyz + vs_to_ws_vec(view_pos)) : vec3(0.0);
        vec3 diag_vis = scene.rgb * 0.22;
        int n_pts = clamp(int(ubo.engine_char_dir.w + 0.5), 0, 8);
        if (ubo.inv_v_trans.w > 0.5) {
            for (int i = 0; i < n_pts; ++i) {
                vec3 pt_pos = ubo.pt_pos_rad[i].xyz;
                float pt_rad = max(ubo.pt_pos_rad[i].w, 0.1);
                vec3 pt_col = ubo.pt_col_int[i].rgb;
                float d = length(world_pos - pt_pos);
                float att = pow(clamp(1.0 - d / pt_rad, 0.0, 1.0), 2.0);
                float ring = smoothstep(0.08, 0.0, abs(d - pt_rad));
                diag_vis += pt_col * (att * 0.55 + ring * 0.20);
            }
        }
        imageStore(u_out, p, vec4(hdr_debug_map(diag_vis), 1.0));
        return;
    }

    uint flags = uint(getc.a * 255.0 + 0.1);
    uint mat_id = flags & 3u;
    // mat_id is flags & 3 and, measured over five frames (handover 202), it splits as
    //   0 = sky/background (flags 0x00) and terrain/grass (0x04, 0x84 - the grass lands here, not in 3),
    //   1 = world props (0x01, 0x11), 2 = characters (0x02, 0x12, 0x42, 0x52; 0x42 is the hair pass, toon row 123),
    //   3 = a tiny character-adjacent class (0.00-0.16% of the screen, toon row 128) - not foliage, not hair.
    // The distance rule below therefore reads "skip distant terrain and sky", which is what it always did.

    // Debug 20: the three readings of the flags byte side by side, so one screenshot answers "what is in this byte".
    // Left third = the whole Etc.a byte, middle third = Etc.a & 7, right third = Etc.b (the toon row the ramp indexes).
    if (dbg == 20) {
        float band_w = ubo.dims.x / 3.0;
        int band = (float(p.x) < band_w) ? 0 : ((float(p.x) < band_w * 2.0) ? 1 : 2);
        vec3 vis = vec3(0.0);
        if (p.y < 16) {
            // Legend strip: the ramp each band is showing, so the colours stay decodable in a saved screenshot.
            float lx = clamp((float(p.x) - float(band) * band_w) / band_w, 0.0, 1.0);
            vis = (band == 1) ? flags7_palette(uint(clamp(floor(lx * 8.0), 0.0, 7.0)))
                              : vec3(floor(lx * 255.0) / 255.0);
        } else if (band == 0) {
            vis = vec3(float(flags) / 255.0);
        } else if (band == 1) {
            vis = flags7_palette(flags & 7u);
        } else {
            vis = vec3(floor(clamp(getc.b, 0.0, 1.0) * 255.0 + 0.5) / 255.0);
        }
        imageStore(u_out, p, vec4(vis, 1.0));
        return;
    }
    if (mat_id == 0u && center_z > 120.0 && dbg != 11 && dbg != 12 && dbg != 19) {
        vec4 far_color = scene;
        if (dbg == 0) far_color.rgb = composite_volume(scene.rgb, uv, center_z);
        imageStore(u_out, p, (dbg == 16) ? vec4(0.0, 0.0, 0.0, 1.0) : far_color);
        return;
    }
    bool is_clay = (dbg == 13);

    if (dbg == 21) {
        const uint eye_dbg_row = uint(clamp(floor(getc.b * 255.0 + 0.5), 0.0, 255.0));
        vec3 eye_dbg = vec3(0.04, 0.04, 0.05);
        if (eye_dbg_row == 1u) eye_dbg = vec3(0.85, 0.75, 0.10);
        if (eye_dbg_row == 1u && mat_id == 2u) {
            // Green: recognised eye pixel; orange tint: the local environment brightness the cornea uses
            // (engine ambient + screen-space GI). Bright orange = bright surroundings, dark = a dim corner.
            vec3 amb_dbg = (ubo.engine_amb_col.w > 0.5) ? max(ubo.engine_amb_col.rgb, vec3(0.0)) : gnd * 0.5;
            vec3 env_dbg = amb_dbg + max(gi_sample.rgb, vec3(0.0)) * 0.5;
            eye_dbg = mix(vec3(0.10, 1.0, 0.30), vec3(1.0, 0.60, 0.10),
                          clamp(dot(env_dbg, vec3(0.299, 0.587, 0.114)) * 1.5, 0.0, 1.0));
        }
        imageStore(u_out, p, vec4(hdr_debug_map(eye_dbg), 1.0));
        return;
    }
    float char_scale = (mat_id == 2u) ? clamp(1.0 - ubo.cfg0.z, 0.0, 1.0) : 1.0;

    vec3 view_pos = uv_to_view(uv, center_z);
    vec3 V_vs = normalize(-view_pos);
    vec3 N_vs = unpack_normal(gnom.rg);
    vec3 R_vs = reflect(-V_vs, N_vs);
    vec3 N_ws = vs_to_ws(N_vs);
    vec3 R_ws = vs_to_ws(R_vs);
    vec3 V_ray_ws = vs_to_ws(normalize(view_pos));
    bool have_world_pos = (ubo.inv_v_trans.w > 0.5 && ubo.inv_v_row0.w > 0.5);
    vec3 world_pos = have_world_pos ? (ubo.inv_v_trans.xyz + vs_to_ws_vec(view_pos)) : vec3(0.0);

    if (dbg == 19) {
        if (mat_id != 2u) {
            imageStore(u_out, p, vec4(0.0, 0.0, 0.0, 1.0));
            return;
        }
        uint drow = uint(clamp(floor(getc.b * 255.0 + 0.5), 0.0, 255.0));
        vec3 dbg_key = normalize(mix(eng_chr_d, eng_sun_d, smoothstep(0.02, 0.25, sun_w)));
        float dtu = clamp(dot(N_ws, dbg_key) * 0.5 + 0.5, 0.0, 1.0);
        vec3 dgrad = toon_grad_color(drow, dtu, toon_grad_day_w(smoothstep(0.08, 0.30, sun_w)), ubo.toon_cfg.z > 0.5);
        imageStore(u_out, p, vec4(hdr_debug_map(pow(max(dgrad, vec3(0.0)), vec3(2.2)) * 1.5), 1.0));
        return;
    }

    const vec3 luma_w = vec3(0.2126, 0.7152, 0.0722);
    vec3 sun_tint = vec3(1.0);
    if (sun_w > 0.001) {
        vec3 sc = max(ubo.engine_sun_col.rgb, vec3(0.0));
        float sl = max(dot(sc, luma_w), 1e-4);
        sun_tint = mix(vec3(1.0), clamp(sc / sl, vec3(0.65), vec3(1.45)), sun_w);
    }
    vec3 albedo_lin = is_clay ? vec3(0.5) : pow(max(gcol.rgb, vec3(0.0)), vec3(2.2));
    Gen2MatResult gm = pbr_eval_material(getc);
    float metalness = gm.m1;
    float roughness = gm.r1;

    // 4.5a-2b) Official ramp placement: the game multiplies the base albedo, so only the diffuse terms are graded and
    // specular/IBL keep their own colour. Mode 2 of toon_cfg.x selects this; mode 1 multiplies the finished rgb below.
    if (!is_clay && mat_id == 2u && ubo.toon_cfg.x > 1.5) {
        uint tg_row = uint(clamp(floor(getc.b * 255.0 + 0.5), 0.0, 255.0));
        vec3 tg_key = normalize(mix(eng_chr_d, eng_sun_d, smoothstep(0.02, 0.25, sun_w)));
        float tg_u = clamp(dot(N_ws, tg_key) * 0.5 + 0.5, 0.0, 1.0);
        float tg_day = toon_grad_day_w(smoothstep(0.08, 0.30, sun_w));
        vec3 tg_grad = pow(max(toon_grad_color(tg_row, tg_u, tg_day, ubo.toon_cfg.z > 0.5), vec3(0.0)), vec3(2.2));
        albedo_lin *= mix(vec3(1.0), tg_grad, clamp(ubo.toon_cfg.y, 0.0, 1.0));
    }

    // Single-source material roughness & albedo (owned by pbr_eval_material + Gen-2 M4 world wetness/foliage).
    float eff_rough = roughness;
    vec3 albedo_wet = albedo_lin;

    // Gen-2 M4 World Wetness & Foliage Softness (single source; retired Gen-1 cfg3.z wetness & relink_rough_floor)
    float m4_wet_mask = 0.0;
    bool m4_is_foliage = (mat_id == 0u && (flags & 0x04u) != 0u);
    if (!is_clay && ubo.gen2_world_cfg0.x > 0.5) {
        float m4_w = clamp(ubo.gen2_world_cfg0.y, 0.0, 1.0);
        if (m4_w > 0.005 && mat_id != 2u && mat_id != 3u) {
            float up_w = smoothstep(0.20, 0.80, N_ws.y);
            float dist_w = 1.0 - smoothstep(140.0, 420.0, center_z);
            m4_wet_mask = m4_w * up_w * dist_w * (m4_is_foliage ? 0.30 : 1.0);
            eff_rough = mix(eff_rough, 0.06, m4_wet_mask * clamp(ubo.gen2_world_cfg0.z, 0.0, 1.0));
            albedo_wet *= mix(1.0, 1.0 - clamp(ubo.gen2_world_cfg0.w, 0.0, 0.6), m4_wet_mask * (1.0 - metalness));
        }
        if (m4_is_foliage && ubo.gen2_world_cfg2.y > 0.005) {
            float f_soft = clamp(ubo.gen2_world_cfg2.y, 0.0, 1.0);
            eff_rough = max(eff_rough, mix(0.48, 0.84, f_soft));
        }
    }

    // World Detail Item 1: Terrain Macro Variation (break grass/rock tiling via world_pos.xz)
    vec3 macro_col_mul = vec3(1.0);
    if (!is_clay && have_world_pos && mat_id != 2u && metalness < 0.25 && center_z < 380.0 && ubo.cfg10.y > 0.001) {
        float mac_fade = smoothstep(0.8, 3.5, center_z) * (1.0 - smoothstep(220.0, 380.0, center_z))
                       * smoothstep(0.18, 0.45, roughness)
                       * mix(0.45, 1.0, smoothstep(0.10, 0.75, abs(N_ws.y)));
        if (mac_fade > 0.005) {
            float n0 = vnoise2(world_pos.xz * 0.06);
            float n1 = vnoise2(world_pos.xz * 0.19 + vec2(17.3, 9.1));
            float m_val = clamp(((n0 * 0.62 + n1 * 0.38) - 0.5) * 3.0, -1.0, 1.0);
            float mac_str = clamp(ubo.cfg10.y, 0.0, 1.5) * mac_fade;
            float luma_mod = 1.0 + m_val * 0.26 * mac_str;
            vec3 tint_mod = mix(vec3(0.91, 0.98, 1.08), vec3(1.09, 1.02, 0.91), m_val * 0.5 + 0.5);
            macro_col_mul = clamp(tint_mod * luma_mod, vec3(0.68), vec3(1.36));
            albedo_wet *= macro_col_mul;
            eff_rough = clamp(eff_rough - m_val * 0.14 * mac_str, 0.04, 0.995);
        }
    }

    float raw_scene_luma = dot(max(scene.rgb, vec3(0.0)), luma_w);

    // Gen-2 M4 Rock / Cliff World-Space Triplanar + Albedo-Coupled Micro-Normal, Mineral Specular & Slope Weathering
    // Combines Nyquist-band-limited 3-band geological triplanar (repairs UV-stretched cliffs & blurry stone paths)
    // with depth-guarded albedo-crack detail coupling (makes 2K BC7 & vanilla rock walls pop in 3D even in caverns).
    vec3 rock_col_mul = vec3(1.0);
    vec3 rock_spec_add = vec3(0.0);
    float rock_tri_cov = 0.0;
    if (!is_clay && have_world_pos && ubo.gen2_world_cfg0.x > 0.5 &&
        (ubo.gen2_world_cfg3.y > 0.005 || ubo.gen2_world_cfg3.z > 0.005) &&
        mat_id != 2u && mat_id != 3u && metalness < 0.30 && center_z < 210.0) {
        float rough_gate = smoothstep(0.28, 0.52, roughness);
        float emis_gate  = 1.0 - smoothstep(1.2, 2.6, raw_scene_luma);
        float foam_gate  = 1.0 - smoothstep(0.68, 0.90, dot(gcol.rgb, luma_w));
        float dist_fade  = smoothstep(0.25, 0.90, center_z) * (1.0 - smoothstep(135.0, 210.0, center_z));
        float cliff_w    = 1.0 - smoothstep(0.32, 0.80, abs(N_ws.y));
        float surf_w     = mix(0.82, 1.0, cliff_w);
        if (m4_is_foliage) {
            float green_ex = gcol.g - max(gcol.r, gcol.b);
            float grass_skip = smoothstep(0.012, 0.08, green_ex) * smoothstep(0.18, 0.55, N_ws.y);
            surf_w = mix(0.78 * (1.0 - grass_skip), 0.96, cliff_w) * (1.0 - grass_skip * 0.92);
        }
        float rock_w = dist_fade * rough_gate * emis_gate * foam_gate * surf_w;
        if (rock_w > 0.01) {
            float tri_str   = clamp(ubo.gen2_world_cfg3.y, 0.0, 1.5);
            float slope_str = clamp(ubo.gen2_world_cfg3.z, 0.0, 1.5);

            // World-space pixel footprint for analytical Nyquist band-limiting (zero distance shimmer)
            float px_world = max(center_z * max(ubo.proj_xy.x * ubo.dims.z, ubo.proj_xy.y * ubo.dims.w) * 2.0, 1e-4);
            float w0 = 1.0 - smoothstep(0.18, 0.45, 0.72 * px_world);
            float w1 = 1.0 - smoothstep(0.18, 0.45, 1.65 * px_world);
            float w2 = 1.0 - smoothstep(0.18, 0.45, 5.20 * px_world);

            vec3 tw = pow(max(abs(N_ws) - 0.15, vec3(0.0)), vec3(4.0));
            tw /= max(tw.x + tw.y + tw.z, 1e-4);
            vec3 grad_ws = vec3(0.0);
            float rock_h = 0.0;
            if (tw.x > 0.04) {
                vec3 rx = rock_plane_eval(world_pos.zy, vec2(0.48, 0.72), w0, w1, w2);
                rock_h += rx.x * tw.x;
                grad_ws += vec3(0.0, rx.z, rx.y) * tw.x;
            }
            if (tw.y > 0.04) {
                vec3 ry = rock_plane_eval(world_pos.xz + vec2(11.3, 5.7), vec2(0.56, 0.56), w0, w1, w2);
                rock_h += ry.x * tw.y;
                grad_ws += vec3(ry.y, 0.0, ry.z) * tw.y;
            }
            if (tw.z > 0.04) {
                vec3 rz = rock_plane_eval(world_pos.xy + vec2(23.1, 19.4), vec2(0.48, 0.72), w0, w1, w2);
                rock_h += rz.x * tw.z;
                grad_ws += vec3(rz.y, rz.z, 0.0) * tw.z;
            }

            // Depth-guarded 4-tap albedo micro-relief coupling (locks onto 2K/vanilla rock cracks without silhouette halo)
            vec3 alb_grad_ws = vec3(0.0);
            float alb_cavity = 0.0;
            float alb_detail = 0.0;
            float alb_dist_w = 1.0 - smoothstep(45.0, 110.0, center_z);
            if (tri_str > 0.005 && alb_dist_w > 0.01) {
                vec2 step_a = ubo.dims.zw * 1.25;
                float z_tol_a = max(center_z * 0.04, 0.15);
                vec2 uvR = clamp(uv + vec2( step_a.x, 0.0), vec2(0.0), vec2(1.0));
                vec2 uvL = clamp(uv - vec2( step_a.x, 0.0), vec2(0.0), vec2(1.0));
                vec2 uvD = clamp(uv + vec2(0.0,  step_a.y), vec2(0.0), vec2(1.0));
                vec2 uvU = clamp(uv - vec2(0.0,  step_a.y), vec2(0.0), vec2(1.0));
                float Lc = dot(gcol.rgb, luma_w);
                float Lr = (abs(textureLod(u_lin_depth, uvR, 0.0).r - center_z) < z_tol_a) ? dot(textureLod(u_gbuf_col, uvR, 0.0).rgb, luma_w) : Lc;
                float Ll = (abs(textureLod(u_lin_depth, uvL, 0.0).r - center_z) < z_tol_a) ? dot(textureLod(u_gbuf_col, uvL, 0.0).rgb, luma_w) : Lc;
                float Ld = (abs(textureLod(u_lin_depth, uvD, 0.0).r - center_z) < z_tol_a) ? dot(textureLod(u_gbuf_col, uvD, 0.0).rgb, luma_w) : Lc;
                float Lu = (abs(textureLod(u_lin_depth, uvU, 0.0).r - center_z) < z_tol_a) ? dot(textureLod(u_gbuf_col, uvU, 0.0).rgb, luma_w) : Lc;
                float dLx = (Lr - Ll) * 0.5;
                float dLy = (Ld - Lu) * 0.5;
                alb_detail = clamp((abs(dLx) + abs(dLy)) * 8.0, 0.0, 1.0) * alb_dist_w;
                alb_cavity = clamp(Lc - 0.25 * (Lr + Ll + Ld + Lu), -0.22, 0.22) * alb_dist_w;
                vec3 cam_R = vs_to_ws(vec3(1.0, 0.0, 0.0));
                vec3 cam_U = vs_to_ws(vec3(0.0, 1.0, 0.0));
                alb_grad_ws = (cam_R * dLx - cam_U * dLy) * (3.8 * alb_dist_w);
            }

            vec3 N_orig = N_ws;
            // Smart synergy: blurry low-detail stone gets full triplanar; crisp 2K rock walls couple strongly with albedo cracks
            vec3 combined_grad = grad_ws * mix(1.0, 0.58, alb_detail) + alb_grad_ws;
            vec3 tang_grad = clamp(combined_grad - N_orig * dot(combined_grad, N_orig), vec3(-1.8), vec3(1.8));
            float eff_tri = tri_str * rock_w;
            vec3 N_rock = normalize(N_orig - tang_grad * (0.85 * eff_tri));
            N_ws = N_rock;
            R_ws = reflect(V_ray_ws, N_ws);
            rock_tri_cov = clamp(eff_tri, 0.0, 1.0);

            // Cavern/shade-aware directional relief: blends top-down skylight key with sun key
            vec3 sky_key_dir = normalize(vec3(sun_dir_ws.x * 0.35, 0.90, sun_dir_ws.z * 0.35));
            float sun_direct_w = sun_w * (have_sm ? mix(0.30, 1.0, sun_vis) : 1.0);
            vec3 key_dir = normalize(mix(sky_key_dir, sun_dir_ws, sun_direct_w));
            float key_energy = mix(0.65, 1.0, sun_direct_w);

            float ndl_orig = max(dot(N_orig, key_dir), 0.0);
            float ndl_rock = max(dot(N_rock, key_dir), 0.0);
            float d_ndl = ((ndl_rock - ndl_orig) / max(ndl_orig + 0.22, 0.22)) * key_energy;
            float d_sky = (N_rock.y - N_orig.y) * 0.65;
            float cav_total = clamp(rock_h * 1.45 + alb_cavity * 2.2, -0.65, 0.65);
            float rock_shade = clamp(1.0 + (d_ndl * 0.85 + d_sky * 0.45 + cav_total * 0.55) * eff_tri, 0.48, 1.58);
            rock_col_mul *= vec3(rock_shade);

            // Exposed mineral cleavage planes get crisper roughness & directional micro-specular catchlight
            float ridge_mask = smoothstep(-0.04, 0.26, cav_total);
            eff_rough = mix(eff_rough, max(eff_rough * 0.52, 0.28), ridge_mask * clamp(eff_tri, 0.0, 1.0) * 0.72);
            eff_rough = clamp(eff_rough + max(-cav_total, 0.0) * 0.12 * eff_tri, 0.08, 0.995);

            vec3 H_rk = normalize(key_dir + (-V_ray_ws));
            float rk_spec = pow(max(dot(N_rock, H_rk), 0.0), mix(18.0, 56.0, ridge_mask));
            float rk_fres = pow(1.0 - max(dot(N_rock, -V_ray_ws), 0.0), 3.5);
            vec3 rk_env = mix(hor, zen, clamp(R_ws.y * 0.5 + 0.5, 0.0, 1.0));
            vec3 rk_light_col = mix(rk_env * 0.90, sun_tint * max(hor, vec3(0.45)), sun_direct_w * 0.55);
            float rk_spec_luma = clamp(raw_scene_luma, 0.04, 0.85);
            rock_spec_add = rk_light_col * (rk_spec * 0.24 * (0.40 + 0.60 * ridge_mask) + rk_fres * 0.14 * ridge_mask)
                          * eff_tri * key_energy * rk_spec_luma;

            // Cliff Ledge Moss/Damp Transition, Steep Strata Fracture Seams & Vertical Runoff Sheen
            if (slope_str > 0.005) {
                float eff_slope = slope_str * rock_w;
                float patch_n = vnoise2(world_pos.xz * 0.14 + vec2(4.2, 8.9)) * 0.65
                              + vnoise2(world_pos.xz * 0.42 + vec2(7.1, 3.3)) * 0.35;
                float damp_w = clamp(ubo.gen2_world_cfg0.y, 0.0, 1.0);
                // Upward-facing cliff ledges & stone paths: organic moss/lichen & damp porous darkening
                float ledge_w = smoothstep(0.40, 0.82, N_rock.y)
                              * smoothstep(0.30, 0.72, patch_n - cav_total * 0.35);
                float gnd_green = clamp((gnd.g - max(gnd.r, gnd.b)) * 7.0 + 0.18, 0.0, 1.0);
                vec3 moss_tint = mix(vec3(0.68, 0.73, 0.78), vec3(0.58, 0.78, 0.54), max(gnd_green, damp_w * 0.35));
                vec3 ledge_mul = mix(vec3(1.0), moss_tint, ledge_w * clamp(eff_slope * 0.52, 0.0, 0.68));
                rock_col_mul *= ledge_mul;
                albedo_wet *= ledge_mul;
                eff_rough = mix(eff_rough, max(eff_rough * 0.60, 0.22), ledge_w * clamp(eff_slope * (0.28 + 0.55 * damp_w), 0.0, 0.75));

                // Steep cliff deep strata crevices + domain-warped humid/rain mineral runoff streaks
                float seam_w = smoothstep(0.04, -0.26, rock_h) * cliff_w;
                rock_col_mul *= (1.0 - seam_w * clamp(eff_slope * 0.46, 0.0, 0.55));
                float base_damp = max(damp_w, 0.32);
                float streak_warp = (vnoise2(vec2((world_pos.x - world_pos.z) * 0.22, world_pos.y * 0.18)) - 0.5) * 1.4;
                float streak_n = vnoise2(vec2((world_pos.x + world_pos.z) * 0.55 + streak_warp, world_pos.y * 0.14));
                float wet_cliff = cliff_w * base_damp * smoothstep(0.38, 0.78, streak_n) * clamp(eff_slope, 0.0, 1.2);
                rock_col_mul *= (1.0 - wet_cliff * 0.24);
                eff_rough = mix(eff_rough, max(eff_rough * 0.45, 0.14), wet_cliff * 0.70);
                rock_spec_add += rk_env * (rk_fres * 0.20 + rk_spec * 0.18) * wet_cliff * rk_spec_luma;
            }
        }
    }

    // Gen-2 M4 Grass & Foliage (0x04 / 0x84) World-Space Tuft Relief, Albedo Blade Coupling & Root Contact Darkening
    // Breaks flat card/terrain uniformity via Nyquist-band-limited clump relief, root-to-tip stratification, and lush shadow depth.
    vec3 veg_col_mul = vec3(1.0);
    float m4_veg_w = 0.0;
    float m4_veg_tip = 0.5;
    if (!is_clay && ubo.gen2_world_cfg0.x > 0.5 && m4_is_foliage && metalness < 0.25 && center_z < 150.0) {
        // Select green, yellow-green, and Uraya emerald/teal vegetation while rejecting gray rock, brown dirt, and white foam
        float veg_chroma = smoothstep(0.018, 0.090, gcol.g - max(gcol.r * 0.92, gcol.b * 0.96));
        float veg_rough_g = smoothstep(0.24, 0.48, roughness);
        float veg_emis_g  = 1.0 - smoothstep(1.2, 2.5, raw_scene_luma);
        float veg_foam_g  = 1.0 - smoothstep(0.70, 0.90, dot(gcol.rgb, luma_w));
        m4_veg_w = veg_chroma * veg_rough_g * veg_emis_g * veg_foam_g;
        float base_tip = clamp(smoothstep(0.28, 0.88, ao) * mix(0.65, 1.0, cs), 0.0, 1.0);
        m4_veg_tip = base_tip;

        float veg_dep_str = clamp(ubo.gen2_world_cfg3.w, 0.0, 1.5);
        if (have_world_pos && veg_dep_str > 0.005 && m4_veg_w > 0.01 && center_z < 130.0) {
            float veg_dist = smoothstep(0.20, 0.75, center_z) * (1.0 - smoothstep(75.0, 130.0, center_z));
            float eff_veg = veg_dep_str * m4_veg_w * veg_dist * (1.0 - rock_tri_cov * 0.85);
            if (eff_veg > 0.01) {
                float px_world_v = max(center_z * max(ubo.proj_xy.x * ubo.dims.z, ubo.proj_xy.y * ubo.dims.w) * 2.0, 1e-4);
                float gw0 = 1.0 - smoothstep(0.18, 0.45, 1.15 * px_world_v);
                float gw1 = 1.0 - smoothstep(0.18, 0.45, 3.80 * px_world_v);
                vec3 gt = grass_tuft_eval(world_pos.xz, gw0, gw1);
                vec3 tuft_grad_ws = vec3(gt.y, 0.0, gt.z);

                // Depth-guarded 4-tap albedo blade-edge micro-relief (locks onto 2K BC7 & vanilla grass blades without silhouette halo)
                vec3 veg_alb_grad = vec3(0.0);
                float veg_alb_cav = 0.0;
                float veg_alb_det = 0.0;
                float veg_alb_dist = 1.0 - smoothstep(28.0, 62.0, center_z);
                if (veg_alb_dist > 0.01) {
                    vec2 step_v = ubo.dims.zw * 1.15;
                    float z_tol_v = max(center_z * 0.035, 0.12);
                    vec2 uvR = clamp(uv + vec2( step_v.x, 0.0), vec2(0.0), vec2(1.0));
                    vec2 uvL = clamp(uv - vec2( step_v.x, 0.0), vec2(0.0), vec2(1.0));
                    vec2 uvD = clamp(uv + vec2(0.0,  step_v.y), vec2(0.0), vec2(1.0));
                    vec2 uvU = clamp(uv - vec2(0.0,  step_v.y), vec2(0.0), vec2(1.0));
                    float Lc = dot(gcol.rgb, luma_w);
                    float Lr = (abs(textureLod(u_lin_depth, uvR, 0.0).r - center_z) < z_tol_v) ? dot(textureLod(u_gbuf_col, uvR, 0.0).rgb, luma_w) : Lc;
                    float Ll = (abs(textureLod(u_lin_depth, uvL, 0.0).r - center_z) < z_tol_v) ? dot(textureLod(u_gbuf_col, uvL, 0.0).rgb, luma_w) : Lc;
                    float Ld = (abs(textureLod(u_lin_depth, uvD, 0.0).r - center_z) < z_tol_v) ? dot(textureLod(u_gbuf_col, uvD, 0.0).rgb, luma_w) : Lc;
                    float Lu = (abs(textureLod(u_lin_depth, uvU, 0.0).r - center_z) < z_tol_v) ? dot(textureLod(u_gbuf_col, uvU, 0.0).rgb, luma_w) : Lc;
                    float dLx = (Lr - Ll) * 0.5;
                    float dLy = (Ld - Lu) * 0.5;
                    veg_alb_det = clamp((abs(dLx) + abs(dLy)) * 7.5, 0.0, 1.0) * veg_alb_dist;
                    veg_alb_cav = clamp(Lc - 0.25 * (Lr + Ll + Ld + Lu), -0.20, 0.20) * veg_alb_dist;
                    vec3 cam_R = vs_to_ws(vec3(1.0, 0.0, 0.0));
                    vec3 cam_U = vs_to_ws(vec3(0.0, 1.0, 0.0));
                    veg_alb_grad = (cam_R * dLx - cam_U * dLy) * (3.2 * veg_alb_dist);
                }

                // Soft organic normal perturbation (plush botanical clumps, never rocky)
                vec3 N_veg_orig = N_ws;
                vec3 comb_vgrad = tuft_grad_ws * mix(1.0, 0.55, veg_alb_det) + veg_alb_grad;
                vec3 tang_vgrad = clamp(comb_vgrad - N_veg_orig * dot(comb_vgrad, N_veg_orig), vec3(-1.35), vec3(1.35));
                vec3 N_veg = normalize(N_veg_orig - tang_vgrad * (0.52 * eff_veg));
                N_ws = N_veg;
                R_ws = reflect(V_ray_ws, N_ws);
                rock_tri_cov = max(rock_tri_cov, clamp(eff_veg, 0.0, 1.0));

                // Root-to-tip stratification combining XeGTAO, contact shadow, tuft height & blade cavity
                float micro_h = clamp(gt.x * 1.55 + veg_alb_cav * 2.4, -0.55, 0.55);
                m4_veg_tip = clamp(base_tip * 0.62 + (micro_h * 0.5 + 0.5) * 0.38, 0.0, 1.0);
                float root_w = pow(clamp(1.0 - m4_veg_tip, 0.0, 1.0), 1.35);

                // Root contact darkening with lush deep-emerald shadow saturation (avoids muddy gray roots)
                float root_dk = clamp(root_w * eff_veg * 0.42, 0.0, 0.44);
                vec3 root_mul = mix(vec3(1.0), vec3(0.62, 0.72, 0.66), root_dk);

                // Directional tuft micro-relief & gentle sunlit crown lift (cavern & overcast safe)
                vec3 vsky_dir = normalize(vec3(sun_dir_ws.x * 0.30, 0.92, sun_dir_ws.z * 0.30));
                float vsun_w = sun_w * (have_sm ? mix(0.25, 1.0, sun_vis) : 1.0);
                vec3 vkey_dir = normalize(mix(vsky_dir, sun_dir_ws, vsun_w));
                float vndl0 = max(dot(N_veg_orig, vkey_dir), 0.0);
                float vndl1 = max(dot(N_veg, vkey_dir), 0.0);
                float vd_ndl = ((vndl1 - vndl0) / max(vndl0 + 0.28, 0.28)) * mix(0.60, 1.0, vsun_w);
                float vd_sky = (N_veg.y - N_veg_orig.y) * 0.45;
                float tip_lift = smoothstep(0.52, 0.96, m4_veg_tip) * 0.14 * mix(0.55, 1.0, vsun_w);
                float veg_shade = clamp(1.0 + (vd_ndl * 0.52 + vd_sky * 0.35 + tip_lift) * eff_veg, 0.62, 1.34);
                vec3 tip_tint = mix(vec3(1.0), vec3(1.04, 1.06, 0.93), smoothstep(0.55, 0.95, m4_veg_tip) * clamp(eff_veg * vsun_w * 0.55, 0.0, 0.55));
                veg_col_mul = root_mul * tip_tint * veg_shade;
            }
        }
    }

    // World Detail Item 2: <22 m Procedural Triplanar Micro-Normals (crisp close-up rock/wall relief)
    // Smoothly yields where M4 Rock Triplanar is active to avoid double-bumping.
    float micro_shade_mul = 1.0;
    if (!is_clay && have_world_pos && mat_id != 2u && mat_id != 3u && metalness < 0.45 && center_z < 22.0 && ubo.cfg10.z > 0.001 && rock_tri_cov < 0.95) {
        float micro_fade = (1.0 - smoothstep(10.0, 22.0, center_z)) * smoothstep(0.25, 0.90, center_z)
                         * smoothstep(0.15, 0.42, roughness) * (1.0 - rock_tri_cov * 0.90);
        if (micro_fade > 0.005) {
            vec3 tw = pow(abs(N_ws), vec3(4.0));
            tw /= max(tw.x + tw.y + tw.z, 1e-4);
            const float m_scale = 3.5;
            const float m_eps = 0.05;
            const float inv_eps = 1.0 / m_eps;
            vec3 grad_ws = vec3(0.0);
            float h_avg = 0.0;
            if (tw.x > 0.08) {
                vec2 p_x = world_pos.yz * m_scale;
                float hc = vnoise2(p_x) * 0.74 + vnoise2(p_x * 3.0) * 0.26;
                float hy = vnoise2(p_x + vec2(m_eps, 0.0)) * 0.74 + vnoise2((p_x + vec2(m_eps, 0.0)) * 3.0) * 0.26;
                float hz = vnoise2(p_x + vec2(0.0, m_eps)) * 0.74 + vnoise2((p_x + vec2(0.0, m_eps)) * 3.0) * 0.26;
                grad_ws += vec3(0.0, (hc - hy) * inv_eps, (hc - hz) * inv_eps) * tw.x;
                h_avg += hc * tw.x;
            }
            if (tw.y > 0.08) {
                vec2 p_y = world_pos.xz * m_scale + vec2(11.3, 5.7);
                float hc = vnoise2(p_y) * 0.74 + vnoise2(p_y * 3.0) * 0.26;
                float hx = vnoise2(p_y + vec2(m_eps, 0.0)) * 0.74 + vnoise2((p_y + vec2(m_eps, 0.0)) * 3.0) * 0.26;
                float hz = vnoise2(p_y + vec2(0.0, m_eps)) * 0.74 + vnoise2((p_y + vec2(0.0, m_eps)) * 3.0) * 0.26;
                grad_ws += vec3((hc - hx) * inv_eps, 0.0, (hc - hz) * inv_eps) * tw.y;
                h_avg += hc * tw.y;
            }
            if (tw.z > 0.08) {
                vec2 p_z = world_pos.xy * m_scale + vec2(23.1, 19.4);
                float hc = vnoise2(p_z) * 0.74 + vnoise2(p_z * 3.0) * 0.26;
                float hx = vnoise2(p_z + vec2(m_eps, 0.0)) * 0.74 + vnoise2((p_z + vec2(m_eps, 0.0)) * 3.0) * 0.26;
                float hy = vnoise2(p_z + vec2(0.0, m_eps)) * 0.74 + vnoise2((p_z + vec2(0.0, m_eps)) * 3.0) * 0.26;
                grad_ws += vec3((hc - hx) * inv_eps, (hc - hy) * inv_eps, 0.0) * tw.z;
                h_avg += hc * tw.z;
            }
            vec3 tang_grad = clamp(grad_ws - N_ws * dot(grad_ws, N_ws), vec3(-1.5), vec3(1.5));
            float micro_str = clamp(ubo.cfg10.z, 0.0, 1.5) * micro_fade;
            N_ws = normalize(N_ws + tang_grad * (0.42 * micro_str));
            R_ws = reflect(V_ray_ws, N_ws);
            vec3 key_micro_dir = normalize(mix(vec3(0.25, 0.85, 0.35), sun_dir_ws, sun_w));
            float key_rel = dot(tang_grad, key_micro_dir) * mix(0.65, 1.0, sun_w) * (have_sm ? mix(0.45, 1.0, sun_vis) : 1.0);
            float cav_rel = (h_avg - 0.5) * 0.22;
            micro_shade_mul = clamp(1.0 + (key_rel * 0.26 + cav_rel) * micro_str, 0.72, 1.32);
        }
    }

    float char_metal = (mat_id == 2u) ? smoothstep(0.20, 0.55, metalness) : 0.0;
    float char_skin = 0.0;
    if (mat_id == 2u) {
        float nonmetal = 1.0 - smoothstep(0.02, 0.15, metalness);
        float warm_rg = smoothstep(0.02, 0.08, gcol.r - gcol.g);
        float warm_gb = smoothstep(-0.01, 0.05, gcol.g - gcol.b);
        float bright_r = smoothstep(0.38, 0.58, gcol.r);
        float sat_ok = 1.0 - smoothstep(0.42, 0.65, gcol.r - gcol.b);
        char_skin = nonmetal * warm_rg * warm_gb * bright_r * sat_ok;
    }
    uint char_toon_row_early = uint(getc.b * 256.0);
    bool is_char_eye_early = (!is_clay && mat_id == 2u && char_toon_row_early == 1u && metalness < 0.15 && center_z < 10.0);
    float eye_exempt = (is_char_eye_early && ubo.gen2_char_cfg0.x > 0.5) ? 1.0 : 0.0;

    float char_armor_spec = max(ubo.cfg9.y, 0.5);
    float char_cs_scale = (mat_id == 2u)
        ? mix(mix(ubo.cfg9.x, char_scale * 0.35, char_skin), max(ubo.cfg9.x, 0.85), char_metal) * mix(1.0, 0.08, eye_exempt)
        : 1.0;
    float char_ao_scale = (mat_id == 2u)
        ? mix(mix(char_scale, char_scale * 0.45, char_skin),
              max(char_scale, 0.85), char_metal) * mix(1.0, 0.12, eye_exempt)
        : 1.0;
    float char_sky_scale = (mat_id == 2u)
        ? mix(mix(char_scale, char_scale * 0.65, char_skin), max(char_scale, 0.85), char_metal) * mix(1.0, 0.15, eye_exempt)
        : 1.0;

    float raw_albedo_luma = max(dot(pow(max(gcol.rgb, vec3(0.0)), vec3(2.2)), luma_w), 0.04);
    float est_lit = clamp(raw_scene_luma / raw_albedo_luma, 0.0, 2.0);
    vec3 out_rgb = is_clay ? vec3(0.42 * clamp(est_lit, 0.15, 1.35)) : (scene.rgb * macro_col_mul * micro_shade_mul * rock_col_mul * veg_col_mul);
    if (!is_clay) {
        out_rgb += rock_spec_add / (vec3(1.0) + max(out_rgb, vec3(0.0)) * 0.85);
    }

    // World Detail Item 3: Gentle De-lighting Shadow Recovery (prevents double-darkening with GTAO)
    if (!is_clay && ubo.cfg10.w > 0.001) {
        float dark_band = smoothstep(0.01, 0.08, est_lit) * (1.0 - smoothstep(0.28, 0.72, est_lit));
        float dl_char = (mat_id == 2u) ? (0.35 * (1.0 - 0.50 * char_skin)) : 1.0;
        float dl_day = have_engine_lights ? mix(0.75, 1.0, sun_w) : 1.0;
        out_rgb *= 1.0 + dark_band * clamp(ubo.cfg10.w, 0.0, 1.0) * 0.75 * dl_char * dl_day;
    }

    vec3 sky_tint_src = mix(zen, hor, 0.35) + vec3(0.04, 0.08, 0.20);
    vec3 cool_hue = sky_tint_src / max(dot(sky_tint_src, luma_w), 1e-4);
    cool_hue = clamp(cool_hue, vec3(0.72), vec3(1.28));

    // 1) Multi-bounce XeGTAO & Screen-Space Contact Shadows (single source)
    if (ubo.cfg1.y > 0.5 && ubo.cfg0.x > 0.001) {
        float eff_ao = mix(1.0, ao, clamp(ubo.cfg0.x * char_ao_scale, 0.0, 1.0));
        out_rgb *= multi_bounce_ao(is_clay ? vec3(0.5) : gcol.rgb, eff_ao);
    }
    if (ubo.cfg1.z > 0.5 && ubo.cfg0.y > 0.001) {
        float eff_cs = mix(1.0, cs, clamp(ubo.cfg0.y * char_cs_scale, 0.0, 1.0));
        out_rgb *= eff_cs;
    }

    // 2) Unified Sky IBL Directional Grounding & Shadow Micro-Contrast (R2: merged Skylighting into Sky IBL, indoor-aware)
    bool g2_light_en = (ubo.gen2_light_cfg0.x > 0.5);
    float g2_pt_spec_scale = g2_light_en ? clamp(ubo.gen2_light_cfg0.z, 0.0, 2.0) : 1.0;
    float g2_dedup = g2_light_en ? clamp(ubo.gen2_light_cfg0.w, 0.0, 1.0) : 0.0;
    float g2_night_floor = g2_light_en ? clamp(ubo.gen2_light_cfg1.x, 0.0, 0.50) : 0.0;
    float sky_vis = clamp(N_ws.y * 0.5 + 0.5, 0.0, 1.0) * ao;
    float g2_indoor_w = 0.0;
    if (g2_light_en) {
        if (ubo.gen2_light_cfg1.y >= -0.001) {
            g2_indoor_w = clamp(ubo.gen2_light_cfg1.y, 0.0, 1.0);
        } else {
            float no_sun_w = have_sm ? (1.0 - sun_w) * (1.0 - sun_vis * 0.5) : (1.0 - sun_w);
            g2_indoor_w = clamp((1.0 - smoothstep(0.15, 0.65, sky_vis)) * no_sun_w * 0.75, 0.0, 0.85);
        }
    }
    if (ubo.cfg3.x > 0.5 && ubo.cfg4.x > 0.001) {
        float sky_str = ubo.cfg4.x * mix(1.0, 0.25, g2_indoor_w);
        float sky_mod = mix(1.0 - 0.30 * sky_str * char_sky_scale, 1.0 + 0.16 * sky_str * char_sky_scale, sky_vis);
        vec3 cool_zen = normalize(zen) * 1.35;
        vec3 shadow_tint = mix(vec3(1.0), cool_zen, clamp((1.0 - sky_vis) * 0.18 * sky_str * char_sky_scale, 0.0, 0.45));
        out_rgb = out_rgb * sky_mod * shadow_tint;
    }
    if (ubo.cfg3.x > 0.5 && ubo.cfg4.y > 0.001) {
        float char_sc_w = (mat_id == 2u) ? mix(char_scale * 0.25 * (1.0 - 0.6 * char_skin), 0.70, char_metal) * (1.0 - eye_exempt) : 1.0;
        float sc = clamp(ubo.cfg4.y, 0.0, 1.0) * char_sc_w;
        float lum = max(dot(out_rgb, luma_w), 1e-4);
        float target_lum = pow(lum / 0.18, 1.0 + sc * 0.42) * 0.18;
        out_rgb *= mix(1.0, clamp(target_lum / lum, 0.45, 1.85), sc);
    }

    // 3) SSGI indirect colored light bounce
    if (ubo.cfg1.w > 0.5 && ubo.cfg2.x > 0.001) {
        vec3 gi_rgb = max(gi_sample.rgb, vec3(0.0));
        float luma = dot(gi_rgb, luma_w);
        vec3 gi_sat = max(mix(vec3(luma), gi_rgb, ubo.cfg2.y), vec3(0.0));
        float gi_char = (mat_id == 2u) ? mix(0.20, 1.0, char_scale) * mix(1.0, 0.18, eye_exempt) : 1.0;
        out_rgb += gi_sat * albedo_wet * (1.0 - metalness * 0.85) * ubo.cfg2.x * gi_char;
    }

    // 4) Unified Sky IBL + SSR specular reflections
    vec3 F0 = mix(vec3(0.04), albedo_wet, metalness);
    float NdotV = clamp(dot(N_vs, V_vs), 0.0, 1.0);
    vec3 F = F0 + (max(vec3(1.0 - eff_rough), F0) - F0) * pow(1.0 - NdotV, 5.0);

    float smooth_f = clamp(1.0 - eff_rough, 0.0, 1.0);
    vec3 hemi_sky = (R_ws.y >= 0.0)
        ? mix(hor, zen, pow(clamp(R_ws.y, 0.0, 1.0), 0.65))
        : mix(hor, gnd, pow(clamp(-R_ws.y, 0.0, 1.0), 0.55));
    float sun_glint = pow(max(dot(R_ws, sun_dir_ws), 0.0), mix(128.0, 8.0, eff_rough)) * (smooth_f * smooth_f);
    if (have_engine_lights) {
        sun_glint *= mix(0.20, 1.0, sun_w);
    }
    if (have_sm) {
        sun_glint *= mix(1.0, mix(0.15, 1.0, sun_vis * mix(1.0, cs, 0.6)), sun_w);
    }
    vec3 sky_ibl_col = min(hemi_sky, vec3(0.55)) + min(max(hor, vec3(0.35)) * sun_tint, vec3(0.75)) * (sun_glint * 0.90);
    float dist_nonmetal = 1.0 - smoothstep(30.0, 110.0, center_z);
    float dist_metal = 1.0 - smoothstep(80.0, 260.0, center_z);
    float refl_dist = mix(dist_nonmetal, dist_metal, smoothstep(0.25, 0.55, metalness));
    // The old "mat_id == 3 means foliage, so cut its IBL to 0.25" rule is gone. Five captured frames (grass / hair
    // closeup / heel closeup / pure sky / looking straight down, in-game 14:02 through 01:09) put mat_id 3 at 0.00-0.16%
    // of the screen and never on vegetation: grass and terrain are mat_id 0 with flags 0x04/0x84, sky is 0x00, world
    // props 0x01/0x11 and characters 0x02/0x12/0x42/0x52. See docs/internal/handover 202.
    float spec_occ = mix(0.25, 1.0, ao) * (smooth_f * smooth_f) * refl_dist;
    float night_ibl = have_engine_lights ? mix(mix(0.55, 1.0, smoothstep(0.25, 0.55, metalness)), 1.0, sun_w) : 1.0;
    float g2_ibl_atten = g2_light_en ? mix(1.0, 0.30, g2_indoor_w) : 1.0;
    vec3 ibl_refl = (ubo.cfg3.x > 0.5) ? (sky_ibl_col * spec_occ * ubo.cfg3.y * night_ibl * g2_ibl_atten) : vec3(0.0);

    float ssr_a = (ubo.cfg2.z > 0.5) ? clamp(ssr_sample.a * ubo.cfg2.w * refl_dist * smooth_f, 0.0, 1.0) : 0.0;
    vec3 final_refl = (ubo.cfg3.x > 0.5)
        ? mix(ibl_refl, max(ssr_sample.rgb, vec3(0.0)), ssr_a)
        : (max(ssr_sample.rgb, vec3(0.0)) * ssr_a);
    float nonmetal_refl = char_scale * 0.18 * (1.0 - 0.75 * char_skin);
    float refl_char = (mat_id == 2u)
        ? mix(nonmetal_refl, clamp(0.90 * char_armor_spec, 0.0, 1.5), smoothstep(0.30, 0.60, metalness))
        : 1.0;
    vec3 refl_w = clamp(F * refl_char * gm.spec_scale, vec3(0.0), vec3(0.95));

    if (dbg == 11) {
        if (p.y >= 16 && p.y < 52 && p.x >= 16 && p.x < 160) {
            int slot = (p.x - 16) / 36;
            vec3 sw = (slot == 0) ? zen : (slot == 1) ? hor : (slot == 2) ? gnd : (sun_dir_ws * 0.5 + 0.5);
            imageStore(u_out, p, vec4(hdr_debug_map(sw), 1.0));
            return;
        }
        imageStore(u_out, p, vec4(hdr_debug_map(final_refl * refl_w), 1.0));
        return;
    }

    if (!is_clay && ((ubo.cfg3.x > 0.5 && ubo.cfg3.y > 0.001) || ssr_a > 0.001)) {
        out_rgb = mix(out_rgb, final_refl, refl_w * 0.65);
    }

    // 4.2) Top-8 Engine Dynamic Point-Light Local PBR Shading (R2: Pure GGX Specular; diffuse owned solely by native deferred)
    vec3 pt_pbr_out = vec3(0.0);
    float best_pt_score = 0.0;
    vec3 best_pt_dir_ws = vec3(0.0, 1.0, 0.0);
    vec3 best_pt_col = vec3(1.0, 0.65, 0.35);
    if (((!is_clay && ubo.cfg8.w > 0.001) || dbg == 16) && ubo.inv_v_trans.w > 0.5) {
        int n_pts = clamp(int(ubo.engine_char_dir.w + 0.5), 0, 8);
        if (n_pts > 0) {
            vec3 V_ws = -V_ray_ws;
            float pt_rough = clamp(max(eff_rough, 0.16), 0.16, 0.995);
            float a = pt_rough * pt_rough;
            float a2 = a * a;
            float k = ((pt_rough + 1.0) * (pt_rough + 1.0)) * 0.125;
            float Gv = NdotV / (NdotV * (1.0 - k) + k);
            float pt_spec_char = (mat_id == 2u)
                ? mix(char_scale * 0.20 * (1.0 - 0.65 * char_skin), char_armor_spec, char_metal)
                : gm.spec_scale;
            float metal_pt_boost = mix(0.55, 1.85, smoothstep(0.25, 0.70, metalness));
            vec3 pt_accum = vec3(0.0);
            for (int i = 0; i < n_pts; ++i) {
                vec3 to_l = ubo.pt_pos_rad[i].xyz - world_pos;
                float dist2 = dot(to_l, to_l);
                float rad = max(ubo.pt_pos_rad[i].w, 0.25);
                if (dist2 >= rad * rad || dist2 <= 1e-5) continue;
                float ratio = sqrt(dist2) / rad;
                float r2 = ratio * ratio;
                float win = clamp(1.0 - r2 * r2, 0.0, 1.0);
                float att = (win * win) / (1.0 + dist2 / max(rad * rad * 0.22, 1.0));

                vec3 L_ws = to_l * inversesqrt(dist2);
                float raw_nl = dot(N_ws, L_ws);
                float NdotL = max(raw_nl, 0.0);
                vec3 spec = vec3(0.0);
                if (NdotL > 0.0) {
                    vec3 H = normalize(V_ws + L_ws);
                    float NdotH = max(dot(N_ws, H), 0.0);
                    float VdotH = max(dot(V_ws, H), 0.0);
                    float denom = NdotH * NdotH * (a2 - 1.0) + 1.0;
                    float D = a2 / max(3.14159265 * denom * denom, 1e-5);
                    float Gl = NdotL / (NdotL * (1.0 - k) + k);
                    vec3 F_pt = F0 + (1.0 - F0) * pow(1.0 - VdotH, 5.0);
                    spec = min((D * Gv * Gl * F_pt) / max(4.0 * NdotV * NdotL, 1e-4), vec3(4.5));
                }

                vec3 raw_lcol = max(ubo.pt_col_int[i].rgb, vec3(0.0));
                float lmax = max(raw_lcol.r, max(raw_lcol.g, raw_lcol.b));
                vec3 lcol = raw_lcol / (1.0 + lmax * 0.15);
                if (!(rad > 45.0 && ubo.pt_col_int[i].w < 0.15)) {
                    float pt_sc = ubo.pt_col_int[i].w * att;
                    if (pt_sc > best_pt_score) {
                        best_pt_score = pt_sc;
                        best_pt_dir_ws = L_ws;
                        best_pt_col = lcol;
                    }
                }
                pt_accum += lcol * att * (spec * NdotL * pt_spec_char * metal_pt_boost * g2_pt_spec_scale) * mix(0.35, 1.0, ao);
            }
            float pt_cs_vis = (ubo.cfg1.z > 0.5 && sun_w < 0.15) ? mix(0.25, 1.0, cs) : 1.0;
            pt_pbr_out = min(pt_accum * ubo.cfg8.w * pt_cs_vis, vec3(3.0));
            out_rgb += pt_pbr_out;
        }
    }
    if (dbg == 16) {
        imageStore(u_out, p, vec4(hdr_debug_map(pt_pbr_out), 1.0));
        return;
    }

    // 4.3) Outdoor Night Moonlight Fallback (yields to local point lights)
    if (!is_clay && ubo.cfg9.w > 0.001 && sun_w < 0.25 && have_engine_lights && ubo.engine_sun_dir.y > 0.08) {
        float night_w = (1.0 - smoothstep(0.0, 0.25, sun_w)) * smoothstep(0.08, 0.22, ubo.engine_sun_dir.y);
        float pt_luma = dot(pt_pbr_out, luma_w);
        float moon_yield = 1.0 - smoothstep(0.02, 0.14, pt_luma);
        vec3 moon_dir_ws = normalize(ubo.engine_sun_dir.xyz);
        vec3 moon_col = max(ubo.engine_sun_col.rgb, vec3(0.14, 0.24, 0.42));
        float m_ndotl = max(dot(N_ws, moon_dir_ws), 0.0);
        float m_spec = pow(max(dot(R_ws, moon_dir_ws), 0.0), mix(96.0, 12.0, eff_rough)) * (smooth_f * smooth_f);
        float m_char_spec = (mat_id == 2u) ? mix(0.25 * (1.0 - 0.6 * char_skin), char_armor_spec, char_metal) : 1.0;
        vec3 moon_diff = albedo_wet * (1.0 - metalness * 0.85) * m_ndotl * 0.065 * ((mat_id == 2u) ? 0.55 : 1.0);
        vec3 moon_spec_c = F * m_spec * 0.35 * m_char_spec * refl_dist;
        float moon_vis = mix(0.30, 1.0, ao) * ((ubo.cfg1.z > 0.5) ? mix(0.35, 1.0, cs) : 1.0);
        float g2_moon_atten = g2_light_en ? mix(1.0, 0.15, g2_indoor_w) : 1.0;
        out_rgb += moon_col * (moon_diff + moon_spec_c) * moon_vis * night_w * moon_yield * ubo.cfg9.w * g2_moon_atten;
    }

    // 4.4) Gen-2 M2 Night Contrast & Native/PBR Double-Lighting Suppression (non-character world surfaces only)
    if (!is_clay && g2_light_en && mat_id != 2u && sun_w < 0.25) {
        float g2_night_w = 1.0 - smoothstep(0.0, 0.25, sun_w);
        if (g2_night_floor > 0.001) {
            float dark_w = (1.0 - smoothstep(0.06, 0.55, est_lit)) * g2_night_w;
            out_rgb *= mix(1.0, 1.0 - g2_night_floor, dark_w);
        }
        if (g2_dedup > 0.001) {
            float lit_band = smoothstep(0.22, 0.65, est_lit) * (1.0 - smoothstep(1.10, 1.85, est_lit)) * g2_night_w * (1.0 - metalness * 0.70);
            out_rgb *= mix(1.0, 1.0 - 0.28 * g2_dedup, lit_band);
        }
    }

    // 4.5) Single-Source Character Shading: Official XC2 ToonGrad (mode 1), Layered Eye, and Gen-2 M3 Sub-Materials
    // (Retired Gen-1 relink_mode block and Gen-1 4.5e Pyra/Mythra-only angel ring.)
    if (!is_clay && mat_id == 2u) {
        uint toon_row = uint(getc.b * 256.0);
        float pt_w_char = clamp(best_pt_score * 3.5, 0.0, 1.0) * (1.0 - smoothstep(0.05, 0.30, sun_w));
        float day_b = smoothstep(0.08, 0.30, sun_w);
        vec3 d_key_col = mix(vec3(1.0), clamp(sun_tint, vec3(0.75), vec3(1.35)), 0.75);
        vec3 n_key_dir = normalize(mix((ubo.cfg9.w > 0.001 && ubo.engine_sun_dir.y > 0.08) ? eng_sun_d : vec3(0.15, 0.85, 0.50), best_pt_dir_ws, pt_w_char));
        vec3 n_key_col = mix(max(ubo.engine_sun_col.rgb, vec3(0.35, 0.50, 0.78)), best_pt_col, pt_w_char);
        vec3 k_dir_raw = normalize(mix(n_key_dir, eng_sun_d, day_b));
        // XC3 CEDEC 2022: clamp character key-light elevation to +/-40 deg (|y| <= 0.6428) to prevent harsh overhead socket/nose shadows
        vec3 k_dir = (ubo.gen2_char_cfg0.x > 0.5)
            ? normalize(vec3(k_dir_raw.x, clamp(k_dir_raw.y, -0.6428, 0.6428), k_dir_raw.z))
            : k_dir_raw;
        vec3 k_col = mix(n_key_col, d_key_col, day_b);
        float d_vis = have_sm ? (sun_vis * mix(1.0, cs, 0.35)) : mix(1.0, cs, 0.35);
        float n_vis = mix(mix(0.55, 1.0, cs), mix(0.30, 1.0, cs), pt_w_char);
        float k_vis = mix(n_vis, d_vis, day_b);
        float eye_light_floor = (ubo.gen2_char_cfg0.x > 0.5)
            ? max(max(sun_w, pt_w_char), 0.58)
            : max(max(sun_w, pt_w_char), 0.25);

        // 4.5a) Official XC2 toon gradient (mode 1 finished-rgb multiply; mode 2 already applied to albedo_lin above)
        if (ubo.toon_cfg.x > 0.5 && ubo.toon_cfg.x < 1.5) {
            uint trow = uint(clamp(floor(getc.b * 255.0 + 0.5), 0.0, 255.0));
            float tu = clamp(dot(N_ws, k_dir) * 0.5 + 0.5, 0.0, 1.0);
            float tg_day = toon_grad_day_w(day_b);
            vec3 grad_lin = pow(max(toon_grad_color(trow, tu, tg_day, ubo.toon_cfg.z > 0.5), vec3(0.0)), vec3(2.2));
            out_rgb *= mix(vec3(1.0), grad_lin, clamp(ubo.toon_cfg.y, 0.0, 1.0));
        }

        // 4.5d) Eye Jewel 2.1 (AO/CS-exempt Sclera Clarity + maxRGB Pupil Lock + Lower-Iris Crescent + HDR10 Baked Sparkle)
        bool m3_eye_boost = (ubo.gen2_char_cfg0.x > 0.5);
        float eye_str = m3_eye_boost ? max(clamp(ubo.cfg8.x, 0.0, 1.5), 1.00) : clamp(ubo.cfg8.x, 0.0, 1.5);
        if (toon_row == 1u && metalness < 0.15 && center_z < 8.0 && raw_albedo_luma > 0.015 && eye_str > 0.001) {
            float gcol_max = max(gcol.r, max(gcol.g, gcol.b));
            float gcol_min = min(gcol.r, min(gcol.g, gcol.b));
            float iris_sat = gcol_max - gcol_min;
            float iris_mask = smoothstep(0.08, 0.24, iris_sat);
            float eye_alb_l = max(dot(albedo_lin, luma_w), 0.0);
            // True black pupil is dark in ALL channels (maxRGB), preventing red/blue/amber irises from being misclassified as pupil
            float pupil_w = m3_eye_boost
                ? (1.0 - smoothstep(0.14, 0.30, gcol_max))
                : (1.0 - smoothstep(0.014, 0.070, eye_alb_l));

            // Separate baked iris white catchlight dot from broad sclera using 4 tiny neighbors
            float baked_dot = 0.0;
            if (m3_eye_boost && gcol_min > 0.70 && iris_mask < 0.35) {
                vec2 dot_off = ubo.dims.zw * 2.5;
                vec3 n0 = textureLod(u_gbuf_col, clamp(uv + vec2( dot_off.x, 0.0), vec2(0.0), vec2(1.0)), 0.0).rgb;
                vec3 n1 = textureLod(u_gbuf_col, clamp(uv + vec2(-dot_off.x, 0.0), vec2(0.0), vec2(1.0)), 0.0).rgb;
                vec3 n2 = textureLod(u_gbuf_col, clamp(uv + vec2(0.0,  dot_off.y), vec2(0.0), vec2(1.0)), 0.0).rgb;
                vec3 n3 = textureLod(u_gbuf_col, clamp(uv + vec2(0.0, -dot_off.y), vec2(0.0), vec2(1.0)), 0.0).rgb;
                float nb_sat = 0.25 * ((max(n0.r, max(n0.g, n0.b)) - min(n0.r, min(n0.g, n0.b)))
                                     + (max(n1.r, max(n1.g, n1.b)) - min(n1.r, min(n1.g, n1.b)))
                                     + (max(n2.r, max(n2.g, n2.b)) - min(n2.r, min(n2.g, n2.b)))
                                     + (max(n3.r, max(n3.g, n3.b)) - min(n3.r, min(n3.g, n3.b))));
                float nb_max = 0.25 * (max(n0.r, max(n0.g, n0.b)) + max(n1.r, max(n1.g, n1.b))
                                     + max(n2.r, max(n2.g, n2.b)) + max(n3.r, max(n3.g, n3.b)));
                float surrounded_by_iris = max(smoothstep(0.08, 0.22, nb_sat), 1.0 - smoothstep(0.45, 0.72, nb_max));
                baked_dot = smoothstep(0.72, 0.88, gcol_min) * surrounded_by_iris;
            }
            float sclera_w = smoothstep(0.58, 0.86, gcol_min) * (1.0 - iris_mask) * (1.0 - baked_dot);

            vec3 eye_kcol = min(k_col, vec3(1.25));
            vec3 eye_zen = min(zen, vec3(0.90));

            // Restrained dynamic cornea catchlight so it complements (never fights) the game's baked iris white dot
            vec3 H_eye = normalize(k_dir + (-V_ray_ws));
            float catch1 = pow(max(dot(N_ws, H_eye), 0.0), 144.0) * (m3_eye_boost ? 0.36 : 0.48) * mix(0.55, 1.0, k_vis) * eye_light_floor;
            vec3 sky_dir2 = normalize(vec3(-k_dir.x * 0.5, 0.88, -k_dir.z * 0.5));
            vec3 H_eye2 = normalize(sky_dir2 + (-V_ray_ws));
            float catch2 = pow(max(dot(N_ws, H_eye2), 0.0), 56.0) * 0.22 * eye_light_floor;
            float wet_sheen = pow(NdotV, 16.0) * 0.09 * eye_light_floor;
            vec3 catch_col = (eye_kcol * catch1 + mix(eye_zen, vec3(1.0), 0.55) * (catch2 + wet_sheen))
                           * mix(1.0, 0.22, sclera_w) * (1.0 - baked_dot);

            // Lower-iris translucent jewel crescent: maxRGB-driven so red/amber/gold/blue irises all glow like translucent gems
            float caustic_w = pow(clamp(dot(-N_ws, k_dir) * 0.5 + 0.5, 0.0, 1.0), 1.8)
                            * smoothstep(0.05, 0.45, NdotV);
            float crescent_grad = smoothstep(0.32, 0.76, gcol_max) * smoothstep(0.14, 0.38, iris_sat);
            // Boost chroma purity of the iris color (self-colored internal scatter)
            vec3 pure_iris = albedo_lin / max(max(albedo_lin.r, max(albedo_lin.g, albedo_lin.b)), 0.05);
            vec3 jewel_col = mix(albedo_lin, albedo_lin * (0.65 + 0.95 * pure_iris), m3_eye_boost ? 0.85 : 0.0);
            float iris_trans = mix(caustic_w, max(caustic_w * 0.75, crescent_grad * 1.45), m3_eye_boost ? 0.85 : 0.0);
            vec3 iris_caustic = jewel_col * mix(vec3(1.0), eye_kcol, 0.55) * iris_trans * iris_mask * (1.0 - pupil_w) * (1.0 - baked_dot) * (m3_eye_boost ? 1.15 : 0.92) * eye_light_floor;

            // 1) Cornea environment (Model B: engine ambient + local GI + luma-clamped sky probe Fresnel; SSR is 0 on convex front eyes)
            vec3 R_eye = reflect(-V_ray_ws, N_ws);
            float eye_up = clamp(R_eye.y, -1.0, 1.0);
            vec3 env_eye_sky = (eye_up >= 0.0)
                ? mix(hor, zen, smoothstep(0.0, 0.55, eye_up))
                : mix(hor, gnd, smoothstep(0.0, 0.65, -eye_up));
            float eye_sky_vis = clamp(N_ws.y * 0.5 + 0.5, 0.0, 1.0) * mix(0.60, 1.0, clamp(ao, 0.0, 1.0));
            if (have_sm) eye_sky_vis *= mix(0.50, 1.0, sun_vis);
            vec3 amb_eye = have_engine_lights ? max(ubo.engine_amb_col.rgb, vec3(0.0)) : gnd * 0.5;
            vec3 env_local_eye = amb_eye * (0.55 + 0.45 * eye_sky_vis) * mix(0.60, 1.0, day_b)
                               + max(gi_sample.rgb, vec3(0.0)) * 0.25;
            float env_gate = smoothstep(0.18, 0.36, gcol_max) * mix(0.35, 1.0, iris_mask) * (1.0 - pupil_w);
            float eye_luma_alb = max(eye_alb_l, 0.03);
            float env_local_l = max(dot(env_local_eye, luma_w), 1e-4);
            env_local_eye *= min(1.0, (eye_luma_alb * 0.26) / env_local_l) * env_gate;
            float env_sky_l = max(dot(env_eye_sky, luma_w), 1e-4);
            vec3 env_sky_eye = env_eye_sky * (min(1.0, (eye_luma_alb * 0.52) / env_sky_l) * eye_sky_vis) * env_gate;
            float eye_f5 = 0.10 + 0.90 * pow(1.0 - clamp(NdotV, 0.0, 1.0), 4.5);

            // 2) Iris refraction & limbal ring + upper-lid depth contrast
            vec2 eye_off = N_vs.xy * (1.0 - clamp(NdotV, 0.0, 1.0)) * 2.5;
            vec2 eye_uv_r = clamp(uv + eye_off * ubo.dims.zw, vec2(0.0), vec2(1.0));
            vec3 iris_shift = pow(max(textureLod(u_gbuf_col, eye_uv_r, 0.0).rgb, vec3(0.0)), vec3(2.2));
            vec3 iris_edge = abs(albedo_lin - iris_shift);
            float ring_w = clamp(dot(iris_edge, luma_w) * 6.0, 0.0, 1.0) * iris_mask * (1.0 - baked_dot);
            float lid_w = smoothstep(0.08, 0.65, N_ws.y) * (1.0 - sclera_w) * (1.0 - baked_dot);
            // Upper-iris dark band reinforcement (Mio-style upper-dark vs lower-glowing depth contrast)
            float upper_iris_dark = iris_mask * (1.0 - crescent_grad) * (1.0 - baked_dot) * (1.0 - pupil_w);

            // 3) Clean luminous sclera in shade/night (never muddy grey, never glowing flashlight)
            vec3 sclera_clean = vec3(0.0);
            if (m3_eye_boost && sclera_w > 0.05) {
                float sc_sh = (1.0 - smoothstep(0.08, 0.60, est_lit)) * smoothstep(0.005, 0.04, est_lit);
                sclera_clean = mix(vec3(0.92, 0.96, 1.04), eye_kcol, 0.25) * albedo_lin * sc_sh * sclera_w * 0.26 * eye_light_floor;
            }
            vec3 sclera_warm = vec3(0.18, 0.10, 0.08) * sclera_w * (1.0 - day_b);

            vec3 eye_layer = env_local_eye * clamp(ubo.eye_cfg2.x, 0.0, 2.0)
                           + env_sky_eye * eye_f5 * clamp(ubo.eye_cfg3.x, 0.0, 2.0)
                           + sclera_warm * clamp(ubo.eye_cfg2.z, 0.0, 2.0)
                           + sclera_clean
                           + iris_shift * iris_mask * (1.0 - pupil_w) * 0.12 * clamp(ubo.eye_cfg2.y, 0.0, 2.0);

            float dist_fade = 1.0 - smoothstep(4.5, 8.0, center_z);
            const float eye_layer_w = clamp(ubo.eye_cfg3.y, 0.0, 2.0);
            catch_col *= clamp(ubo.eye_cfg3.z, 0.0, 2.0);
            vec3 eye_add = max(catch_col + iris_caustic + eye_layer, vec3(0.0)) * dist_fade;
            out_rgb *= mix(1.0, 0.58, clamp(ring_w * ubo.eye_cfg2.y * eye_layer_w, 0.0, 1.0));
            out_rgb *= mix(1.0, 0.35, clamp(pupil_w * eye_layer_w, 0.0, 1.0));
            out_rgb *= mix(1.0, m3_eye_boost ? 0.72 : 0.86, clamp(lid_w * ubo.eye_cfg2.z, 0.0, 1.0));
            if (m3_eye_boost) {
                out_rgb *= mix(1.0, 0.78, clamp(upper_iris_dark * 0.75, 0.0, 0.75));
            }
            // HDR10-aware shoulder curve: keeps sclera controlled while giving lower-iris crescent genuine jewel brilliance
            float knee = m3_eye_boost
                ? mix(0.42, 0.72, max(day_b, smoothstep(0.06, 0.35, raw_scene_luma)))
                : mix(0.20, 0.38, max(day_b, smoothstep(0.08, 0.35, raw_scene_luma)));
            float head = m3_eye_boost
                ? mix(0.38, 0.65, max(day_b, smoothstep(0.06, 0.35, raw_scene_luma)))
                : mix(0.18, 0.32, max(day_b, smoothstep(0.08, 0.35, raw_scene_luma)));
            vec3 over = max(eye_add - vec3(knee), vec3(0.0));
            eye_add = min(eye_add, vec3(knee)) + over / (vec3(1.0) + over / max(head, 0.05));
            // Preserve crisp eye brilliance even in night / forest shade, while attenuating additive boost under bright torches/sun
            float cur_eye_l = dot(max(out_rgb, vec3(0.0)), luma_w);
            float eye_light = m3_eye_boost
                ? mix(0.55, 1.0, max(day_b, smoothstep(0.02, 0.16, cur_eye_l)))
                : mix(0.10, 1.0, max(day_b, smoothstep(0.0, 0.18, cur_eye_l)));
            float eye_hi_atten = mix(1.0, 0.18, smoothstep(0.35, 0.95, cur_eye_l));
            out_rgb += eye_add * eye_str * eye_light * eye_hi_atten;
            // HDR10 wet-glass sparkle on baked iris catchlight white dot (feeds 5-Mip Karis Soft Bloom cleanly)
            if (m3_eye_boost && baked_dot > 0.05) {
                float dot_hi_atten = mix(1.0, 0.45, smoothstep(0.55, 1.20, cur_eye_l));
                out_rgb += vec3(0.95, 0.98, 1.05) * baked_dot * dist_fade * clamp(eye_str, 0.0, 1.2) * mix(0.65, 1.0, day_b) * dot_hi_atten;
            }
        }

        // 4.5f) Gen-2 M3 Stylized Character Sub-Material Pass (single source for hair/skin/cloth/metal/rim)
        if (ubo.gen2_char_cfg0.x > 0.5) {
            Gen2CharSubmat sm = pbr_eval_char_submat(mat_id, flags, toon_row, roughness, metalness, center_z, raw_albedo_luma, char_metal, char_skin);
            float m3_eye = sm.eye;
            float m3_hair = sm.hair;
            float m3_metal = sm.metal;
            float m3_skin = sm.skin;
            float m3_cloth = sm.cloth;

            float m3_skin_sss = clamp(ubo.gen2_char_cfg0.z, 0.0, 1.5);
            float m3_skin_lift = clamp(ubo.gen2_char_cfg0.w, 0.0, 1.0);
            float m3_hair_str = clamp(ubo.gen2_char_cfg1.x, 0.0, 1.5);
            float m3_hair_stab = clamp(ubo.gen2_char_cfg1.y, 0.0, 1.0);
            float m3_cloth_sheen = clamp(ubo.gen2_char_cfg1.z, 0.0, 1.5);
            float m3_cloth_sat = clamp(ubo.gen2_char_cfg1.w, 0.8, 1.5);
            float m3_armor_boost = clamp(ubo.gen2_char_cfg2.x, 0.5, 2.5);
            float m3_ramp_str = clamp(ubo.gen2_char_cfg2.y, 0.0, 1.2);
            float m3_rim_str = clamp(ubo.gen2_char_cfg2.z, 0.0, 1.5);
            float m3_rim_w = clamp(ubo.gen2_char_cfg2.w, 0.5, 2.0);
            float m3_cs_boost = clamp(ubo.gen2_char_cfg3.x, 0.0, 1.0);
            float m3_skin_ssss = clamp(ubo.gen2_char_cfg3.y, 0.0, 1.5);
            float m3_hair_aniso = clamp(ubo.gen2_char_cfg3.z, 0.0, 1.5);
            float m3_face_soft = clamp(ubo.gen2_char_cfg3.w, 0.0, 1.0);

            // XC3 CEDEC 2022: 4-tap depth/skin-gated smoothed face normal for clean, sweeping anime shadow terminators
            vec3 N_face = N_ws;
            if (m3_skin > 0.05 && m3_eye < 0.5 && m3_face_soft > 0.005 && center_z < 12.0) {
                float fn_px = clamp(2.2 * (2.6 / max(center_z, 0.7)) * (ubo.dims.y / 1080.0), 1.0, 4.5);
                const vec2 kFnOff[4] = vec2[4](vec2(1.0, 1.0), vec2(-1.0, 1.0), vec2(1.0, -1.0), vec2(-1.0, -1.0));
                vec3 n_acc = N_ws * 1.5;
                float fz_tol = max(center_z * 0.020, 0.022);
                for (int fi = 0; fi < 4; ++fi) {
                    vec2 fuv = clamp(uv + kFnOff[fi] * fn_px * ubo.dims.zw, vec2(0.0), vec2(1.0));
                    float fz = textureLod(u_lin_depth, fuv, 0.0).r;
                    if (abs(fz - center_z) > fz_tol) continue;
                    vec4 f_etc = textureLod(u_gbuf_etc, fuv, 0.0);
                    uint f_fl = uint(f_etc.a * 255.0 + 0.1);
                    if ((f_fl & 3u) != 2u || uint(f_etc.b * 256.0) == 1u || (f_fl & 0x40u) != 0u) continue;
                    n_acc += vs_to_ws(unpack_normal(textureLod(u_gbuf_nom, fuv, 0.0).rg));
                }
                N_face = normalize(mix(N_ws, normalize(n_acc), m3_face_soft * 0.72 * m3_skin));
            }

            float m3_nl = dot(N_face, k_dir);
            float m3_lit = smoothstep(-0.18, 0.38, m3_nl) * k_vis;
            float m3_back = 1.0 - m3_lit;
            float m3_energy = max(max(sun_w, pt_w_char * 0.85), 0.22);

            // (a0) Cross-bilateral Screen-Space Skin Subsurface Diffusion (Jimenez-style irradiance-only SSSS)
            // Softens harsh facial/skin shadow boundaries while keeping hand-painted anime blush/lines razor sharp.
            // Strictly depth- & skin-gated so eyes (row 1), brows/lashes, hair (0x40), metal, and background never bleed.
            if (m3_skin > 0.05 && m3_eye < 0.5 && m3_skin_ssss > 0.005 && center_z < 14.0) {
                float sss_fade = 1.0 - smoothstep(9.0, 14.0, center_z);
                float sss_px = clamp((1.6 + 2.6 * m3_skin_ssss) * (2.6 / max(center_z, 0.7)) * (ubo.dims.y / 1080.0), 0.75, 7.5);
                const vec2 kSssOff[8] = vec2[8](
                    vec2( 0.45,  0.15), vec2(-0.15,  0.45), vec2(-0.45, -0.15), vec2( 0.15, -0.45),
                    vec2( 0.92, -0.38), vec2( 0.38,  0.92), vec2(-0.92,  0.38), vec2(-0.38, -0.92)
                );
                vec3 c_irrad = max(scene.rgb, vec3(0.0)) / max(albedo_lin, vec3(0.04));
                vec3 irrad_acc = c_irrad * vec3(1.25);
                vec3 w_acc = vec3(1.25);
                float z_tol = max(center_z * 0.022, 0.025);
                float c_luma = dot(gcol.rgb, luma_w);
                for (int si = 0; si < 8; ++si) {
                    vec2 suv = clamp(uv + kSssOff[si] * sss_px * ubo.dims.zw, vec2(0.0), vec2(1.0));
                    float sz = textureLod(u_lin_depth, suv, 0.0).r;
                    float dz = abs(sz - center_z) / z_tol;
                    if (dz > 2.5) continue;
                    vec4 s_etc = textureLod(u_gbuf_etc, suv, 0.0);
                    uint s_flags = uint(s_etc.a * 255.0 + 0.1);
                    uint s_mid = s_flags & 3u;
                    uint s_row = uint(s_etc.b * 256.0);
                    if (s_mid != 2u || s_row == 1u || (s_flags & 0x40u) != 0u || s_etc.r > 0.12) continue;
                    vec3 s_gcol = textureLod(u_gbuf_col, suv, 0.0).rgb;
                    float s_luma = dot(s_gcol, luma_w);
                    // Reject dark eyebrows/eyelashes/lip lines/collars from bleeding into skin
                    if (s_gcol.r < 0.30 || (s_gcol.r - s_gcol.g) < -0.01 || abs(s_luma - c_luma) > 0.28) continue;
                    float z_w = exp(-dz * dz);
                    vec3 s_alb = pow(max(s_gcol, vec3(0.0)), vec3(2.2));
                    vec3 s_scn = max(textureLod(u_scene, suv, 0.0).rgb, vec3(0.0));
                    vec3 s_irrad = min(s_scn / max(s_alb, vec3(0.04)), vec3(4.0));
                    vec3 prof = (si < 4) ? vec3(0.85, 0.56, 0.36) : vec3(0.65, 0.22, 0.10);
                    vec3 w_rgb = prof * z_w;
                    irrad_acc += s_irrad * w_rgb;
                    w_acc += w_rgb;
                }
                vec3 sss_lit = (irrad_acc / max(w_acc, vec3(1e-4))) * albedo_lin;
                float sss_blend = clamp(m3_skin * m3_skin_ssss * 0.46 * sss_fade, 0.0, 0.68);
                out_rgb = mix(out_rgb, sss_lit, sss_blend);
            }

            // (a1) Facial / Skin Shadow Softening + XC3 2-Light Cool Shadow Fill + Skin Bloom + Velvet Peach-Fuzz
            float cur_skin_l = dot(max(out_rgb, vec3(0.0)), luma_w);
            float skin_hi_atten = mix(1.0, 0.12, smoothstep(0.45, 1.05, cur_skin_l));
            if (m3_skin > 0.05 && m3_eye < 0.5 && m3_face_soft > 0.005) {
                float sh_band = (1.0 - smoothstep(0.08, 0.68, est_lit)) * smoothstep(0.01, 0.06, est_lit);
                vec3 warm_lift = mix(vec3(1.0), vec3(1.22, 1.11, 1.06), clamp(sh_band * m3_face_soft * m3_skin * 0.62, 0.0, 0.62));
                out_rgb *= warm_lift;
                // XC3 2-Light Toon Shading: apply clean cool sky/moonlight directional fill onto the shadow side of the primary key light
                vec3 k_dir2 = normalize(vec3(-k_dir.x, 0.48, -k_dir.z));
                float fill2 = smoothstep(-0.10, 0.65, dot(N_face, k_dir2)) * m3_back;
                vec3 fill2_col = mix(cool_hue, mix(hor, zen, 0.35), 0.45) * albedo_lin;
                out_rgb += fill2_col * fill2 * 0.14 * m3_face_soft * m3_skin * max(m3_energy, 0.30) * skin_hi_atten;
                // XC3 Skin Bloom: gentle sunlit porcelain diffusion on key-lit skin (attenuated under bright torches/sun)
                vec3 skin_bloom_col = albedo_lin * mix(vec3(1.05, 0.94, 0.89), k_col, 0.42);
                out_rgb += skin_bloom_col * m3_lit * 0.13 * m3_face_soft * m3_skin * m3_energy * skin_hi_atten;
                float peach_fuzz = pow(1.0 - clamp(NdotV, 0.0, 1.0), 4.0);
                out_rgb += albedo_lin * vec3(1.08, 0.94, 0.88) * peach_fuzz * 0.08 * m3_face_soft * m3_skin * m3_energy * mix(0.45, 1.0, k_vis) * skin_hi_atten;
            }

            // (a) Directional anime shadow ramp + skin shadow cleanliness + cloth shadow saturation
            if (m3_ramp_str > 0.001 && m3_eye < 0.5) {
                float skin_prot = mix(1.0, 1.0 - clamp(0.55 * m3_skin_lift + 0.35 * m3_face_soft, 0.0, 0.90), m3_skin);
                float sh_mul = mix(1.0, 0.76, clamp(m3_back * 0.65 * m3_ramp_str * skin_prot, 0.0, 0.42));
                vec3 sh_tint = mix(vec3(1.0), mix(cool_hue, vec3(0.84, 0.90, 1.06), 0.45), clamp(m3_back * 0.25 * m3_ramp_str * skin_prot, 0.0, 0.28));
                out_rgb *= sh_mul * sh_tint;
                if (m3_cloth > 0.01 && abs(m3_cloth_sat - 1.0) > 0.005) {
                    float cl_l = dot(max(out_rgb, vec3(0.0)), luma_w);
                    out_rgb = max(mix(vec3(cl_l), out_rgb, mix(1.0, m3_cloth_sat, m3_back * m3_cloth)), vec3(0.0));
                }
            }

            // (b) Character contact shadow grounding (stronger on cloth/armor, gentle on skin/eyes)
            if (m3_cs_boost > 0.001 && ubo.cfg1.z > 0.5 && m3_eye < 0.5) {
                float cs_w = mix(1.0, 0.30 * (1.0 - 0.45 * m3_face_soft), m3_skin) * m3_cs_boost;
                out_rgb *= mix(1.0, cs, clamp(cs_w * 0.65, 0.0, 0.65));
            }

            // (c) Skin terminator SSS (warm translucent scattering strictly gated to skin, attenuated on already-bright skin)
            if (m3_skin > 0.01 && m3_skin_sss > 0.001) {
                float term_band = exp(-pow((m3_nl - 0.04) / 0.24, 2.0));
                vec3 sss_col = albedo_lin * vec3(1.0, 0.36, 0.18) * mix(vec3(1.0), k_col, 0.45);
                out_rgb += sss_col * term_band * m3_skin * m3_skin_sss * 0.30 * m3_energy * mix(0.35, 1.0, k_vis) * skin_hi_atten;
            }

            // (d) UV-Locked Anisotropic Strand Kajiya-Kay + Backlit Hair Translucency (horizontal SNN omitted per handover 205 §798)
            if (m3_hair > 0.01 && m3_hair_str > 0.001 && center_z < 22.0) {
                vec3 N_h = normalize(mix(N_ws, normalize(N_ws * vec3(0.85, 1.0, 0.85) + vec3(0.0, 0.15, 0.0)), m3_hair_stab * 0.55));
                vec3 T_raw = vec3(0.0, 1.0, 0.0) - N_h * N_h.y;
                vec3 T_h = (dot(T_raw, T_raw) > 1e-4) ? normalize(T_raw) : normalize(vec3(1.0, 0.0, 0.0) - N_h * N_h.x);

                // UV-locked texture-driven strand shift: extracts hand-painted hair strand detail from gcol with zero swimming
                float strand_shift = 0.0;
                float strand_gain = 1.0;
                if (m3_hair_aniso > 0.005) {
                    vec2 b_off = vec2(1.5 * ubo.dims.z, 0.0);
                    float lc = dot(gcol.rgb, luma_w);
                    float lp = dot(textureLod(u_gbuf_col, clamp(uv + b_off, vec2(0.0), vec2(1.0)), 0.0).rgb, luma_w);
                    float lm = dot(textureLod(u_gbuf_col, clamp(uv - b_off, vec2(0.0), vec2(1.0)), 0.0).rgb, luma_w);
                    float s_det = clamp((lc - 0.5 * (lp + lm)) * 6.5, -0.35, 0.35);
                    strand_shift = clamp((s_det + (lc - 0.35) * 0.18) * m3_hair_aniso, -0.30, 0.30);
                    strand_gain = mix(1.0, clamp(0.76 + s_det * 1.45, 0.35, 1.50), clamp(m3_hair_aniso, 0.0, 1.0));
                }

                vec3 H_h = normalize(k_dir + (-V_ray_ws));
                vec3 T1 = normalize(T_h + N_h * (0.08 + strand_shift * 0.65));
                vec3 T2 = normalize(T_h - N_h * (0.16 - strand_shift * 0.45));
                float sin1 = sqrt(max(1.0 - pow(dot(T1, H_h), 2.0), 0.0));
                float sin2 = sqrt(max(1.0 - pow(dot(T2, H_h), 2.0), 0.0));
                float exp1 = mix(mix(56.0, 24.0, m3_hair_stab), mix(82.0, 36.0, m3_hair_stab), clamp(m3_hair_aniso, 0.0, 1.0));
                float exp2 = mix(18.0, 10.0, m3_hair_stab);
                float nl_g = smoothstep(-0.12, 0.42, dot(N_h, k_dir));
                float sp1 = pow(sin1, exp1) * nl_g * strand_gain;
                float sp2 = pow(sin2, exp2) * smoothstep(-0.18, 0.38, dot(N_h, k_dir));
                float hf = 1.0 - smoothstep(14.0, 22.0, center_z);
                vec3 h_col1 = mix(albedo_lin * 1.15, vec3(1.0), 0.34) * mix(vec3(1.0), k_col, 0.50);
                vec3 h_col2 = pow(max(albedo_lin, vec3(0.001)), vec3(0.88)) * k_col;
                // Backlit hair translucency when sun/key is behind character (XC3 CEDEC 2022)
                float back_h = pow(clamp(dot(V_ray_ws, k_dir), 0.0, 1.0), 3.0) * pow(1.0 - clamp(NdotV, 0.0, 1.0), 2.0);
                vec3 h_back = albedo_lin * k_col * back_h * 0.34 * clamp(m3_hair_aniso, 0.0, 1.5);
                vec3 h_add = (h_col1 * sp1 * 0.20 + h_col2 * sp2 * 0.15 + h_back) * m3_hair * m3_hair_str * m3_energy * mix(0.30, 1.0, k_vis) * mix(0.30, 1.0, ao) * hf;
                out_rgb += min(h_add, vec3(0.65));
            }

            // (e) Cloth soft grazing Fresnel sheen
            if (m3_cloth > 0.01 && m3_cloth_sheen > 0.001) {
                float sheen_f = pow(1.0 - clamp(NdotV, 0.0, 1.0), 3.2);
                vec3 sheen_col = mix(albedo_lin, vec3(1.0), 0.22) * mix(hor, k_col, 0.55);
                out_rgb += sheen_col * sheen_f * m3_cloth * m3_cloth_sheen * 0.24 * m3_energy * mix(0.35, 1.0, k_vis);
            }

            // (f) Armor / Metal character accessory specular boost
            if (m3_metal > 0.01 && abs(m3_armor_boost - 1.0) > 0.005) {
                vec3 H_m = normalize(k_dir + (-V_ray_ws));
                float ndh = max(dot(N_ws, H_m), 0.0);
                float m_glint = pow(ndh, mix(72.0, 14.0, eff_rough)) * (smooth_f * smooth_f);
                vec3 m_add = F0 * k_col * m_glint * m3_metal * max(m3_armor_boost - 1.0, 0.0) * 0.45 * m3_energy * mix(0.30, 1.0, k_vis);
                out_rgb += min(m_add, vec3(1.2));
            }

            // (g) Directional depth-gated anime rim light
            if (m3_rim_str > 0.001 && m3_eye < 0.5) {
                vec2 rdir = normalize(vec2(N_vs.x, -N_vs.y) + vec2(1e-4, 0.0));
                float rscale = max(ubo.dims.y / 720.0, 1.0);
                float roff = clamp(m3_rim_w * rscale * (4.0 / max(center_z, 1.5)), 1.0, m3_rim_w * rscale * 1.5);
                vec2 ruv = clamp(uv + rdir * ubo.dims.zw * roff, vec2(0.0), vec2(1.0));
                float sz = textureLod(u_lin_depth, ruv, 0.0).r;
                float sil = smoothstep(0.06, 0.30, (sz - center_z) / max(center_z, 0.5));
                float rmask = pow(1.0 - NdotV, 3.2) * 0.35 + sil * pow(1.0 - NdotV, 1.3) * 1.10;
                float k_align = smoothstep(-0.25, 0.55, m3_nl);
                vec3 rcol = mix(mix(hor, zen, 0.25) * 0.65, k_col * 0.90, clamp(m3_energy, 0.25, 1.0));
                out_rgb += rcol * clamp(rmask, 0.0, 1.3) * mix(0.25, 1.0, k_align) * mix(0.30, 1.0, k_vis) * m3_rim_str * 0.45 * m3_energy;
            }
        }
    }

    // 4.5f-ext) Gen-2 M3 Character Metallic Accessories (mat_id == 3, e.g. flags=0x03 B=128 m0=1.000; near-field only so distant crystals stay excluded)
    if (!is_clay && ubo.gen2_char_cfg0.x > 0.5 && mat_id == 3u && metalness > 0.45 && center_z < 20.0) {
        float m3_ab = clamp(ubo.gen2_char_cfg2.x, 0.5, 2.5);
        if (m3_ab > 1.005) {
            float pt_w_acc = clamp(best_pt_score * 3.5, 0.0, 1.0) * (1.0 - smoothstep(0.05, 0.30, sun_w));
            vec3 acc_kdir = normalize(mix(mix(vec3(0.15, 0.85, 0.50), best_pt_dir_ws, pt_w_acc), eng_sun_d, smoothstep(0.08, 0.30, sun_w)));
            vec3 acc_kcol = mix(mix(max(ubo.engine_sun_col.rgb, vec3(0.35, 0.50, 0.78)), best_pt_col, pt_w_acc), vec3(1.0), smoothstep(0.08, 0.30, sun_w));
            vec3 H_acc = normalize(acc_kdir + (-V_ray_ws));
            float m_glint = pow(max(dot(N_ws, H_acc), 0.0), mix(72.0, 14.0, eff_rough)) * (smooth_f * smooth_f);
            float acc_e = max(max(sun_w, pt_w_acc * 0.85), 0.22);
            out_rgb += min(F0 * acc_kcol * m_glint * (m3_ab - 1.0) * 0.45 * acc_e, vec3(1.2));
        }
    }

    // 4.6) Character Core Crystal Micro-Refraction (mat_id == 2 only; world water/crystal owned solely by M4 4.7c)
    if (!is_clay && ubo.cfg11.y > 0.001 && center_z < 35.0 && mat_id == 2u) {
        uint toon_row_c = uint(getc.b * 256.0);
        float c_max = max(gcol.r, max(gcol.g, gcol.b));
        float c_min = min(gcol.r, min(gcol.g, gcol.b));
        float c_sat = (c_max - c_min) / max(c_max, 1e-4);
        bool is_char_crystal = char_skin < 0.15
                            && toon_row_c != 1u && toon_row_c != 122u && toon_row_c != 123u && toon_row_c != 4u
                            && roughness < 0.45 && metalness < 0.35
                            && c_sat > 0.28 && raw_scene_luma > 0.18 && est_lit > 1.15;
        if (is_char_crystal) {
            float cry_str = clamp(ubo.cfg11.y, 0.0, 1.5) * (1.0 - smoothstep(20.0, 35.0, center_z));
            float cry_fres = pow(1.0 - NdotV, 3.0);
            float refr_px = clamp((1.5 + 2.5 * cry_fres) * (8.0 / max(center_z, 2.5)), 0.5, 4.0);
            vec2 refr_off = N_vs.xy * ubo.dims.zw * refr_px;
            vec2 uv_r = clamp(uv - refr_off * 1.15, vec2(0.0), vec2(1.0));
            vec2 uv_b = clamp(uv - refr_off * 0.85, vec2(0.0), vec2(1.0));
            float z_ref = textureLod(u_lin_depth, uv_r, 0.0).r;
            if (abs(z_ref - center_z) < max(center_z * 0.18, 0.25)) {
                vec3 refr_col = vec3(textureLod(u_scene, uv_r, 0.0).r,
                                     scene.g,
                                     textureLod(u_scene, uv_b, 0.0).b);
                out_rgb = mix(out_rgb, refr_col, clamp((0.20 + 0.35 * cry_fres) * cry_str, 0.0, 0.55));
            }
            vec3 cry_caustic = min(max(scene.rgb, vec3(0.0)), vec3(1.5)) * (0.18 + 0.32 * cry_fres) * cry_str;
            vec3 H_cry = normalize(sun_dir_ws + (-V_ray_ws));
            float cry_glint = pow(max(dot(N_ws, H_cry), 0.0), 96.0) * 0.65 * mix(0.35, 1.0, sun_w);
            out_rgb += cry_caustic + mix(hor, vec3(1.0), 0.5) * sun_tint * (cry_glint * cry_str);
        }
    }

    // 4.7) Gen-2 M4 World Atmosphere & Environmental Response (Wet sheen, Foliage SSS, Water/Crystal Fresnel, Aerial Perspective)
    vec3 atmo_vis = vec3(0.0);
    if (!is_clay && ubo.gen2_world_cfg0.x > 0.5) {
        // 4.7a) Rain puddle / wet-surface Fresnel glaze on upward-facing world geometry (mat_id == 1)
        float m4_puddle = clamp(ubo.gen2_world_cfg1.x, 0.0, 1.5);
        if (m4_wet_mask > 0.01 && m4_puddle > 0.005 && mat_id == 1u) {
            float fres_wet = pow(1.0 - NdotV, 4.0);
            float puddle_patch = smoothstep(0.45, 0.88, N_ws.y);
            vec3 wet_sky = mix(hor, zen, clamp(0.25 + 0.55 * N_ws.y, 0.0, 1.0)) * mix(0.22, 0.85, sun_w);
            float wet_gain = m4_wet_mask * m4_puddle * (0.14 + 0.52 * fres_wet) * mix(0.45, 1.0, puddle_patch) * mix(0.35, 1.0, ao);
            out_rgb += min(wet_sky * wet_gain, vec3(0.85));
        }

        // 4.7b) Foliage & grass (0x04 / 0x84) dual-lobe emerald-gold backlit SSS + soft canopy velvet scatter
        float m4_f_sss  = clamp(ubo.gen2_world_cfg2.x, 0.0, 1.5);
        float m4_f_soft = clamp(ubo.gen2_world_cfg2.y, 0.0, 1.0);
        if (m4_is_foliage && (m4_f_sss > 0.005 || m4_f_soft > 0.005) && center_z < 145.0) {
            float f_dist = 1.0 - smoothstep(80.0, 145.0, center_z);
            float f_veg_mask = mix(0.20, 1.0, m4_veg_w);
            float f_sun_vis = have_sm ? mix(0.18, 1.0, sun_vis) : 1.0;
            float f_graz = pow(1.0 - NdotV, 2.2);
            vec3 f_add = vec3(0.0);
            if (m4_f_sss > 0.005 && sun_w > 0.01) {
                float v_dot_s   = clamp(dot(V_ray_ws, sun_dir_ws), 0.0, 1.0);
                float back_core = pow(v_dot_s, 5.0);
                float back_wide = pow(v_dot_s, 2.0) * (0.35 + 0.65 * f_graz);
                float wrap_sun  = clamp(dot(N_ws, sun_dir_ws) * 0.45 + 0.55, 0.0, 1.0);
                float tip_sss   = mix(0.35, 1.32, m4_veg_tip);
                vec3 leaf_tint  = albedo_lin * vec3(1.22, 1.38, 0.52);
                f_add += leaf_tint * sun_tint * (back_core * 0.68 + back_wide * 0.36 + wrap_sun * 0.16)
                       * sun_w * f_sun_vis * tip_sss * mix(0.28, 1.0, ao) * f_dist * f_veg_mask * m4_f_sss * 0.62;
            }
            if (m4_f_soft > 0.005 && m4_veg_w > 0.01) {
                // Soft sky-tinted botanical velvet sheen on upward canopy/blade tips (works on overcast days & in caverns)
                float f_velvet = f_graz * smoothstep(0.15, 0.85, N_ws.y) * m4_veg_tip * ao * f_dist * m4_veg_w;
                vec3 canopy_sky = mix(hor, zen, 0.45) * mix(0.38, 0.95, sun_w);
                f_add += albedo_lin * vec3(1.05, 1.12, 0.92) * canopy_sky * f_velvet * m4_f_soft * 0.26;
            }
            out_rgb += min(f_add, vec3(0.85)) / (vec3(1.0) + max(out_rgb, vec3(0.0)) * 0.65);
        }

        // 4.7c) Water & smooth crystal Fresnel clarity boost (non-character)
        float m4_wc = clamp(ubo.gen2_world_cfg2.z, 0.0, 1.5);
        if (m4_wc > 0.005 && mat_id == 1u && roughness < 0.35 && metalness < 0.35 && center_z < 220.0) {
            float wc_dist = 1.0 - smoothstep(120.0, 220.0, center_z);
            float wc_fres = pow(1.0 - NdotV, 3.5);
            vec3 wc_sky = mix(hor, zen, clamp(N_ws.y * 0.5 + 0.5, 0.0, 1.0)) * mix(0.28, 1.0, sun_w);
            vec3 H_wc = normalize(sun_dir_ws + (-V_ray_ws));
            float wc_glint = pow(max(dot(N_ws, H_wc), 0.0), 80.0) * 0.45 * mix(0.25, 1.0, sun_w);
            out_rgb += min((wc_sky * wc_fres * 0.38 + sun_tint * wc_glint) * m4_wc * wc_dist, vec3(0.95));
        }

        // 4.7d) Single-Source Distant Aerial Perspective (engine-ambient-anchored depth haze, cavern-safe)
        float m4_aer = clamp(ubo.gen2_world_cfg1.y, 0.0, 1.5);
        float m4_aer_start = clamp(ubo.gen2_world_cfg1.z, 10.0, 200.0);
        float m4_aer_hf = clamp(ubo.gen2_world_cfg1.w, 0.0, 1.0);
        if (m4_aer > 0.005 && mat_id != 2u && center_z > m4_aer_start && center_z < 1800.0) {
            float d_aer = max(center_z - m4_aer_start, 0.0);
            float h_att = exp(-max(V_ray_ws.y, 0.0) * (1.0 + 4.0 * m4_aer_hf));
            float aer_w = (1.0 - exp(-d_aer * 0.0014 * m4_aer)) * h_att;
            aer_w = clamp(aer_w, 0.0, 0.24);
            // Anchor haze brightness to engine ambient & compressed sky probe so bright cavern skylights (Uraya) never wash cliffs white
            vec3 hor_soft = max(hor, vec3(0.0)) / (vec3(1.0) + max(hor, vec3(0.0)) * 2.5);
            vec3 amb_base = have_engine_lights ? max(ubo.engine_amb_col.rgb, vec3(0.02)) : hor_soft;
            vec3 aer_col = mix(hor_soft, amb_base, have_engine_lights ? 0.65 : 0.0) * mix(0.28, 0.72, sun_w);
            float aer_l = dot(aer_col, luma_w);
            if (aer_l > 0.22) aer_col *= (0.22 / aer_l);
            // Slightly deeper mist during rain/fog
            aer_col = mix(aer_col, vec3(dot(aer_col, luma_w) * 0.78), clamp(ubo.gen2_world_cfg0.y, 0.0, 1.0) * 0.35);
            atmo_vis = aer_col * aer_w;
            out_rgb = mix(out_rgb, aer_col, aer_w);
        }

        // 4.7e) Zero-Noise 3D Volumetric Coastal Mist on cliffs/shorelines above live sea_level_y
        if (have_world_pos && mat_id != 2u && mat_id != 3u) {
            out_rgb = apply_volumetric_shore_mist(out_rgb, p, uv, center_z, world_pos, sun_dir_ws, sun_w);
        }
    }

    if (dbg == 12) {
        imageStore(u_out, p, vec4(hdr_debug_map(atmo_vis), 1.0));
        return;
    }

    out_rgb = composite_volume(out_rgb, uv, center_z);

    // M0/M1 Rule Hit Mask diagnostic overlay (preserves scene luminance underneath; does not modify history)
    if (dbg == 0 && ubo.gen2_mat_cfg.y > 0.5 && gm.hit_rule >= 0) {
        int want_rule = int(floor(ubo.gen2_mat_cfg.z + 0.5));
        if (want_rule < 0 || gm.hit_rule == want_rule) {
            vec3 mask_col = (gm.hit_rule == 0) ? vec3(0.45, 0.05, 0.36) :
                            (gm.hit_rule == 1) ? vec3(0.04, 0.38, 0.44) :
                            (gm.hit_rule == 2) ? vec3(0.45, 0.34, 0.04) :
                                                 vec3(0.08, 0.42, 0.14);
            out_rgb = mix(max(out_rgb, vec3(0.0)), mask_col, 0.62);
        }
    }

    // M3 Character Sub-Material diagnostic mask (Peach=Skin, Blue=Hair, Green=Cloth, Gold=Metal, White=Eye)
    // Pure linear-safe color shaded only by normal (no out_rgb bleed) so bright armor/skin never clips to white in HDR.
    if (dbg == 0 && ubo.gen2_char_cfg0.y > 0.5 && (mat_id == 2u || (mat_id == 3u && metalness > 0.45 && center_z < 20.0))) {
        uint tr_m = uint(getc.b * 256.0);
        Gen2CharSubmat sm = pbr_eval_char_submat(mat_id, flags, tr_m, roughness, metalness, center_z, raw_albedo_luma, char_metal, char_skin);
        vec3 cmask = vec3(0.95, 0.95, 0.95) * sm.eye
                   + vec3(0.05, 0.30, 0.95) * sm.hair
                   + vec3(0.95, 0.65, 0.03) * sm.metal
                   + vec3(0.95, 0.28, 0.22) * sm.skin
                   + vec3(0.05, 0.78, 0.22) * sm.cloth;
        float shade = mix(0.06, 0.16, clamp(dot(N_ws, normalize(vec3(0.25, 0.85, 0.45))) * 0.5 + 0.5, 0.0, 1.0));
        out_rgb = cmask * shade;
    }

    imageStore(u_out, p, vec4(max(out_rgb, vec3(0.0)), scene.a));
}
"""

SHADOW_FILTER_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_shadow_mask_raw;
layout(set = 0, binding = 1) uniform sampler2D u_lin_depth;
layout(set = 0, binding = 2) uniform sampler2D u_gbuf_nom;
layout(set = 0, binding = 3) uniform sampler2D u_gbuf_etc;
layout(set = 0, binding = 4) uniform sampler2D u_csm0;
layout(set = 0, binding = 5) uniform sampler2D u_csm1;
layout(set = 0, binding = 6) uniform sampler2D u_csm2;
layout(set = 0, binding = 7, rgba8) writeonly uniform image2D u_shadow_mask_out;
layout(set = 0, binding = 8, std140) uniform ShadowFilterUbo {
    vec4 dims;          // x: w, y: h, z: 1/w, w: 1/h
    vec4 proj_xy;       // x: 1/p00, y: 1/p11, z: jit_x, w: jit_y
    vec4 csm_m0[4];     // LightViewProj cascade 0 (view-space -> UVZ)
    vec4 csm_m1[4];     // LightViewProj cascade 1
    vec4 csm_m2[4];     // LightViewProj cascade 2
    vec4 csm_dist;      // x: d0, y: d1, z: d2, w: csm_valid (1.0 if ready)
    vec4 csm_bias;      // x: b0, y: b1, z: b2, w: normal_bias_scale
    vec4 csm_zdepth;    // x: zdepth0, y: zdepth1, z: zdepth2, w: sun_weight (0..1)
    vec4 csm_uv_scale;  // x: uv_per_m0, y: uv_per_m1, z: uv_per_m2, w: char_dist
    vec4 csm_texel;     // x: 1/res0, y: 1/res1, z: 1/res2, w: 0
    vec4 filter_params; // x: bilateral_radius_px, y: depth_sigma, z: normal_power, w: dist_adapt
    vec4 pcss_params;   // x: pcss_enable (0/1), y: light_size, z: cascade_blend, w: far_fade
    vec4 shadow_tone;   // x: fp_c3[29].x (contrast), y: fp_c3[29].y (floor), z: lit_ceil, w: has_tone
} ubo;

shared vec4 s_tile[8][8]; // rgb = pre-denoise shadow mask, a = linear depth

const float kGoldenAngle = 2.39996323;

vec3 unpack_normal(vec2 g) {
    float nx = g.x * 2.0 - 1.0;
    float ny = g.y * 2.0 - 1.0;
    float nz = sqrt(max(1.0 - nx * nx - ny * ny, 0.0));
    return normalize(vec3(nx, ny, nz));
}

vec3 sf_uv_to_view(vec2 uv, float dist) {
    vec2 ndc = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    return vec3((ndc.x - ubo.proj_xy.z) * dist * ubo.proj_xy.x,
                (ndc.y - ubo.proj_xy.w) * dist * ubo.proj_xy.y,
                -dist);
}

vec3 sf_geom_normal(ivec2 p, vec2 uv, float z_c, vec3 N_fallback) {
    ivec2 max_p = ivec2(int(ubo.dims.x) - 1, int(ubo.dims.y) - 1);
    ivec2 px = min(p + ivec2(1, 0), max_p);
    ivec2 py = min(p + ivec2(0, 1), max_p);
    float zx = texelFetch(u_lin_depth, px, 0).r;
    float zy = texelFetch(u_lin_depth, py, 0).r;
    float dz_lim = max(z_c * 0.04, 0.15);
    if (abs(zx - z_c) > dz_lim || abs(zy - z_c) > dz_lim) {
        return N_fallback;
    }
    vec3 vc = sf_uv_to_view(uv, z_c);
    vec3 vx = sf_uv_to_view((vec2(px) + 0.5) * ubo.dims.zw, zx);
    vec3 vy = sf_uv_to_view((vec2(py) + 0.5) * ubo.dims.zw, zy);
    vec3 gn = cross(vy - vc, vx - vc);
    float l = length(gn);
    if (l < 1e-6) return N_fallback;
    gn /= l;
    if (gn.z < 0.0) gn = -gn;
    return gn;
}

vec3 sf_csm_proj(vec4 m[4], vec3 view_pos) {
    return (m[0] * view_pos.x + m[1] * view_pos.y + m[2] * view_pos.z + m[3]).xyz;
}

float sf_edge_dist(vec3 p_csm) {
    vec2 d = min(p_csm.xy, vec2(1.0) - p_csm.xy);
    return min(d.x, d.y);
}

bool sf_csm_valid_pos(vec3 p_csm) {
    return sf_edge_dist(p_csm) > 0.002 && p_csm.z >= 0.0 && p_csm.z <= 1.0;
}

float sf_sample_csm_depth(int casc, vec2 uv) {
    if (casc == 0) return textureLod(u_csm0, uv, 0.0).r;
    if (casc == 1) return textureLod(u_csm1, uv, 0.0).r;
    return textureLod(u_csm2, uv, 0.0).r;
}

vec3 sf_csm_light_dir_vs(int casc) {
    vec3 vz;
    if (casc == 0) vz = vec3(ubo.csm_m0[0].z, ubo.csm_m0[1].z, ubo.csm_m0[2].z);
    else if (casc == 1) vz = vec3(ubo.csm_m1[0].z, ubo.csm_m1[1].z, ubo.csm_m1[2].z);
    else vz = vec3(ubo.csm_m2[0].z, ubo.csm_m2[1].z, ubo.csm_m2[2].z);
    float len = length(vz);
    return (len > 1e-7) ? (-vz / len) : vec3(0.0, 1.0, 0.0);
}

float sf_eval_csm_pcss(int casc, vec3 p_csm, vec3 N_geom, float rot, bool is_char) {
    float base_bias = (casc == 0) ? ubo.csm_bias.x : (casc == 1) ? ubo.csm_bias.y : ubo.csm_bias.z;
    float zdepth    = max((casc == 0) ? ubo.csm_zdepth.x : (casc == 1) ? ubo.csm_zdepth.y : ubo.csm_zdepth.z, 10.0);
    float uv_per_m  = max((casc == 0) ? ubo.csm_uv_scale.x : (casc == 1) ? ubo.csm_uv_scale.y : ubo.csm_uv_scale.z, 1e-4);
    float texel     = max((casc == 0) ? ubo.csm_texel.x : (casc == 1) ? ubo.csm_texel.y : ubo.csm_texel.z, 1.0 / 4096.0);
    float light_sz  = clamp(ubo.pcss_params.y, 0.2, 3.0);

    vec3 L_vs = sf_csm_light_dir_vs(casc);
    float ndotl = clamp(dot(N_geom, L_vs), 0.0, 1.0);
    float slope = clamp(sqrt(max(1.0 - ndotl * ndotl, 0.0)) / max(ndotl, 0.22), 0.0, 3.0);

    float texel_m = texel / uv_per_m;
    float texel_z = texel_m / zdepth;
    float slope_bias = slope * texel_z * (0.75 * clamp(ubo.csm_bias.w, 0.5, 2.5));
    float bias = max(base_bias, texel_z * 0.45) * (is_char ? 1.45 : 1.0) + slope_bias;
    // Extra margin on blocker search prevents receiver texels on sloped ground from self-blocking
    float blocker_bias = bias * 1.55 + texel_z * 1.25;

    // Step 1: Blocker Search (center + 8-tap Vogel disk)
    float sd_c = sf_sample_csm_depth(casc, p_csm.xy);
    float search_uv = clamp(6.5 * texel * clamp(light_sz, 0.5, 1.6), 2.5 * texel, 11.0 * texel);
    float blocker_sum = 0.0;
    float blocker_cnt = 0.0;
    if (sd_c < 0.9999 && sd_c < (p_csm.z - blocker_bias)) {
        blocker_sum += sd_c;
        blocker_cnt += 1.0;
    }
    for (int i = 0; i < 8; ++i) {
        float r_n = sqrt((float(i) + 0.5) / 8.0);
        float ang = float(i) * kGoldenAngle + rot;
        vec2 off = vec2(cos(ang), sin(ang)) * (r_n * search_uv);
        vec2 suv = clamp(p_csm.xy + off, vec2(0.001), vec2(0.999));
        float sd = sf_sample_csm_depth(casc, suv);
        if (sd < 0.9999 && sd < (p_csm.z - blocker_bias)) {
            blocker_sum += sd;
            blocker_cnt += 1.0;
        }
    }

    // Fast early-out: no occluders in search disk -> fully lit
    if (blocker_cnt < 0.5) {
        return 1.0;
    }

    // Step 2: Physical Contact-Hardening Penumbra Width (capped at 9 texels for noise-free 16-tap PCF)
    float avg_blocker_z = blocker_sum / blocker_cnt;
    float blocker_dist_m = max((p_csm.z - avg_blocker_z) * zdepth, 0.0);
    float penumbra_m = blocker_dist_m * (0.024 * light_sz);
    float penumbra_uv = clamp(penumbra_m * uv_per_m, 0.70 * texel, 9.0 * texel);

    // Step 3: 16-tap Variable-Penumbra Vogel Disk PCF with receiver-plane slope bias
    float vis_sum = 0.0;
    float rot_pcf = rot + 1.13;
    for (int i = 0; i < 16; ++i) {
        float r_n = sqrt((float(i) + 0.5) / 16.0);
        float ang = float(i) * kGoldenAngle + rot_pcf;
        vec2 off = vec2(cos(ang), sin(ang)) * (r_n * penumbra_uv);
        vec2 suv = clamp(p_csm.xy + off, vec2(0.001), vec2(0.999));
        float sd = sf_sample_csm_depth(casc, suv);
        float tap_m = (r_n * penumbra_uv) / uv_per_m;
        float tap_bias = bias + slope * tap_m / zdepth * 0.65;
        vis_sum += (sd >= 0.9999 || (p_csm.z - tap_bias) <= sd) ? 1.0 : 0.0;
    }
    return vis_sum * (1.0 / 16.0);
}

vec3 sf_bilateral_mask(vec2 uv, vec3 sm_c_rgb, float z_c, vec3 N_c, float rot, int taps) {
    float rad = ubo.filter_params.x;
    if (rad <= 0.05) return sm_c_rgb;
    float r_eff = rad * clamp(0.75 + ubo.filter_params.w * z_c * 0.025, 0.75, 2.0);
    float w_sum = 1.25;
    vec3 sum_rgb = sm_c_rgb * 1.25;
    float f_taps = float(taps);
    for (int i = 0; i < taps; ++i) {
        float r_norm = sqrt((float(i) + 0.5) / f_taps);
        float ang = float(i) * kGoldenAngle + rot;
        vec2 off_px = vec2(cos(ang), sin(ang)) * (r_norm * r_eff);
        vec2 suv = clamp(uv + off_px * ubo.dims.zw, vec2(0.0), vec2(1.0));

        float sz = textureLod(u_lin_depth, suv, 0.0).r;
        vec3 N_s = unpack_normal(textureLod(u_gbuf_nom, suv, 0.0).rg);
        vec3 sm_s = textureLod(u_shadow_mask_raw, suv, 0.0).rgb;

        float w_sp = exp(-r_norm * r_norm * 1.6);
        float rel_dz = abs(sz - z_c) / max(z_c * ubo.filter_params.y, 0.025);
        float w_z = exp(-rel_dz * rel_dz);
        float w_n = pow(max(dot(N_c, N_s), 0.0), ubo.filter_params.z);
        float w = w_sp * w_z * w_n;

        sum_rgb += sm_s * w;
        w_sum += w;
    }
    return sum_rgb / max(w_sum, 1e-5);
}

void main() {
    ivec2 p = ivec2(gl_GlobalInvocationID.xy);
    uint lx = gl_LocalInvocationID.x;
    uint ly = gl_LocalInvocationID.y;
    bool in_bounds = (p.x < int(ubo.dims.x) && p.y < int(ubo.dims.y));

    vec4 sm_c = vec4(1.0);
    float z_c = 0.0;
    vec3 out_rgb = vec3(1.0);
    bool do_tile_denoise = false;

    if (in_bounds) {
        sm_c = texelFetch(u_shadow_mask_raw, p, 0);
        z_c = texelFetch(u_lin_depth, p, 0).r;
        out_rgb = sm_c.rgb;

        if (z_c > 0.01 && z_c <= 2000.0) {
            vec2 uv = (vec2(p) + 0.5) * ubo.dims.zw;
            vec3 N_c = unpack_normal(texelFetch(u_gbuf_nom, p, 0).rg);
            float rot = fract(52.9829189 * fract(dot(vec2(p), vec2(0.06711056, 0.00583715)))) * 6.2831853;

            bool want_pcss = (ubo.pcss_params.x > 0.5) && (ubo.csm_dist.w > 0.5) && (ubo.csm_zdepth.w >= 0.05);
            if (!want_pcss) {
                out_rgb = sf_bilateral_mask(uv, sm_c.rgb, z_c, N_c, rot, 12);
            } else {
                uint flags = uint(texelFetch(u_gbuf_etc, p, 0).a * 255.0 + 0.1);
                uint mat_id = flags & 3u;
                bool is_char = (mat_id == 2u || mat_id == 3u);
                vec3 N_geom = sf_geom_normal(p, uv, z_c, N_c);

                vec3 view_pos = sf_uv_to_view(uv, z_c);
                vec3 p0 = sf_csm_proj(ubo.csm_m0, view_pos);
                vec3 p1 = sf_csm_proj(ubo.csm_m1, view_pos);
                vec3 p2 = sf_csm_proj(ubo.csm_m2, view_pos);
                bool v0_ok = sf_csm_valid_pos(p0);
                bool v1_ok = sf_csm_valid_pos(p1);
                bool v2_ok = sf_csm_valid_pos(p2);

                float blend_frac = clamp(ubo.pcss_params.z, 0.0, 0.35);
                float far_fade   = clamp(ubo.pcss_params.w, 0.0, 0.40);
                float vis_pcss = 1.0;
                int primary_casc = -1;

                if (v0_ok) {
                    primary_casc = 0;
                    vis_pcss = sf_eval_csm_pcss(0, p0, N_geom, rot, is_char);
                    if (v1_ok && blend_frac > 0.001) {
                        float d0 = ubo.csm_dist.x;
                        float t_z  = (d0 > 1.0) ? smoothstep(d0 * (1.0 - blend_frac), d0, z_c) : 0.0;
                        float t_uv = 1.0 - smoothstep(0.002, 0.002 + blend_frac * 0.45, sf_edge_dist(p0));
                        float b01  = max(t_z, t_uv);
                        if (b01 > 0.001) {
                            float vis1 = sf_eval_csm_pcss(1, p1, N_geom, rot, is_char);
                            vis_pcss = mix(vis_pcss, vis1, b01);
                        }
                    }
                } else if (v1_ok) {
                    primary_casc = 1;
                    vis_pcss = sf_eval_csm_pcss(1, p1, N_geom, rot, is_char);
                    if (v2_ok && blend_frac > 0.001) {
                        float d1 = ubo.csm_dist.y;
                        float t_z  = (d1 > 1.0) ? smoothstep(d1 * (1.0 - blend_frac), d1, z_c) : 0.0;
                        float t_uv = 1.0 - smoothstep(0.002, 0.002 + blend_frac * 0.45, sf_edge_dist(p1));
                        float b12  = max(t_z, t_uv);
                        if (b12 > 0.001) {
                            float vis2 = sf_eval_csm_pcss(2, p2, N_geom, rot, is_char);
                            float d2 = ubo.csm_dist.z;
                            float f_z  = (d2 > 1.0 && far_fade > 0.001) ? smoothstep(d2 * (1.0 - far_fade), d2, z_c) : 0.0;
                            float f_uv = (far_fade > 0.001) ? (1.0 - smoothstep(0.002, 0.002 + far_fade * 0.45, sf_edge_dist(p2))) : 0.0;
                            vis2 = mix(vis2, 1.0, max(f_z, f_uv));
                            vis_pcss = mix(vis_pcss, vis2, b12);
                        }
                    }
                } else if (v2_ok) {
                    primary_casc = 2;
                    vis_pcss = sf_eval_csm_pcss(2, p2, N_geom, rot, is_char);
                    if (far_fade > 0.001) {
                        float d2 = ubo.csm_dist.z;
                        float f_z  = (d2 > 1.0) ? smoothstep(d2 * (1.0 - far_fade), d2, z_c) : 0.0;
                        float f_uv = 1.0 - smoothstep(0.002, 0.002 + far_fade * 0.45, sf_edge_dist(p2));
                        vis_pcss = mix(vis_pcss, 1.0, max(f_z, f_uv));
                    }
                }

                vec3 sm_bilat = sf_bilateral_mask(uv, sm_c.rgb, z_c, N_c, rot, 8);
                if (primary_casc < 0) {
                    out_rgb = sm_bilat;
                } else {
                    // Exact XC2 SunShadowMask channel layout (a299a459f92d0361.frag):
                    //   R = fma(csm * char, tone_c, tone_f)
                    //   G = fma(char,       tone_c, tone_f)  (pure character shadow + cloud attenuation)
                    //   B = fma(csm,        tone_c, tone_f)  (pure landscape CSM)
                    float sun_w = clamp(ubo.csm_zdepth.w, 0.0, 1.0);
                    float pcss_w = smoothstep(0.05, 0.20, sun_w) * (is_char ? 0.55 : 1.0);
                    float tone_c = (ubo.shadow_tone.w > 0.5) ? ubo.shadow_tone.x : (1.0 - mix(0.30, 0.0, smoothstep(0.12, 0.60, sun_w)));
                    float tone_f = (ubo.shadow_tone.w > 0.5) ? ubo.shadow_tone.y : mix(0.30, 0.0, smoothstep(0.12, 0.60, sun_w));
                    float char_vis = (tone_c > 0.01) ? clamp((sm_bilat.g - tone_f) / tone_c, 0.0, 1.0) : 1.0;
                    float out_r = clamp((vis_pcss * char_vis) * tone_c + tone_f, 0.0, 1.0);
                    float out_b = clamp(vis_pcss * tone_c + tone_f, 0.0, 1.0);
                    vec3 pcss_rgb = vec3(out_r, sm_bilat.g, out_b);

                    out_rgb = mix(sm_bilat, pcss_rgb, pcss_w);
                    do_tile_denoise = true;
                }
            }
        }
    }

    s_tile[ly][lx] = vec4(out_rgb, z_c);
    barrier();

    if (!in_bounds) return;

    if (do_tile_denoise) {
        vec3 acc = out_rgb * 2.0;
        float wsum = 2.0;
        float dz_inv = 1.0 / max(z_c * 0.02, 0.04);
        for (int dy = -1; dy <= 1; ++dy) {
            int ny = clamp(int(ly) + dy, 0, 7);
            for (int dx = -1; dx <= 1; ++dx) {
                if (dx == 0 && dy == 0) continue;
                int nx = clamp(int(lx) + dx, 0, 7);
                vec4 nb = s_tile[ny][nx];
                if (nb.a <= 0.01 || nb.a > 2000.0) continue;
                float dz = abs(nb.a - z_c) * dz_inv;
                float wz = exp(-dz * dz);
                float ws = (dx != 0 && dy != 0) ? 0.5 : 1.0;
                float w = wz * ws;
                acc += nb.rgb * w;
                wsum += w;
            }
        }
        out_rgb = acc / max(wsum, 1e-5);
    }

    imageStore(u_shadow_mask_out, p, vec4(out_rgb, sm_c.a));
}
"""

PROBE_COMP = r"""#version 450
layout(local_size_x = 1, local_size_y = 1) in;

layout(set = 0, binding = 0) uniform sampler2D u_gbuf_col;
layout(set = 0, binding = 1) uniform sampler2D u_gbuf_etc;
layout(set = 0, binding = 2) uniform sampler2D u_gbuf_nom;
layout(set = 0, binding = 3) uniform sampler2D u_lin_depth;
layout(set = 0, binding = 4) uniform sampler2D u_scene;
layout(set = 0, binding = 5) uniform sampler2D u_gi_ao;
layout(set = 0, binding = 6) uniform sampler2D u_cs;
layout(set = 0, binding = 7) uniform sampler2D u_ssr;
layout(set = 0, binding = 8) uniform sampler2D u_sky_probe;
layout(set = 0, binding = 9) uniform sampler2D u_out_color;
layout(set = 0, binding = 10, std140) uniform CompUbo {
""" + COMP_UBO_BODY + r"""} ubo;
layout(set = 0, binding = 11, std430) writeonly buffer ProbeOut {
    vec4 data[12];
} probe_out;
""" + GEN2_MATERIAL_GLSL + r"""
layout(push_constant) uniform ProbePush {
    vec4 uv_dims;     // x: u, y: v, z: gbuf_w, w: gbuf_h
    vec4 scene_info;  // x: scene_w, y: scene_h, z: flip_nom_y, w: 0
} pc;

vec3 probe_uv_to_view(vec2 uv, float dist) {
    vec2 ndc = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    return vec3((ndc.x - ubo.proj_xy.z) * dist * ubo.proj_xy.x,
                (ndc.y - ubo.proj_xy.w) * dist * ubo.proj_xy.y,
                -dist);
}

vec3 probe_vs_to_ws(vec3 v) {
    if (ubo.inv_v_row0.w < 0.5) return v;
    return normalize(vec3(dot(ubo.inv_v_row0.xyz, v),
                          dot(ubo.inv_v_row1.xyz, v),
                          dot(ubo.inv_v_row2.xyz, v)));
}

vec3 probe_vs_to_ws_vec(vec3 v) {
    if (ubo.inv_v_row0.w < 0.5) return v;
    return vec3(dot(ubo.inv_v_row0.xyz, v),
                dot(ubo.inv_v_row1.xyz, v),
                dot(ubo.inv_v_row2.xyz, v));
}

vec3 probe_mb_ao(vec3 alb, float ao) {
    vec3 a = 2.0404 * alb - 0.3324;
    vec3 b = -4.7951 * alb + 0.6417;
    vec3 c = 2.7552 * alb + 0.6903;
    return max(vec3(ao), ((ao * a + b) * ao + c) * ao);
}

void main() {
    vec2 uv = clamp(pc.uv_dims.xy, vec2(0.0), vec2(0.999999));
    vec4 gcol = textureLod(u_gbuf_col, uv, 0.0);
    vec4 getc = textureLod(u_gbuf_etc, uv, 0.0);
    vec4 gnom = textureLod(u_gbuf_nom, uv, 0.0);
    float lin_z = textureLod(u_lin_depth, uv, 0.0).r;
    vec4 scene = textureLod(u_scene, uv, 0.0);
    vec4 gi_sample = textureLod(u_gi_ao, uv, 0.0);
    float cs = clamp(textureLod(u_cs, uv, 0.0).r, 0.0, 1.0);
    vec4 ssr_sample = textureLod(u_ssr, uv, 0.0);
    vec4 out_final = textureLod(u_out_color, uv, 0.0);

    Gen2MatResult gm = pbr_eval_material(getc);
    float nx = gnom.x * 2.0 - 1.0;
    float ny = gnom.y * 2.0 - 1.0;
    if (pc.scene_info.z > 0.5) ny = -ny;
    float nz = sqrt(max(1.0 - nx * nx - ny * ny, 0.0));
    vec3 N_vs = normalize(vec3(nx, ny, nz));
    vec3 N_ws = probe_vs_to_ws(N_vs);

    const vec3 luma_w = vec3(0.2126, 0.7152, 0.0722);
    float ao = clamp(gi_sample.a, 0.0, 1.0);
    float y_base = dot(max(scene.rgb, vec3(0.0)), luma_w);
    float y_final = dot(max(out_final.rgb, vec3(0.0)), luma_w);
    float e_ind = 0.0;
    float e_spec = 0.0;
    float e_atmo = y_final - y_base;
    float m4_wet_mask = 0.0;

    if (lin_z > 0.01 && lin_z <= 800.0 && gm.flags != 0u && !(gm.mat_id == 0u && lin_z > 120.0)) {
        vec3 zen = max(texelFetch(u_sky_probe, ivec2(0, 0), 0).rgb, vec3(0.02));
        vec3 hor = max(texelFetch(u_sky_probe, ivec2(1, 0), 0).rgb, vec3(0.02));
        vec3 gnd = max(texelFetch(u_sky_probe, ivec2(2, 0), 0).rgb, vec3(0.01));
        vec3 probe_sun_ws = normalize(texelFetch(u_sky_probe, ivec2(3, 0), 0).xyz + vec3(0.0, 1e-4, 0.0));
        bool have_eng = (ubo.engine_amb_col.w > 0.5);
        float sun_w = have_eng ? clamp(ubo.engine_sun_dir.w, 0.0, 1.0) : 1.0;
        vec3 eng_sun_d = normalize(ubo.engine_sun_dir.xyz + vec3(0.0, 1e-4, 0.0));
        vec3 sun_dir_ws = have_eng ? eng_sun_d : ((ubo.manual_sun_ws.w > 0.5) ? probe_sun_ws : normalize(ubo.manual_sun_ws.xyz));
        vec3 sun_tint = vec3(1.0);
        if (sun_w > 0.001) {
            vec3 sc = max(ubo.engine_sun_col.rgb, vec3(0.0));
            float sl = max(dot(sc, luma_w), 1e-4);
            sun_tint = mix(vec3(1.0), clamp(sc / sl, vec3(0.65), vec3(1.45)), sun_w);
        }

        vec3 view_pos = probe_uv_to_view(uv, lin_z);
        vec3 V_vs = normalize(-view_pos);
        vec3 R_vs = reflect(-V_vs, N_vs);
        vec3 R_ws = probe_vs_to_ws(R_vs);
        vec3 V_ray_ws = probe_vs_to_ws(normalize(view_pos));
        bool have_wp = (ubo.inv_v_trans.w > 0.5 && ubo.inv_v_row0.w > 0.5);
        vec3 world_pos = have_wp ? (ubo.inv_v_trans.xyz + probe_vs_to_ws_vec(view_pos)) : vec3(0.0);

        vec3 albedo_lin = pow(max(gcol.rgb, vec3(0.0)), vec3(2.2));
        float roughness = gm.r1;
        float metalness = gm.m1;
        float eff_rough = roughness;
        vec3 albedo_wet = albedo_lin;
        bool m4_is_foliage = (gm.mat_id == 0u && (gm.flags & 0x04u) != 0u);
        if (ubo.gen2_world_cfg0.x > 0.5) {
            float m4_w = clamp(ubo.gen2_world_cfg0.y, 0.0, 1.0);
            if (m4_w > 0.005 && gm.mat_id != 2u && gm.mat_id != 3u) {
                float up_w = smoothstep(0.20, 0.80, N_ws.y);
                float dist_w = 1.0 - smoothstep(140.0, 420.0, lin_z);
                m4_wet_mask = m4_w * up_w * dist_w * (m4_is_foliage ? 0.30 : 1.0);
                eff_rough = mix(eff_rough, 0.06, m4_wet_mask * clamp(ubo.gen2_world_cfg0.z, 0.0, 1.0));
                albedo_wet *= mix(1.0, 1.0 - clamp(ubo.gen2_world_cfg0.w, 0.0, 0.6), m4_wet_mask * (1.0 - metalness));
            }
            if (m4_is_foliage && ubo.gen2_world_cfg2.y > 0.005) {
                eff_rough = max(eff_rough, mix(0.48, 0.84, clamp(ubo.gen2_world_cfg2.y, 0.0, 1.0)));
            }
        }

        float char_scale = (gm.mat_id == 2u) ? clamp(1.0 - ubo.cfg0.z, 0.0, 1.0) : 1.0;
        float char_metal = (gm.mat_id == 2u) ? smoothstep(0.20, 0.55, metalness) : 0.0;
        float char_skin = 0.0;
        if (gm.mat_id == 2u) {
            float nonmetal = 1.0 - smoothstep(0.02, 0.15, metalness);
            char_skin = nonmetal * smoothstep(0.02, 0.08, gcol.r - gcol.g) * smoothstep(-0.01, 0.05, gcol.g - gcol.b)
                      * smoothstep(0.38, 0.58, gcol.r) * (1.0 - smoothstep(0.42, 0.65, gcol.r - gcol.b));
        }
        float char_armor_spec = max(ubo.cfg9.y, 0.5);
        float char_cs_scale = (gm.mat_id == 2u) ? mix(mix(ubo.cfg9.x, char_scale * 0.35, char_skin), max(ubo.cfg9.x, 0.85), char_metal) : 1.0;
        float char_ao_scale = (gm.mat_id == 2u) ? mix(mix(char_scale, char_scale * 0.45, char_skin), max(char_scale, 0.85), char_metal) : 1.0;
        float char_sky_scale = (gm.mat_id == 2u) ? mix(mix(char_scale, char_scale * 0.65, char_skin), max(char_scale, 0.85), char_metal) : 1.0;

        float raw_alb_luma = max(dot(albedo_lin, luma_w), 0.04);
        float est_lit = clamp(y_base / raw_alb_luma, 0.0, 2.0);
        vec3 cur = max(scene.rgb, vec3(0.0));

        // Stage 1-3: Occlusion & Indirect (De-light, GTAO, CS, Skylight, Shadow Contrast, SSGI)
        if (ubo.cfg10.w > 0.001) {
            float dark_band = smoothstep(0.01, 0.08, est_lit) * (1.0 - smoothstep(0.28, 0.72, est_lit));
            float dl_char = (gm.mat_id == 2u) ? (0.35 * (1.0 - 0.50 * char_skin)) : 1.0;
            float dl_day = have_eng ? mix(0.75, 1.0, sun_w) : 1.0;
            cur *= 1.0 + dark_band * clamp(ubo.cfg10.w, 0.0, 1.0) * 0.75 * dl_char * dl_day;
        }
        if (ubo.cfg1.y > 0.5 && ubo.cfg0.x > 0.001) {
            float eff_ao = mix(1.0, ao, clamp(ubo.cfg0.x * char_ao_scale, 0.0, 1.0));
            cur *= probe_mb_ao(gcol.rgb, eff_ao);
        }
        if (ubo.cfg1.z > 0.5 && ubo.cfg0.y > 0.001) {
            cur *= mix(1.0, cs, clamp(ubo.cfg0.y * char_cs_scale, 0.0, 1.0));
        }
        bool g2_light_en = (ubo.gen2_light_cfg0.x > 0.5);
        float g2_pt_spec = g2_light_en ? clamp(ubo.gen2_light_cfg0.z, 0.0, 2.0) : 1.0;
        float g2_dedup = g2_light_en ? clamp(ubo.gen2_light_cfg0.w, 0.0, 1.0) : 0.0;
        float g2_night_floor = g2_light_en ? clamp(ubo.gen2_light_cfg1.x, 0.0, 0.50) : 0.0;
        float sky_vis = clamp(N_ws.y * 0.5 + 0.5, 0.0, 1.0) * ao;
        float g2_indoor_w = 0.0;
        if (g2_light_en) {
            if (ubo.gen2_light_cfg1.y >= -0.001) {
                g2_indoor_w = clamp(ubo.gen2_light_cfg1.y, 0.0, 1.0);
            } else {
                g2_indoor_w = clamp((1.0 - smoothstep(0.15, 0.65, sky_vis)) * (1.0 - sun_w) * 0.75, 0.0, 0.85);
            }
        }
        if (ubo.cfg3.x > 0.5 && ubo.cfg4.x > 0.001) {
            float sky_str = ubo.cfg4.x * mix(1.0, 0.25, g2_indoor_w);
            float sky_mod = mix(1.0 - 0.30 * sky_str * char_sky_scale, 1.0 + 0.16 * sky_str * char_sky_scale, sky_vis);
            vec3 shadow_tint = mix(vec3(1.0), normalize(zen) * 1.35, clamp((1.0 - sky_vis) * 0.18 * sky_str * char_sky_scale, 0.0, 0.45));
            cur = cur * sky_mod * shadow_tint;
        }
        if (ubo.cfg3.x > 0.5 && ubo.cfg4.y > 0.001) {
            float char_sc_w = (gm.mat_id == 2u) ? mix(char_scale * 0.25 * (1.0 - 0.6 * char_skin), 0.70, char_metal) : 1.0;
            float sc = clamp(ubo.cfg4.y, 0.0, 1.0) * char_sc_w;
            float lum = max(dot(cur, luma_w), 1e-4);
            float target_lum = pow(lum / 0.18, 1.0 + sc * 0.42) * 0.18;
            cur *= mix(1.0, clamp(target_lum / lum, 0.45, 1.85), sc);
        }
        if (ubo.cfg1.w > 0.5 && ubo.cfg2.x > 0.001) {
            vec3 gi_rgb = max(gi_sample.rgb, vec3(0.0));
            vec3 gi_sat = max(mix(vec3(dot(gi_rgb, luma_w)), gi_rgb, ubo.cfg2.y), vec3(0.0));
            float gi_char = (gm.mat_id == 2u) ? mix(0.20, 1.0, char_scale) : 1.0;
            cur += gi_sat * albedo_wet * (1.0 - metalness * 0.85) * ubo.cfg2.x * gi_char;
        }
        float y_after_ind = dot(max(cur, vec3(0.0)), luma_w);
        e_ind = y_after_ind - y_base;

        // Stage 4: Specular & Local Lights (Sky IBL + SSR + Top-8 Point Lights + Moonlight + M2 Night Contrast)
        vec3 F0 = mix(vec3(0.04), albedo_wet, metalness);
        float NdotV = clamp(dot(N_vs, V_vs), 0.0, 1.0);
        vec3 F = F0 + (max(vec3(1.0 - eff_rough), F0) - F0) * pow(1.0 - NdotV, 5.0);
        float smooth_f = clamp(1.0 - eff_rough, 0.0, 1.0);
        vec3 hemi_sky = (R_ws.y >= 0.0)
            ? mix(hor, zen, pow(clamp(R_ws.y, 0.0, 1.0), 0.65))
            : mix(hor, gnd, pow(clamp(-R_ws.y, 0.0, 1.0), 0.55));
        float sun_glint = pow(max(dot(R_ws, sun_dir_ws), 0.0), mix(128.0, 8.0, eff_rough)) * (smooth_f * smooth_f);
        if (have_eng) sun_glint *= mix(0.20, 1.0, sun_w);
        vec3 sky_ibl_col = min(hemi_sky, vec3(0.55)) + min(max(hor, vec3(0.35)) * sun_tint, vec3(0.75)) * (sun_glint * 0.90);
        float refl_dist = mix(1.0 - smoothstep(30.0, 110.0, lin_z), 1.0 - smoothstep(80.0, 260.0, lin_z), smoothstep(0.25, 0.55, metalness));

        float spec_occ = mix(0.25, 1.0, ao) * (smooth_f * smooth_f) * refl_dist;
        float night_ibl = have_eng ? mix(mix(0.55, 1.0, smoothstep(0.25, 0.55, metalness)), 1.0, sun_w) : 1.0;
        vec3 ibl_refl = (ubo.cfg3.x > 0.5) ? (sky_ibl_col * spec_occ * ubo.cfg3.y * night_ibl * (g2_light_en ? mix(1.0, 0.30, g2_indoor_w) : 1.0)) : vec3(0.0);
        float ssr_a = (ubo.cfg2.z > 0.5) ? clamp(ssr_sample.a * ubo.cfg2.w * refl_dist * smooth_f, 0.0, 1.0) : 0.0;
        vec3 final_refl = (ubo.cfg3.x > 0.5) ? mix(ibl_refl, max(ssr_sample.rgb, vec3(0.0)), ssr_a) : (max(ssr_sample.rgb, vec3(0.0)) * ssr_a);
        float refl_char = (gm.mat_id == 2u)
            ? mix(char_scale * 0.18 * (1.0 - 0.75 * char_skin), clamp(0.90 * char_armor_spec, 0.0, 1.5), smoothstep(0.30, 0.60, metalness))
            : 1.0;
        vec3 refl_w = clamp(F * refl_char * gm.spec_scale, vec3(0.0), vec3(0.95));
        if ((ubo.cfg3.x > 0.5 && ubo.cfg3.y > 0.001) || ssr_a > 0.001) {
            cur = mix(cur, final_refl, refl_w * 0.65);
        }

        vec3 pt_pbr_out = vec3(0.0);
        if (ubo.cfg8.w > 0.001 && ubo.inv_v_trans.w > 0.5) {
            int n_pts = clamp(int(ubo.engine_char_dir.w + 0.5), 0, 8);
            if (n_pts > 0) {
                vec3 V_ws = -V_ray_ws;
                float pt_rough = clamp(max(eff_rough, 0.16), 0.16, 0.995);
                float a = pt_rough * pt_rough;
                float a2 = a * a;
                float k = ((pt_rough + 1.0) * (pt_rough + 1.0)) * 0.125;
                float Gv = NdotV / (NdotV * (1.0 - k) + k);
                float pt_spec_char = (gm.mat_id == 2u) ? mix(char_scale * 0.20 * (1.0 - 0.65 * char_skin), char_armor_spec, char_metal) : gm.spec_scale;
                float metal_pt_boost = mix(0.55, 1.85, smoothstep(0.25, 0.70, metalness));
                vec3 pt_accum = vec3(0.0);
                for (int i = 0; i < n_pts; ++i) {
                    vec3 to_l = ubo.pt_pos_rad[i].xyz - world_pos;
                    float dist2 = dot(to_l, to_l);
                    float rad = max(ubo.pt_pos_rad[i].w, 0.25);
                    if (dist2 >= rad * rad || dist2 <= 1e-5) continue;
                    float ratio = sqrt(dist2) / rad;
                    float win = clamp(1.0 - ratio * ratio * ratio * ratio, 0.0, 1.0);
                    float att = (win * win) / (1.0 + dist2 / max(rad * rad * 0.22, 1.0));
                    vec3 L_ws = to_l * inversesqrt(dist2);
                    float raw_nl = dot(N_ws, L_ws);
                    float NdotL = max(raw_nl, 0.0);
                    vec3 spec = vec3(0.0);
                    if (NdotL > 0.0) {
                        vec3 H = normalize(V_ws + L_ws);
                        float NdotH = max(dot(N_ws, H), 0.0);
                        float VdotH = max(dot(V_ws, H), 0.0);
                        float denom = NdotH * NdotH * (a2 - 1.0) + 1.0;
                        float D = a2 / max(3.14159265 * denom * denom, 1e-5);
                        float Gl = NdotL / (NdotL * (1.0 - k) + k);
                        vec3 F_pt = F0 + (1.0 - F0) * pow(1.0 - VdotH, 5.0);
                        spec = min((D * Gv * Gl * F_pt) / max(4.0 * NdotV * NdotL, 1e-4), vec3(4.5));
                    }
                    vec3 raw_lcol = max(ubo.pt_col_int[i].rgb, vec3(0.0));
                    float lmax = max(raw_lcol.r, max(raw_lcol.g, raw_lcol.b));
                    vec3 lcol = raw_lcol / (1.0 + lmax * 0.15);
                    pt_accum += lcol * att * (spec * NdotL * pt_spec_char * metal_pt_boost * g2_pt_spec) * mix(0.35, 1.0, ao);
                }
                float pt_cs_vis = (ubo.cfg1.z > 0.5 && sun_w < 0.15) ? mix(0.25, 1.0, cs) : 1.0;
                pt_pbr_out = min(pt_accum * ubo.cfg8.w * pt_cs_vis, vec3(3.0));
                cur += pt_pbr_out;
            }
        }
        if (ubo.cfg9.w > 0.001 && sun_w < 0.25 && have_eng && ubo.engine_sun_dir.y > 0.08) {
            float night_w = (1.0 - smoothstep(0.0, 0.25, sun_w)) * smoothstep(0.08, 0.22, ubo.engine_sun_dir.y);
            float moon_yield = 1.0 - smoothstep(0.02, 0.14, dot(pt_pbr_out, luma_w));
            vec3 moon_dir_ws = normalize(ubo.engine_sun_dir.xyz);
            vec3 moon_col = max(ubo.engine_sun_col.rgb, vec3(0.14, 0.24, 0.42));
            float m_spec = pow(max(dot(R_ws, moon_dir_ws), 0.0), mix(96.0, 12.0, eff_rough)) * (smooth_f * smooth_f);
            float m_char_spec = (gm.mat_id == 2u) ? mix(0.25 * (1.0 - 0.6 * char_skin), char_armor_spec, char_metal) : 1.0;
            vec3 moon_diff = albedo_wet * (1.0 - metalness * 0.85) * max(dot(N_ws, moon_dir_ws), 0.0) * 0.065 * ((gm.mat_id == 2u) ? 0.55 : 1.0);
            vec3 moon_spec_c = F * m_spec * 0.35 * m_char_spec * refl_dist;
            float moon_vis = mix(0.30, 1.0, ao) * ((ubo.cfg1.z > 0.5) ? mix(0.35, 1.0, cs) : 1.0);
            cur += moon_col * (moon_diff + moon_spec_c) * moon_vis * night_w * moon_yield * ubo.cfg9.w * (g2_light_en ? mix(1.0, 0.15, g2_indoor_w) : 1.0);
        }
        if (g2_light_en && gm.mat_id != 2u && sun_w < 0.25) {
            float g2_night_w = 1.0 - smoothstep(0.0, 0.25, sun_w);
            if (g2_night_floor > 0.001) {
                cur *= mix(1.0, 1.0 - g2_night_floor, (1.0 - smoothstep(0.06, 0.55, est_lit)) * g2_night_w);
            }
            if (g2_dedup > 0.001) {
                float lit_band = smoothstep(0.22, 0.65, est_lit) * (1.0 - smoothstep(1.10, 1.85, est_lit)) * g2_night_w * (1.0 - metalness * 0.70);
                cur *= mix(1.0, 1.0 - 0.28 * g2_dedup, lit_band);
            }
        }
        float y_after_spec = dot(max(cur, vec3(0.0)), luma_w);
        e_spec = y_after_spec - y_after_ind;
        e_atmo = y_final - y_after_spec;
    }

    vec2 gpx = floor(uv * max(pc.uv_dims.zw, vec2(1.0)));
    vec2 spx = floor(uv * max(pc.scene_info.xy, vec2(1.0)));

    probe_out.data[0] = gcol;
    probe_out.data[1] = getc;
    probe_out.data[2] = vec4(N_vs, lin_z);
    probe_out.data[3] = vec4(gm.r0, gm.m0, gm.r1, gm.m1);
    probe_out.data[4] = vec4(float(gm.flags), float(gm.etc_b), float(gm.mat_id), float(gm.hit_rule));
    probe_out.data[5] = vec4(gpx.x, gpx.y, spx.x, spx.y);
    probe_out.data[6] = vec4(gm.spec_scale, ao, m4_wet_mask, y_final);
    probe_out.data[7] = vec4(y_base, e_ind, e_spec, e_atmo);
    probe_out.data[8] = vec4(0.0);
    probe_out.data[9] = vec4(0.0);
    probe_out.data[10] = vec4(0.0);
    probe_out.data[11] = vec4(0.0);
}
"""

BLOOM_DOWN_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_src;
layout(set = 0, binding = 1, rgba16f) writeonly uniform image2D u_dst;

layout(push_constant) uniform Push {
    vec4 dims;    // x: dst_w, y: dst_h, z: 1/src_w, w: 1/src_h
    vec4 params;  // x: is_first_mip (1/0), y: threshold, z: knee, w: clamp_max
} pc;

float karis_w(vec3 c) {
    float l = dot(c, vec3(0.2126, 0.7152, 0.0722));
    return 1.0 / (1.0 + max(l, 0.0));
}

vec3 prefilter(vec3 c, float thresh, float knee, float cmax) {
    if (any(isnan(c)) || any(isinf(c))) return vec3(0.0);
    c = max(c, vec3(0.0));
    float peak = max(c.r, max(c.g, c.b));
    if (peak > cmax) c *= (cmax / peak);
    peak = min(peak, cmax);
    float rq = clamp(peak - thresh + knee, 0.0, 2.0 * knee);
    rq = (rq * rq) / max(4.0 * knee, 1e-4);
    float contrib = max(rq, peak - thresh) / max(peak, 1e-4);
    return c * contrib;
}

void main() {
    ivec2 p = ivec2(gl_GlobalInvocationID.xy);
    if (p.x >= int(pc.dims.x) || p.y >= int(pc.dims.y)) return;

    vec2 uv = (vec2(p) + 0.5) / pc.dims.xy;
    vec2 ts = pc.dims.zw;

    // 13-tap Jimenez 2014 (CoD:AW) energy-preserving downsample
    vec3 a = textureLod(u_src, uv + vec2(-2.0,  2.0) * ts, 0.0).rgb;
    vec3 b = textureLod(u_src, uv + vec2( 0.0,  2.0) * ts, 0.0).rgb;
    vec3 c = textureLod(u_src, uv + vec2( 2.0,  2.0) * ts, 0.0).rgb;
    vec3 d = textureLod(u_src, uv + vec2(-2.0,  0.0) * ts, 0.0).rgb;
    vec3 e = textureLod(u_src, uv,                         0.0).rgb;
    vec3 f = textureLod(u_src, uv + vec2( 2.0,  0.0) * ts, 0.0).rgb;
    vec3 g = textureLod(u_src, uv + vec2(-2.0, -2.0) * ts, 0.0).rgb;
    vec3 h = textureLod(u_src, uv + vec2( 0.0, -2.0) * ts, 0.0).rgb;
    vec3 i = textureLod(u_src, uv + vec2( 2.0, -2.0) * ts, 0.0).rgb;
    vec3 j = textureLod(u_src, uv + vec2(-1.0,  1.0) * ts, 0.0).rgb;
    vec3 k = textureLod(u_src, uv + vec2( 1.0,  1.0) * ts, 0.0).rgb;
    vec3 l = textureLod(u_src, uv + vec2(-1.0, -1.0) * ts, 0.0).rgb;
    vec3 m = textureLod(u_src, uv + vec2( 1.0, -1.0) * ts, 0.0).rgb;

    vec3 out_c;
    if (pc.params.x > 0.5) {
        float th = max(pc.params.y, 0.05);
        float kn = max(pc.params.z, 0.05);
        float cm = max(pc.params.w, 1.0);
        a = prefilter(a, th, kn, cm); b = prefilter(b, th, kn, cm); c = prefilter(c, th, kn, cm);
        d = prefilter(d, th, kn, cm); e = prefilter(e, th, kn, cm); f = prefilter(f, th, kn, cm);
        g = prefilter(g, th, kn, cm); h = prefilter(h, th, kn, cm); i = prefilter(i, th, kn, cm);
        j = prefilter(j, th, kn, cm); k = prefilter(k, th, kn, cm); l = prefilter(l, th, kn, cm);
        m = prefilter(m, th, kn, cm);
        vec3 g0 = (a + b + d + e) * 0.25;
        vec3 g1 = (b + c + e + f) * 0.25;
        vec3 g2 = (d + e + g + h) * 0.25;
        vec3 g3 = (e + f + h + i) * 0.25;
        vec3 g4 = (j + k + l + m) * 0.25;
        float w0 = karis_w(g0) * 0.125;
        float w1 = karis_w(g1) * 0.125;
        float w2 = karis_w(g2) * 0.125;
        float w3 = karis_w(g3) * 0.125;
        float w4 = karis_w(g4) * 0.500;
        out_c = (g0 * w0 + g1 * w1 + g2 * w2 + g3 * w3 + g4 * w4) / max(w0 + w1 + w2 + w3 + w4, 1e-5);
    } else {
        out_c = e * 0.125
              + (a + c + g + i) * 0.03125
              + (b + d + f + h) * 0.0625
              + (j + k + l + m) * 0.125;
    }
    imageStore(u_dst, p, vec4(max(out_c, vec3(0.0)), 1.0));
}
"""

BLOOM_UP_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_prev_up;
layout(set = 0, binding = 1) uniform sampler2D u_curr_down;
layout(set = 0, binding = 2, rgba16f) writeonly uniform image2D u_dst;

layout(push_constant) uniform Push {
    vec4 dims;    // x: dst_w, y: dst_h, z: 1/prev_w, w: 1/prev_h
    vec4 params;  // x: filter_radius, y: scatter_weight, zw: unused
} pc;

void main() {
    ivec2 p = ivec2(gl_GlobalInvocationID.xy);
    if (p.x >= int(pc.dims.x) || p.y >= int(pc.dims.y)) return;

    vec2 uv = (vec2(p) + 0.5) / pc.dims.xy;
    vec2 ts = pc.dims.zw * max(pc.params.x, 0.25);

    // 9-tap 3x3 tent filter
    vec3 s = textureLod(u_prev_up, uv + vec2(-ts.x,  ts.y), 0.0).rgb * 1.0
           + textureLod(u_prev_up, uv + vec2(  0.0,  ts.y), 0.0).rgb * 2.0
           + textureLod(u_prev_up, uv + vec2( ts.x,  ts.y), 0.0).rgb * 1.0
           + textureLod(u_prev_up, uv + vec2(-ts.x,   0.0), 0.0).rgb * 2.0
           + textureLod(u_prev_up, uv,                      0.0).rgb * 4.0
           + textureLod(u_prev_up, uv + vec2( ts.x,   0.0), 0.0).rgb * 2.0
           + textureLod(u_prev_up, uv + vec2(-ts.x, -ts.y), 0.0).rgb * 1.0
           + textureLod(u_prev_up, uv + vec2(  0.0, -ts.y), 0.0).rgb * 2.0
           + textureLod(u_prev_up, uv + vec2( ts.x, -ts.y), 0.0).rgb * 1.0;
    s *= (1.0 / 16.0);

    vec3 base = textureLod(u_curr_down, uv, 0.0).rgb;
    float sc = clamp(pc.params.y, 0.05, 0.95);
    // Standard Jimenez progressive additive upsample preserves tight inner halo + silky wide scatter
    vec3 out_c = base + s * sc;
    imageStore(u_dst, p, vec4(max(out_c, vec3(0.0)), 1.0));
}
"""

BLOOM_APPLY_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_scene;
layout(set = 0, binding = 1) uniform sampler2D u_bloom;
layout(set = 0, binding = 2, rgba16f) writeonly uniform image2D u_dst;

layout(push_constant) uniform Push {
    vec4 dims;    // x: w, y: h, z: 1/w, w: 1/h
    vec4 params;  // x: strength, y: split_x, zw: unused
} pc;

void main() {
    ivec2 p = ivec2(gl_GlobalInvocationID.xy);
    if (p.x >= int(pc.dims.x) || p.y >= int(pc.dims.y)) return;

    vec4 sc = texelFetch(u_scene, p, 0);
    vec2 uv = (vec2(p) + 0.5) * pc.dims.zw;
    if (uv.x > pc.params.y) {
        imageStore(u_dst, p, sc);
        return;
    }
    vec3 b = max(textureLod(u_bloom, uv, 0.0).rgb, vec3(0.0));
    // Soft highlight shoulder prevents eye/face blowouts while preserving silky atmospheric halo
    // Normalize progressive 7-mip sum so strength slider stays intuitive and visibly responsive
    vec3 b_norm = b * (pc.params.x * 0.28);
    vec3 b_soft = b_norm / (vec3(1.0) + b_norm * 0.25);
    imageStore(u_dst, p, vec4(max(sc.rgb + b_soft, vec3(0.0)), sc.a));
}
"""

SHADERS = [
    ("kPbrDepthLinearizeCs", "pbr_depth_lin.comp", DEPTH_LINEARIZE_COMP),
    ("kPbrPrepHalfCs", "pbr_prep_half.comp", PREP_HALF_COMP),
    ("kPbrSkyProbeCs", "pbr_sky_probe.comp", SKY_PROBE_COMP),
    ("kPbrSsgiCs", "pbr_ssgi.comp", SSGI_COMP),
    ("kPbrContactShadowsCs", "pbr_contact_shadows.comp", CONTACT_SHADOWS_COMP),
    ("kPbrSsrCs", "pbr_ssr.comp", SSR_COMP),
    ("kPbrTemporalDenoiseCs", "pbr_temporal.comp", TEMPORAL_DENOISE_COMP),
    ("kPbrShadowFilterCs", "pbr_shadow_filter.comp", SHADOW_FILTER_COMP),
    ("kPbrCsmCopyCs", "pbr_csm_copy.comp", CSM_COPY_COMP),
    ("kPbrFroxelInjectCs", "pbr_froxel_inject.comp", FROXEL_INJECT_COMP),
    ("kPbrFroxelIntegrateCs", "pbr_froxel_integrate.comp", FROXEL_INTEGRATE_COMP),
    ("kPbrCompositeCs", "pbr_composite.comp", COMPOSITE_COMP),
    ("kPbrProbeCs", "pbr_probe.comp", PROBE_COMP),
    ("kPbrBloomDownCs", "pbr_bloom_down.comp", BLOOM_DOWN_COMP),
    ("kPbrBloomUpCs", "pbr_bloom_up.comp", BLOOM_UP_COMP),
    ("kPbrBloomApplyCs", "pbr_bloom_apply.comp", BLOOM_APPLY_COMP),
]

HEADER = """// GENERATED by scripts/gen_pbr_shaders.py: do not edit
// SPIR-V compute shaders for PBR & lighting (Sky Probe + IBL + Skylighting + Atmosphere + SSGI + SSR + Temporal + CS
// + the official XC2 toon gradient ramp, debug view 19).
"""


def compile_glsl(glslc, src_name, text, tmp):
    src = os.path.join(tmp, src_name)
    with open(src, "w", newline="\n") as f:
        f.write(text)
    res = subprocess.run([glslc, "-O", "--target-env=vulkan1.3", "-o", "-", src], capture_output=True)
    if res.returncode != 0:
        sys.stderr.write("glslc failed on %s:\n%s" % (src_name, res.stderr.decode(errors="replace")))
        sys.exit(1)
    if res.stderr:
        sys.stderr.write("glslc warnings on %s:\n%s" % (src_name, res.stderr.decode(errors="replace")))
    return res.stdout


def validate(spirv_val, spv, name, tmp):
    path = os.path.join(tmp, name + ".spv")
    with open(path, "wb") as f:
        f.write(spv)
    res = subprocess.run([spirv_val, "--target-env", "vulkan1.3", path], capture_output=True, text=True)
    return res.returncode == 0, (res.stdout + res.stderr).strip()


def hex_words(words, name):
    lines = ["static const uint32_t %s[] = {\n" % name]
    for i in range(0, len(words), 8):
        lines.append("    " + ", ".join("0x%08x" % w for w in words[i:i + 8]) + ",\n")
    lines.append("};\n")
    return "".join(lines)


def main():
    glslc = tool("GLSLC", "glslc")
    spirv_val = tool("SPIRV_VAL", "spirv-val")
    body = [HEADER]
    rows = []
    failed = False
    with tempfile.TemporaryDirectory() as tmp:
        for cname, src_name, text in SHADERS:
            spv = compile_glsl(glslc, src_name, text, tmp)
            if len(spv) % 4:
                sys.stderr.write("%s: SPIR-V size is not a multiple of 4\n" % cname)
                sys.exit(1)
            ok, msg = validate(spirv_val, spv, cname, tmp)
            words = struct.unpack("<%dI" % (len(spv) // 4), spv)
            rows.append((cname, len(words), "PASS" if ok else "FAIL"))
            if not ok:
                failed = True
                sys.stderr.write("spirv-val failed on %s:\n%s\n" % (cname, msg))
            body.append("\n" + hex_words(words, cname))
    print("%-24s %10s  %s" % ("name", "words", "spirv-val"))
    for name, n, verdict in rows:
        print("%-24s %10d  %s" % (name, n, verdict))
    if failed:
        print("FAILED: pbr_shaders.inc not written")
        sys.exit(1)
    with open(out_path, "w", newline="\n") as f:
        f.write("".join(body))
    print("wrote %s" % out_path)


if __name__ == "__main__":
    main()
