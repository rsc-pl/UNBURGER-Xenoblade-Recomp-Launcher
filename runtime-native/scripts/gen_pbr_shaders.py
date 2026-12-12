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
layout(set = 0, binding = 3, rgba32f) writeonly uniform image2D u_sky_probe_curr;

layout(push_constant) uniform Push {
    vec4 dims;        // x: half_w, y: half_h, z: 1/half_w, w: 1/half_h
    vec4 proj_xy;     // x: |p32|/p00, y: |p32|/|p11|, z: jit_x, w: jit_y
    vec4 inv_v_row0;  // xyz: row 0 of inv(view) rotation
    vec4 inv_v_row1;  // xyz: row 1 of inv(view) rotation
    vec4 inv_v_row2;  // xyz: row 2 of inv(view) rotation
    vec4 params;      // x: reset_probe, y: smooth_alpha, z: cam_valid, w: unused
} pc;

shared vec4 s_zen[256];
shared vec4 s_hor[256];
shared vec4 s_gnd[256];
shared vec4 s_sun[256];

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

    s_zen[tid] = zen;
    s_hor[tid] = hor;
    s_gnd[tid] = gnd;
    s_sun[tid] = sun;
    barrier();

    if (tid == 0u) {
        vec4 z_acc = vec4(0.0), h_acc = vec4(0.0), g_acc = vec4(0.0), s_acc = vec4(0.0);
        for (uint i = 0u; i < 256u; ++i) {
            z_acc += s_zen[i];
            h_acc += s_hor[i];
            g_acc += s_gnd[i];
            s_acc += s_sun[i];
        }

        bool rst = pc.params.x > 0.5;
        vec4 p_zen = texelFetch(u_sky_probe_prev, ivec2(0, 0), 0);
        vec4 p_hor = texelFetch(u_sky_probe_prev, ivec2(1, 0), 0);
        vec4 p_gnd = texelFetch(u_sky_probe_prev, ivec2(2, 0), 0);
        vec4 p_sun = texelFetch(u_sky_probe_prev, ivec2(3, 0), 0);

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

        imageStore(u_sky_probe_curr, ivec2(0, 0), vec4(out_zen, sky_frac));
        imageStore(u_sky_probe_curr, ivec2(1, 0), vec4(out_hor, 1.0));
        imageStore(u_sky_probe_curr, ivec2(2, 0), vec4(out_gnd, 1.0));
        imageStore(u_sky_probe_curr, ivec2(3, 0), vec4(out_sun, out_lum));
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

SSR_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_lin_depth;
layout(set = 0, binding = 1) uniform sampler2D u_gbuf_nom;
layout(set = 0, binding = 2) uniform sampler2D u_gbuf_etc;
layout(set = 0, binding = 3) uniform sampler2D u_radiance_half;
layout(set = 0, binding = 4, rgba16f) writeonly uniform image2D u_ssr_raw;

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
    float metalness = getc.r;
    float roughness = clamp(1.0 - getc.g, 0.04, 0.995);
    uint flags = uint(getc.a * 255.0 + 0.1);
    uint mat_id = flags & 3u;
    if (roughness > pc.params0.x) {
        imageStore(u_ssr_raw, hp, vec4(0.0));
        return;
    }
    if (mat_id == 2u && metalness < 0.45 && pc.params0.w > 0.2) {
        imageStore(u_ssr_raw, hp, vec4(0.0));
        return;
    }

    vec3 view_pos = uv_to_view(uv, center_z);
    vec3 V = normalize(-view_pos);
    vec3 N = unpack_normal(textureLod(u_gbuf_nom, uv, 0.0).rg);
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
layout(set = 0, binding = 14, rgba16f) writeonly uniform image2D u_out;

layout(set = 0, binding = 15, std140) uniform CompUbo {
    vec4 dims;             // x: w, y: h, z: 1/w, w: 1/h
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
    vec4 cfg5;             // x: atmo_density, y: atmo_sun_halo, z: atmo_start_dist, w: relink_mode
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
    vec4 eye_cfg3;         // x: sky reflection, y: limbal/pupil layer contrast, z: highlight level
} ubo;

// The official XC2 toon gradient LUTs, uploaded once by the runtime: 4 tables (day / night / DLC day / DLC night) of
// 512 columns (lighting u) x 256 rows (toon id) RGBA8, each texel one uint with R in the low byte.
layout(set = 0, binding = 16, std430) readonly buffer ToonGradBuf {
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
        vec3 sky_out = scene.rgb;
        if (dbg == 0 && ubo.cfg11.w > 0.5 && ubo.cfg11.z > 0.001 && uv.x <= ubo.cfg0.w) {
            vec4 fvol = sample_froxel(uv, 260.0);
            float vol_str = ubo.cfg11.z;
            vec3 vol_raw = max(fvol.rgb * vol_str, vec3(0.0));
            vec3 vol_rgb = vol_raw / (vec3(1.0) + vol_raw * 1.4);
            float vol_trans = mix(1.0, fvol.a, clamp(vol_str * 0.15, 0.0, 0.28));
            sky_out = sky_out * vol_trans + vol_rgb;
        }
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
        imageStore(u_out, p, (dbg == 16) ? vec4(0.0, 0.0, 0.0, 1.0) : scene);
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
    bool is_relink = (ubo.cfg5.w > 0.5) && !is_clay;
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
    float metalness = getc.r;
    float roughness = clamp(1.0 - getc.g, 0.04, 0.995);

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

    float wet_mask = 0.0;
    if (!is_clay && mat_id != 2u && ubo.cfg3.z > 0.001) {
        wet_mask = clamp(ubo.cfg3.z, 0.0, 1.0) * smoothstep(0.15, 0.75, N_ws.y) * (1.0 - smoothstep(120.0, 400.0, center_z));
    }
    float eff_rough = mix(roughness, 0.08, wet_mask);
    if (is_relink && mat_id != 2u && metalness < 0.30) {
        eff_rough = max(eff_rough, clamp(ubo.cfg7.z, 0.04, 0.75));
    }
    vec3 albedo_wet = albedo_lin * mix(1.0, 0.72, wet_mask * (1.0 - metalness));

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

    // World Detail Item 2: <22 m Procedural Triplanar Micro-Normals (crisp close-up rock/wall relief)
    float micro_shade_mul = 1.0;
    if (!is_clay && have_world_pos && mat_id != 2u && mat_id != 3u && metalness < 0.45 && center_z < 22.0 && ubo.cfg10.z > 0.001) {
        float micro_fade = (1.0 - smoothstep(10.0, 22.0, center_z)) * smoothstep(0.25, 0.90, center_z)
                         * smoothstep(0.15, 0.42, roughness);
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
    float char_armor_spec = max(ubo.cfg9.y, 0.5);
    float char_cs_scale = (mat_id == 2u)
        ? mix(mix(ubo.cfg9.x, char_scale * 0.35, char_skin), max(ubo.cfg9.x, 0.85), char_metal)
        : 1.0;
    float char_ao_scale = (mat_id == 2u)
        ? mix(mix(is_relink ? char_scale * 0.40 : char_scale, char_scale * (is_relink ? 0.15 : 0.45), char_skin),
              max(char_scale, 0.85), char_metal)
        : 1.0;
    float char_sky_scale = (mat_id == 2u)
        ? mix(mix(char_scale, char_scale * 0.65, char_skin), max(char_scale, 0.85), char_metal)
        : 1.0;

    float raw_scene_luma = dot(max(scene.rgb, vec3(0.0)), luma_w);
    float raw_albedo_luma = max(dot(pow(max(gcol.rgb, vec3(0.0)), vec3(2.2)), luma_w), 0.04);
    float est_lit = clamp(raw_scene_luma / raw_albedo_luma, 0.0, 2.0);
    vec3 out_rgb = is_clay ? vec3(0.42 * clamp(est_lit, 0.15, 1.35)) : (scene.rgb * macro_col_mul * micro_shade_mul);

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

    // 1) Multi-bounce XeGTAO & Screen-Space Contact Shadows
    if (ubo.cfg1.y > 0.5 && ubo.cfg0.x > 0.001) {
        float eff_ao = mix(1.0, ao, clamp(ubo.cfg0.x * char_ao_scale, 0.0, 1.0));
        vec3 mb_ao = multi_bounce_ao(is_clay ? vec3(0.5) : gcol.rgb, eff_ao);
        if (is_relink && ubo.cfg6.x > 0.001) {
            vec3 tinted_ao = mix(mb_ao, mb_ao * cool_hue, clamp((1.0 - eff_ao) * ubo.cfg6.x, 0.0, 1.0));
            out_rgb *= tinted_ao;
        } else {
            out_rgb *= mb_ao;
        }
    }
    if (ubo.cfg1.z > 0.5 && ubo.cfg0.y > 0.001) {
        float eff_cs = mix(1.0, cs, clamp(ubo.cfg0.y * char_cs_scale, 0.0, 1.0));
        out_rgb *= eff_cs;
    }

    // 2) Skylighting directional sky tint, Relink Shadow Hue-Shift & Shadow Micro-Contrast
    if (ubo.cfg3.w > 0.5 && ubo.cfg4.x > 0.001) {
        float sky_str = ubo.cfg4.x;
        float sky_vis = clamp(N_ws.y * 0.5 + 0.5, 0.0, 1.0) * ao;
        float sky_mod = mix(1.0 - 0.30 * sky_str * char_sky_scale, 1.0 + 0.16 * sky_str * char_sky_scale, sky_vis);
        vec3 cool_zen = normalize(zen) * 1.35;
        vec3 shadow_tint = mix(vec3(1.0), cool_zen, clamp((1.0 - sky_vis) * 0.18 * sky_str * char_sky_scale, 0.0, 0.45));
        out_rgb = out_rgb * sky_mod * shadow_tint;
    }
    if (is_relink && (ubo.cfg6.y > 0.001 || abs(ubo.cfg6.z - 1.0) > 0.005)) {
        float est_cs = est_lit * mix(1.0, cs, 0.5);
        float lit_cs = have_sm ? mix(est_cs, mix(sun_vis * mix(1.0, cs, 0.5), est_cs, 0.20), sun_w) : est_cs;
        float shadow_w = (1.0 - smoothstep(0.18, 0.78, lit_cs)) * ((mat_id == 2u) ? 0.65 : 1.0);
        out_rgb *= mix(vec3(1.0), cool_hue, clamp(shadow_w * ubo.cfg6.y * 0.45, 0.0, 0.50));
        float sh_luma = dot(max(out_rgb, vec3(0.0)), luma_w);
        out_rgb = max(mix(vec3(sh_luma), out_rgb, mix(1.0, ubo.cfg6.z, shadow_w)), vec3(0.0));
    }
    if (wet_mask > 0.001) {
        out_rgb *= mix(1.0, 0.76, wet_mask * (1.0 - metalness));
    }
    if (ubo.cfg3.w > 0.5 && ubo.cfg4.y > 0.001) {
        float char_sc_w = (mat_id == 2u) ? mix(char_scale * 0.25 * (1.0 - 0.6 * char_skin), 0.70, char_metal) : 1.0;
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
        float gi_char = (mat_id == 2u) ? mix(is_relink ? 0.0 : 0.20, 1.0, char_scale) : 1.0;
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
    vec3 ibl_refl = (ubo.cfg3.x > 0.5) ? (sky_ibl_col * spec_occ * ubo.cfg3.y * night_ibl) : vec3(0.0);

    float ssr_a = (ubo.cfg2.z > 0.5) ? clamp(ssr_sample.a * ubo.cfg2.w * refl_dist * smooth_f, 0.0, 1.0) : 0.0;
    vec3 final_refl = (ubo.cfg3.x > 0.5)
        ? mix(ibl_refl, max(ssr_sample.rgb, vec3(0.0)), ssr_a)
        : (max(ssr_sample.rgb, vec3(0.0)) * ssr_a);
    float nonmetal_refl = is_relink ? 0.0 : (char_scale * 0.18 * (1.0 - 0.75 * char_skin));
    float refl_char = (mat_id == 2u)
        ? mix(nonmetal_refl, clamp(0.90 * char_armor_spec, 0.0, 1.5), smoothstep(0.30, 0.60, metalness))
        : 1.0;
    float metal_gain = (is_relink && metalness > 0.45) ? ubo.cfg7.w : 1.0;
    vec3 refl_w = clamp(F * refl_char * metal_gain, vec3(0.0), vec3(0.95));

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

    // 4.2) Top-8 Engine Dynamic Point-Light Local PBR Shading (GGX Specular + Soft Wrap Diffuse)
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
                : 1.0;
            float pt_diff_char = (mat_id == 2u)
                ? mix(mix(0.35, 0.75, char_scale), 0.85, char_metal) * mix(1.0, 0.85, char_skin)
                : 1.0;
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

                float wrap_nl = clamp((raw_nl + 0.35) / 1.35, 0.0, 1.0);
                vec3 diff_fill = albedo_wet * (1.0 - metalness * 0.85) * wrap_nl * 0.045 * pt_diff_char;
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
                pt_accum += lcol * att * (spec * NdotL * pt_spec_char * metal_pt_boost + diff_fill) * mix(0.35, 1.0, ao);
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
        out_rgb += moon_col * (moon_diff + moon_spec_c) * moon_vis * night_w * moon_yield * ubo.cfg9.w;
    }

    // 4.5) Relink Stylized Material Passes: World-Coupled Character Lighting, Terminator SSS, Depth Rim, Foliage SSS
    if (is_relink) {
        float NdotL = dot(N_ws, sun_dir_ws);
        if (mat_id == 2u) {
            float pt_key_w = clamp(best_pt_score * 3.5, 0.0, 1.0) * (1.0 - smoothstep(0.05, 0.30, sun_w));
            vec3 day_key_col = mix(vec3(1.0), clamp(sun_tint, vec3(0.75), vec3(1.35)), 0.75);
            vec3 moon_key_dir = (ubo.cfg9.w > 0.001 && ubo.engine_sun_dir.y > 0.08) ? eng_sun_d : vec3(0.0, 1.0, 0.0);
            vec3 moon_key_col = max(ubo.engine_sun_col.rgb, vec3(0.28, 0.44, 0.72));
            vec3 night_key_dir = normalize(mix(moon_key_dir, best_pt_dir_ws, pt_key_w));
            vec3 night_key_col = mix(moon_key_col, best_pt_col, pt_key_w);

            float day_blend = smoothstep(0.08, 0.30, sun_w);
            vec3 char_key_dir_ws = normalize(mix(night_key_dir, eng_sun_d, day_blend));
            vec3 char_key_col = mix(night_key_col, day_key_col, day_blend);
            float char_key_warmth = mix(pt_key_w, sun_w, day_blend);
            float day_vis = have_sm ? (sun_vis * mix(1.0, cs, 0.35)) : mix(1.0, cs, 0.35);
            float night_vis = mix(mix(0.55, 1.0, cs), mix(0.25, 1.0, cs), pt_key_w);
            float char_key_vis = mix(night_vis, day_vis, day_blend);

            float couple = clamp(ubo.cfg10.x, 0.0, 1.5);
            float skin_gentle = mix(1.0, 0.42, char_skin);

            // 4.5a) World-Coupled Shadow & Night Grounding + Directional Key/Fill Ramp
            if (couple > 0.001 && have_engine_lights) {
                float night_f = 1.0 - smoothstep(0.05, 0.35, sun_w);
                float night_ground = night_f * (1.0 - smoothstep(0.05, 0.55, pt_key_w));
                float ng_dark = mix(1.0, mix(0.56, 0.72, char_skin), clamp(night_ground * couple, 0.0, 1.0));
                vec3 ng_tint = mix(vec3(1.0), mix(cool_hue, vec3(0.76, 0.86, 1.08), 0.5), clamp(night_ground * couple * 0.45, 0.0, 0.50));
                out_rgb *= ng_dark * ng_tint;

                if (sun_w > 0.05 && have_sm) {
                    float in_shadow = (1.0 - sun_vis) * sun_w;
                    float sh_dark = mix(1.0, mix(0.68, 0.84, char_skin), clamp(in_shadow * couple, 0.0, 1.0));
                    vec3 sh_tint = mix(vec3(1.0), cool_hue, clamp(in_shadow * couple * 0.38 * skin_gentle, 0.0, 0.40));
                    out_rgb *= sh_dark * sh_tint;
                }

                float key_nl = dot(N_ws, char_key_dir_ws);
                float lit_side = smoothstep(-0.18, 0.42, key_nl) * char_key_vis;
                float back_side = 1.0 - lit_side;
                // The analytic back/lit ramp yields to the official gradient below when that is enabled.
                if (ubo.toon_cfg.x < 0.5) {
                    out_rgb *= mix(1.0, 0.78, clamp(back_side * 0.65 * couple * skin_gentle, 0.0, 0.45));
                    out_rgb *= mix(vec3(1.0), cool_hue, clamp(back_side * 0.25 * couple * skin_gentle, 0.0, 0.30));
                    out_rgb *= mix(vec3(1.0), mix(vec3(1.0), char_key_col, 0.35) * 1.12, clamp(lit_side * 0.55 * couple * skin_gentle, 0.0, 0.65));
                }
            }

            // 4.5a-2) Official XC2 toon gradient: row = toon id from the Etc G-Buffer, u = the engine's lighting term
            // mapped to 0..1 (day/night tables pick by sun weight). This is the game's own ramp multiply, so the
            // character's terminator comes from Monolith's table instead of the analytic back/lit curve. Mode 2 already
            // applied the ramp to albedo_lin (4.5a-2b), so this finished-rgb multiply runs in mode 1 only.
            if (ubo.toon_cfg.x > 0.5 && ubo.toon_cfg.x < 1.5) {
                uint trow = uint(clamp(floor(getc.b * 255.0 + 0.5), 0.0, 255.0));
                float tu = clamp(dot(N_ws, char_key_dir_ws) * 0.5 + 0.5, 0.0, 1.0);
                float tg_day = toon_grad_day_w(day_blend);
                vec3 grad_lin = pow(max(toon_grad_color(trow, tu, tg_day, ubo.toon_cfg.z > 0.5), vec3(0.0)), vec3(2.2));
                out_rgb *= mix(vec3(1.0), grad_lin, clamp(ubo.toon_cfg.y, 0.0, 1.0));
            }

            // 4.5b) Light-Color-Gated Terminator SSS
            if (metalness < 0.45 && ubo.cfg6.w > 0.001) {
                float sss_nl = dot(N_ws, char_key_dir_ws);
                float key_nl = mix(sss_nl, dot(N_vs, normalize(vec3(0.35, 0.45, 0.82))), 0.25);
                float geom_band = exp(-pow((key_nl - 0.06) / 0.24, 2.0));
                float lit_band = smoothstep(0.08, 0.45, est_lit) * (1.0 - smoothstep(0.55, 1.15, est_lit));
                float band = clamp(geom_band * 0.70 + lit_band * 0.55, 0.0, 1.2);
                vec3 warm_tint = albedo_lin * vec3(1.0, 0.35, 0.15);
                float sss_gate = have_engine_lights ? (clamp(char_key_warmth, 0.0, 1.0) * mix(0.25, 1.0, char_key_vis)) : 1.0;
                out_rgb += warm_tint * band * ubo.cfg6.w * 0.32 * sss_gate;
            }

            // 4.5c) Directional Light-Driven Depth Rim Light
            if (ubo.cfg7.x > 0.001) {
                vec2 rim_dir = normalize(vec2(N_vs.x, -N_vs.y) + vec2(1e-4, 0.0));
                float res_scale = max(ubo.dims.y / 720.0, 1.0);
                float offset_px = clamp(ubo.cfg7.y * res_scale * (4.0 / max(center_z, 1.5)), 1.0, ubo.cfg7.y * res_scale * 1.5);
                vec2 rim_uv = clamp(uv + rim_dir * ubo.dims.zw * offset_px, vec2(0.0), vec2(1.0));
                float sample_z = textureLod(u_lin_depth, rim_uv, 0.0).r;
                float sil = smoothstep(0.06, 0.30, (sample_z - center_z) / max(center_z, 0.5));
                float rim_mask = pow(1.0 - NdotV, 3.0) * 0.40 + sil * pow(1.0 - NdotV, 1.3) * 1.15;
                float key_align = smoothstep(-0.25, 0.55, dot(N_ws, char_key_dir_ws));
                float dir_gate = mix(1.0, mix(0.18, 1.0, key_align) * mix(0.22, 1.0, char_key_vis), clamp(couple, 0.0, 1.0));
                vec3 sky_rim = mix(hor, zen, 0.25) * 0.70;
                vec3 rim_col = mix(sky_rim * mix(vec3(0.75, 0.88, 1.15), char_key_col, max(sun_w, pt_key_w)),
                                   char_key_col * 0.85 + sky_rim * 0.35,
                                   clamp(max(sun_w, pt_key_w) * 0.75, 0.0, 1.0));
                float night_rim_scale = mix(0.42, 1.0, max(sun_w, pt_key_w));
                out_rgb += rim_col * clamp(rim_mask, 0.0, 1.4) * dir_gate * night_rim_scale * ubo.cfg7.x * 0.60;
            }
        }
    }

    // 4.5d & 4.5e) Character Next-Gen Eye & Hair Shading (active whenever PBR is enabled)
    if (!is_clay && mat_id == 2u) {
        uint toon_row = uint(getc.b * 256.0);
        float pt_w_char = clamp(best_pt_score * 3.5, 0.0, 1.0) * (1.0 - smoothstep(0.05, 0.30, sun_w));
        float day_b = smoothstep(0.08, 0.30, sun_w);
        vec3 d_key_col = mix(vec3(1.0), clamp(sun_tint, vec3(0.75), vec3(1.35)), 0.75);
        vec3 n_key_dir = normalize(mix((ubo.cfg9.w > 0.001 && ubo.engine_sun_dir.y > 0.08) ? eng_sun_d : vec3(0.15, 0.85, 0.50), best_pt_dir_ws, pt_w_char));
        vec3 n_key_col = mix(max(ubo.engine_sun_col.rgb, vec3(0.35, 0.50, 0.78)), best_pt_col, pt_w_char);
        vec3 k_dir = normalize(mix(n_key_dir, eng_sun_d, day_b));
        vec3 k_col = mix(n_key_col, d_key_col, day_b);
        float d_vis = have_sm ? (sun_vis * mix(1.0, cs, 0.35)) : mix(1.0, cs, 0.35);
        float n_vis = mix(mix(0.55, 1.0, cs), mix(0.30, 1.0, cs), pt_w_char);
        float k_vis = mix(n_vis, d_vis, day_b);
        float eye_light_floor = max(max(sun_w, pt_w_char), 0.25);

        // 4.5d) Multi-Layer Translucent Eye (Cornea IBL + Dual Catchlight + Iris Caustic). cfg8.x is the strength
        // (0 = off); this is our analytic stand-in for XC3's layered eye stack (eye5 / eye2_subs2 / add_eye2 / eye_hi6).
        float eye_str = clamp(ubo.cfg8.x, 0.0, 1.5);
        if (toon_row == 1u && metalness < 0.15 && center_z < 8.0 && raw_albedo_luma > 0.015 && eye_str > 0.001) {
            float iris_sat = max(max(gcol.r, gcol.g), gcol.b) - min(min(gcol.r, gcol.g), gcol.b);
            float iris_mask = smoothstep(0.10, 0.28, iris_sat);
            float gcol_min = min(gcol.r, min(gcol.g, gcol.b));
            float sclera_w = smoothstep(0.60, 0.88, gcol_min) * (1.0 - iris_mask);

            vec3 eye_kcol = min(k_col, vec3(1.15));
            vec3 eye_zen = min(zen, vec3(0.85));

            vec3 H_eye = normalize(k_dir + (-V_ray_ws));
            float catch1 = pow(max(dot(N_ws, H_eye), 0.0), 128.0) * 0.48 * mix(0.45, 1.0, k_vis) * eye_light_floor;
            vec3 sky_dir2 = normalize(vec3(-k_dir.x * 0.5, 0.88, -k_dir.z * 0.5));
            vec3 H_eye2 = normalize(sky_dir2 + (-V_ray_ws));
            float catch2 = pow(max(dot(N_ws, H_eye2), 0.0), 48.0) * 0.18 * eye_light_floor;
            float wet_sheen = pow(NdotV, 16.0) * 0.08 * eye_light_floor;
            vec3 catch_col = (eye_kcol * catch1 + mix(eye_zen, vec3(1.0), 0.55) * (catch2 + wet_sheen))
                           * mix(1.0, 0.25, sclera_w);

            float caustic_w = pow(clamp(dot(-N_ws, k_dir) * 0.5 + 0.5, 0.0, 1.0), 2.2)
                            * smoothstep(0.05, 0.45, NdotV);
            vec3 iris_caustic = albedo_lin * eye_kcol * caustic_w * iris_mask * 0.85 * eye_light_floor;

            // XC3 layer stand-ins (Nia first): eye5 (PBR iris) -> cornea reflection + SSR env, eye2_subs2 (sclera)
            // -> shaded warmth, add_eye2 -> iris refraction glow, eye_hi6 -> the catchlight above.
            // 1) Cornea environment. Screen-space SSR cannot serve an eyeball (convex + camera-facing means the
            //    reflection vector points behind the viewer, so the pass rejects R.z > 0.85 and the buffer is zero
            //    on the whole visible eyeball). Build the reflection from the local scene instead, the way XC3's
            //    eye2_subs2/eye5 layers read as an environment rather than a skybox:
            //      environment colour = engine ambient + local SSGI, scaled by how much sky/light this point sees;
            //      sky reflection     = sky probe along R_eye, gated by the same visibility;
            //    each layer is luma-normalised against the eye albedo, so it can never clip to white -- the white
            //    highlight stays on the small catchlights below.
            vec3 R_eye = reflect(-V_ray_ws, N_ws);
            float eye_up = clamp(R_eye.y, -1.0, 1.0);
            vec3 env_eye_sky = (eye_up >= 0.0)
                ? mix(hor, zen, smoothstep(0.0, 0.55, eye_up))
                : mix(hor, gnd, smoothstep(0.0, 0.65, -eye_up));
            float eye_sky_vis = clamp(N_ws.y * 0.5 + 0.5, 0.0, 1.0) * clamp(ao, 0.0, 1.0);
            if (have_sm) eye_sky_vis *= mix(0.35, 1.0, sun_vis);
            vec3 amb_eye = have_engine_lights ? max(ubo.engine_amb_col.rgb, vec3(0.0)) : gnd * 0.5;
            vec3 env_local_eye = amb_eye * (0.55 + 0.45 * eye_sky_vis) * mix(0.60, 1.0, day_b)
                               + max(gi_sample.rgb, vec3(0.0)) * 0.35;
            // Detail gate: the eye texture already carries the pupil and iris layers, so the reflection must not
            // lift them. Keep dark pupil pixels dark, and keep the sclera mostly clean -- a white sclera reads as an
            // eye, a grey flat wash reads as a dead one.
            float eye_alb_l = max(dot(albedo_lin, luma_w), 0.0);
            float env_gate = smoothstep(0.015, 0.10, eye_alb_l) * mix(0.40, 1.0, iris_mask);
            float eye_luma_alb = max(eye_alb_l, 0.02);
            float env_local_l = max(dot(env_local_eye, luma_w), 1e-4);
            env_local_eye *= min(1.0, (eye_luma_alb * 0.22) / env_local_l) * env_gate;
            float env_sky_l = max(dot(env_eye_sky, luma_w), 1e-4);
            vec3 env_sky_eye = env_eye_sky * (min(1.0, (eye_luma_alb * 0.40) / env_sky_l) * eye_sky_vis) * env_gate;
            float eye_f5 = 0.08 + 0.92 * pow(1.0 - clamp(NdotV, 0.0, 1.0), 5.0);

            // 2) Iris refraction: the iris sits under the cornea, so it drifts against the view when seen from the
            //    side. Sampling the albedo G-buffer along that offset gives an edge estimate for a limbal ring and
            //    a slight refracted tint on the iris.
            vec2 eye_off = N_vs.xy * (1.0 - clamp(NdotV, 0.0, 1.0)) * 2.5;
            vec2 eye_uv_r = clamp(uv + eye_off * ubo.dims.zw, vec2(0.0), vec2(1.0));
            vec3 iris_shift = pow(max(textureLod(u_gbuf_col, eye_uv_r, 0.0).rgb, vec3(0.0)), vec3(2.2));
            vec3 iris_edge = abs(albedo_lin - iris_shift);
            float ring_w = clamp(dot(iris_edge, luma_w) * 6.0, 0.0, 1.0) * iris_mask;
            float lid_w = smoothstep(0.15, 0.75, N_ws.y) * (1.0 - sclera_w);

            // 3) Sclera warmth in the shade (the SSS stand-in).
            vec3 sclera_warm = vec3(0.30, 0.14, 0.08) * sclera_w * (1.0 - day_b);

            vec3 eye_layer = env_local_eye * clamp(ubo.eye_cfg2.x, 0.0, 2.0)
                           + env_sky_eye * eye_f5 * clamp(ubo.eye_cfg3.x, 0.0, 2.0)
                           + sclera_warm * clamp(ubo.eye_cfg2.z, 0.0, 2.0)
                           + iris_shift * iris_mask * 0.10 * clamp(ubo.eye_cfg2.y, 0.0, 2.0);

            float dist_fade = 1.0 - smoothstep(4.5, 8.0, center_z);
            // Stacked-iris contrast: the eye texture carries the pupil/iris art, this only deepens the layers.
            const float eye_layer_w = clamp(ubo.eye_cfg3.y, 0.0, 2.0);
            float eye_alb_l2 = max(dot(albedo_lin, luma_w), 0.0);
            float pupil_w = 1.0 - smoothstep(0.015, 0.075, eye_alb_l2);   // dark eye pixels: pupil and limbal core
            catch_col *= clamp(ubo.eye_cfg3.z, 0.0, 2.0);
            vec3 eye_add = max(catch_col + iris_caustic + eye_layer, vec3(0.0)) * dist_fade;
            out_rgb *= mix(1.0, 0.62, clamp(ring_w * ubo.eye_cfg2.y * eye_layer_w, 0.0, 1.0));
            out_rgb *= mix(1.0, 0.52, clamp(pupil_w * eye_layer_w, 0.0, 1.0));
            out_rgb *= mix(1.0, 0.86, clamp(lid_w * ubo.eye_cfg2.z, 0.0, 1.0));
            // Shoulder curve: 0..knee is 100% untouched (full normal-angle upgrade), >knee smoothly caps below bloom
            float knee = mix(0.18, 0.35, max(day_b, smoothstep(0.08, 0.35, raw_scene_luma)));
            float head = mix(0.16, 0.30, max(day_b, smoothstep(0.08, 0.35, raw_scene_luma)));
            vec3 over = max(eye_add - vec3(knee), vec3(0.0));
            eye_add = min(eye_add, vec3(knee)) + over / (vec3(1.0) + over / max(head, 0.05));
            out_rgb += eye_add * eye_str;
        }

        // 4.5e) Anisotropic Hair Specular ("Angel Ring": Mythra=123, Pyra=4)
        if ((toon_row == 123u || toon_row == 4u) && metalness < 0.15 && center_z < 18.0) {
            vec3 T_raw = vec3(0.0, 1.0, 0.0) - N_ws * N_ws.y;
            vec3 T_hair = (dot(T_raw, T_raw) > 1e-4)
                ? normalize(T_raw)
                : normalize(vec3(1.0, 0.0, 0.0) - N_ws * N_ws.x);
            vec3 H_hair = normalize(k_dir + (-V_ray_ws));
            vec3 T1 = normalize(T_hair + N_ws * 0.12);
            vec3 T2 = normalize(T_hair - N_ws * 0.18);
            float sinTH1 = sqrt(max(1.0 - pow(dot(T1, H_hair), 2.0), 0.0));
            float sinTH2 = sqrt(max(1.0 - pow(dot(T2, H_hair), 2.0), 0.0));
            float nl_gate = smoothstep(-0.10, 0.45, dot(N_ws, k_dir));
            float spec1 = pow(sinTH1, 48.0) * nl_gate;
            float spec2 = pow(sinTH2, 16.0) * smoothstep(-0.15, 0.40, dot(N_ws, k_dir));
            float h_fade = 1.0 - smoothstep(10.0, 18.0, center_z);
            float hair_light_w = max(sun_w, pt_w_char * 0.85);
            float hair_night_moon = (1.0 - smoothstep(0.05, 0.30, sun_w)) * 0.14 * max(ubo.cfg9.w, 0.25);
            float hair_energy = max(hair_light_w, hair_night_moon);
            vec3 spec1_col = mix(albedo_lin * 1.15, vec3(1.0), 0.32) * mix(vec3(1.0), k_col, 0.55);
            vec3 hair_spec = (spec1_col * spec1 * 0.13 + albedo_lin * k_col * spec2 * 0.14)
                            * mix(0.25, 1.0, k_vis) * mix(0.25, 1.0, ao) * hair_energy * h_fade;
            out_rgb += hair_spec;
        }
    }

    // 4.6) World Detail Item 5b: Core Crystal / Ether Crystal Fresnel Micro-Refraction
    if (!is_clay && ubo.cfg11.y > 0.001 && center_z < 35.0 && (mat_id == 1u || mat_id == 2u)) {
        uint toon_row_c = uint(getc.b * 256.0);
        float c_max = max(gcol.r, max(gcol.g, gcol.b));
        float c_min = min(gcol.r, min(gcol.g, gcol.b));
        float c_sat = (c_max - c_min) / max(c_max, 1e-4);
        bool is_char_crystal = (mat_id == 2u) && char_skin < 0.15
                            && toon_row_c != 1u && toon_row_c != 123u && toon_row_c != 4u
                            && roughness < 0.45 && metalness < 0.35
                            && c_sat > 0.28 && raw_scene_luma > 0.18 && est_lit > 1.15;
        bool is_world_crystal = (mat_id == 1u) && roughness < 0.38 && metalness < 0.35
                             && c_sat > 0.35 && raw_scene_luma > 0.45 && est_lit > 1.65;
        if (is_char_crystal || is_world_crystal) {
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

    // 5) Atmospheric Scattering & Aerial Perspective
    vec3 atmo_vis = vec3(0.0);
    if ((ubo.cfg4.z > 0.5 && (ubo.cfg4.w > 0.001 || ubo.cfg5.y > 0.001) && center_z < 1800.0) || dbg == 12) {
        float start_z = max(ubo.cfg5.z, 10.0);
        float near_mask = smoothstep(start_z, start_z + 45.0, center_z);
        float dist_after = max(center_z - start_z, 0.0);
        float h_rel = max(V_ray_ws.y * center_z, 0.0);
        float hf_str = clamp(ubo.cfg11.x, 0.0, 2.0);
        float valley_boost = 1.0;
        float hf_extra = 0.0;
        if (hf_str > 0.001 && have_world_pos) {
            float dy = world_pos.y - ubo.inv_v_trans.y;
            valley_boost = mix(1.0, clamp(exp(-dy * 0.016), 0.35, 2.35), clamp(hf_str * 0.65, 0.0, 1.0));
            float hf_dist = 1.0 - exp(-max(center_z - 18.0, 0.0) * max(ubo.cfg5.x, 0.05) * 0.00085);
            float hf_near = smoothstep(18.0, 65.0, center_z);
            float hf_low = clamp(exp(-max(dy + 8.0, 0.0) * 0.022), 0.0, 1.0);
            hf_extra = hf_dist * hf_low * hf_near * hf_str * 0.28;
        }
        float fog_t = (1.0 - exp(-dist_after * max(ubo.cfg5.x, 0.05) * 0.00045 * valley_boost))
                    * exp(-h_rel * 0.0030) * near_mask;
        float cos_t = dot(V_ray_ws, sun_dir_ws);
        float g = 0.86;
        float mie = (1.0 - g * g) / (12.56637 * pow(max(1.0 + g * g - 2.0 * g * cos_t, 0.02), 1.5));

        vec3 base_sky = mix(zen, hor, 0.28);
        float sky_luma = dot(base_sky, vec3(0.2126, 0.7152, 0.0722));
        vec3 rich_sky = max(mix(vec3(sky_luma), base_sky, 1.35), vec3(0.0));
        rich_sky = rich_sky / (1.0 + max(sky_luma, 0.0) * 0.45);
        vec3 atmo_col = min(rich_sky * 0.16, vec3(0.18));
        atmo_col = mix(atmo_col, min(hor * 0.28, vec3(0.26)), clamp(hf_str * 0.45, 0.0, 0.75));

        float max_blend_a = mix(0.22, 0.42, clamp(hf_str * 0.5, 0.0, 1.0));
        float blend_a = clamp(fog_t * ubo.cfg4.w + hf_extra, 0.0, max_blend_a);
        float halo_mask = smoothstep(start_z * 0.55, start_z + 75.0, center_z) * exp(-h_rel * 0.0025);
        float fwd_gate = pow(max(cos_t, 0.0), 4.0);
        vec3 sun_col = clamp(max(hor, vec3(0.55)) * sun_tint, vec3(0.0), vec3(1.6));
        float g2 = 0.70;
        float mie_wide = (1.0 - g2 * g2) / (12.56637 * pow(max(1.0 + g2 * g2 - 2.0 * g2 * cos_t, 0.04), 1.5));
        float wide_gate = pow(max(cos_t, 0.0), 2.0);
        vec3 halo_add = sun_col * (min(mie * 1.4, 2.0) * fwd_gate * 0.04 + min(mie_wide * 0.85, 1.2) * wide_gate * hf_str * 0.065)
                      * halo_mask * ubo.cfg5.y;
        halo_add = min(halo_add, vec3(0.45));
        if (have_engine_lights) {
            halo_add *= mix(0.15, 1.0, sun_w);
        }
        atmo_vis = atmo_col * blend_a + halo_add;
        if (ubo.cfg4.z > 0.5 && (ubo.cfg4.w > 0.001 || ubo.cfg5.y > 0.001)) {
            out_rgb = mix(out_rgb, atmo_col, blend_a) + halo_add;
        }
    }

    if (dbg == 12) {
        imageStore(u_out, p, vec4(hdr_debug_map(atmo_vis), 1.0));
        return;
    }

    if (ubo.cfg11.w > 0.5 && ubo.cfg11.z > 0.001) {
        vec4 fvol = sample_froxel(uv, center_z);
        float vol_str = ubo.cfg11.z * smoothstep(0.35, 1.5, center_z);
        vec3 vol_raw = max(fvol.rgb * vol_str, vec3(0.0));
        vec3 vol_rgb = vol_raw / (vec3(1.0) + vol_raw * 1.4);
        float vol_trans = mix(1.0, fvol.a, clamp(vol_str * 0.15, 0.0, 0.28));
        out_rgb = out_rgb * vol_trans + vol_rgb;
    }

    if (is_relink && ubo.cfg8.y > 0.0001) {
        float out_luma = dot(max(out_rgb, vec3(0.0)), luma_w);
        out_rgb = max(out_rgb, vec3(0.0)) + vec3(ubo.cfg8.y) * vec3(0.92, 0.95, 1.08) * (1.0 - smoothstep(0.0, 0.04, out_luma));
    }

    imageStore(u_out, p, vec4(max(out_rgb, vec3(0.0)), scene.a));
}
"""

SHADOW_FILTER_COMP = r"""#version 450
layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform sampler2D u_shadow_mask_raw;
layout(set = 0, binding = 1) uniform sampler2D u_lin_depth;
layout(set = 0, binding = 2) uniform sampler2D u_gbuf_nom;
layout(set = 0, binding = 3, rgba8) writeonly uniform image2D u_shadow_mask_out;

layout(push_constant) uniform Push {
    vec4 dims;    // x: w, y: h, z: 1/w, w: 1/h
    vec4 params;  // x: radius_px, y: depth_sigma, z: normal_power, w: dist_adapt
} pc;

vec3 unpack_normal(vec2 g) {
    float nx = g.x * 2.0 - 1.0;
    float ny = g.y * 2.0 - 1.0;
    float nz = sqrt(max(1.0 - nx * nx - ny * ny, 0.0));
    return normalize(vec3(nx, ny, nz));
}

void main() {
    ivec2 p = ivec2(gl_GlobalInvocationID.xy);
    if (p.x >= int(pc.dims.x) || p.y >= int(pc.dims.y)) return;

    vec4 sm_c = texelFetch(u_shadow_mask_raw, p, 0);
    float z_c = texelFetch(u_lin_depth, p, 0).r;
    if (z_c <= 0.01 || z_c > 2000.0 || pc.params.x <= 0.05) {
        imageStore(u_shadow_mask_out, p, sm_c);
        return;
    }

    vec2 uv = (vec2(p) + 0.5) * pc.dims.zw;
    vec3 N_c = unpack_normal(texelFetch(u_gbuf_nom, p, 0).rg);
    float r_eff = pc.params.x * clamp(0.75 + pc.params.w * z_c * 0.025, 0.75, 2.0);
    float rot = fract(52.9829189 * fract(dot(vec2(p), vec2(0.06711056, 0.00583715)))) * 6.2831853;

    const float kGoldenAngle = 2.39996323;
    float w_sum = 1.25;
    vec3 sum_rgb = sm_c.rgb * 1.25;

    for (int i = 0; i < 12; ++i) {
        float r_norm = sqrt((float(i) + 0.5) / 12.0);
        float ang = float(i) * kGoldenAngle + rot;
        vec2 off_px = vec2(cos(ang), sin(ang)) * (r_norm * r_eff);
        vec2 suv = clamp(uv + off_px * pc.dims.zw, vec2(0.0), vec2(1.0));

        float sz = textureLod(u_lin_depth, suv, 0.0).r;
        vec3 N_s = unpack_normal(textureLod(u_gbuf_nom, suv, 0.0).rg);
        vec3 sm_s = textureLod(u_shadow_mask_raw, suv, 0.0).rgb;

        float w_sp = exp(-r_norm * r_norm * 1.6);
        float rel_dz = abs(sz - z_c) / max(z_c * pc.params.y, 0.025);
        float w_z = exp(-rel_dz * rel_dz);
        float w_n = pow(max(dot(N_c, N_s), 0.0), pc.params.z);
        float w = w_sp * w_z * w_n;

        sum_rgb += sm_s * w;
        w_sum += w;
    }

    imageStore(u_shadow_mask_out, p, vec4(sum_rgb / max(w_sum, 1e-5), sm_c.a));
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
