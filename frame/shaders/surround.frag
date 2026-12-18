#version 450
// Full immersion: one face of the box drawn around you while Room View is on. It hides the room
// except through your peek zones, and shows a "look" (a sky, space, a grid world…) everywhere
// else.
//
// The texture is side-by-side stereo: the left half is the left eye's, the right half the right
// eye's. A pixel is a point P on the face; if the line from that eye to P passes through a zone
// (in front of the face), the pixel is see-through, so the zone shows the real room, exactly
// lined up for each eye. The zone's inner edge fades over `feather` metres.
// Two modes (ctr.w): 0 draws the face's look into its stored "base" image (once, the costly
// part); 1 draws what's shown: the base, with the holes cut for each eye (often, cheap).
// Photo looks (PHOTO and up) read a 360° photo, equirectangular, from `pano`.
layout(set = 0, binding = 0) uniform sampler2D base;
layout(set = 0, binding = 1) uniform sampler2D pano;
layout(push_constant) uniform Push {
    vec4 fc;   // the face's centre; w: number of zones (0..4)
    vec4 fx;   // from the centre to the face's right edge; w: feather (metres)
    vec4 fy;   // from the centre to the face's top edge; w: the look (see LOOKS in immersion.rs)
    vec4 eye0; // left eye; w: the look's turn (fraction of a full turn, to the right)
    vec4 eye1; // right eye
    vec4 ctr;  // the box's centre (the look is seen from here); w: mode
    float z[36]; // per zone: centre, half width vector, half height vector (9 floats)
} pc;
layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;

const float PI = 3.14159265;
// keep in step with immersion.rs LOOKS
const int NIGHT = 0, DAY = 1, SUNSET = 2, AURORA = 3, SPACE = 4, SYNTHWAVE = 5, OCEAN = 6,
          STUDIO = 7, VOID = 8, PHOTO = 9;

float hash(vec3 p) {
    p = fract(p * 0.3183099 + vec3(0.71, 0.113, 0.419));
    p *= 17.0;
    return fract(p.x * p.y * p.z * (p.x + p.y + p.z));
}

float vnoise(vec3 p) {
    vec3 i = floor(p);
    vec3 f = fract(p);
    f = f * f * (3.0 - 2.0 * f);
    return mix(
        mix(mix(hash(i), hash(i + vec3(1, 0, 0)), f.x),
            mix(hash(i + vec3(0, 1, 0)), hash(i + vec3(1, 1, 0)), f.x), f.y),
        mix(mix(hash(i + vec3(0, 0, 1)), hash(i + vec3(1, 0, 1)), f.x),
            mix(hash(i + vec3(0, 1, 1)), hash(i + vec3(1, 1, 1)), f.x), f.y),
        f.z);
}

float fbm(vec3 p) {
    float s = 0.0, a = 0.5;
    for (int i = 0; i < 5; i++) {
        s += a * vnoise(p);
        p = p * 2.03 + vec3(17.1, 3.7, 9.2);
        a *= 0.5;
    }
    return s;
}

vec3 stars(vec3 d, float density) {
    vec3 cell = floor(d * 260.0);
    float s = hash(cell);
    float tint = hash(cell + 3.0);
    vec3 c = mix(vec3(1.0, 0.85, 0.7), vec3(0.75, 0.85, 1.0), tint);
    return c * step(1.0 - density, s) * (0.3 + 0.7 * hash(cell + 7.0));
}

// where a downward ray meets a floor `height` metres below you (x, z)
vec2 floor_at(vec3 d, float height) {
    return d.xz / max(-d.y, 1e-3) * height;
}

vec3 clouds(vec3 d, vec3 sky_c, vec3 cloud_c) {
    if (d.y <= 0.0) return sky_c;
    vec2 p = d.xz / (d.y + 0.08);
    float c = smoothstep(0.48, 0.78, fbm(vec3(p * 0.9, 1.3)));
    return mix(sky_c, cloud_c, c * smoothstep(0.0, 0.25, d.y) * 0.9);
}

vec3 look(vec3 d, int k) {
    float h = d.y;
    if (k == NIGHT) {
        vec3 top = vec3(0.015, 0.02, 0.06), hor = vec3(0.16, 0.10, 0.24);
        vec3 c;
        if (h >= 0.0) {
            c = mix(hor, top, pow(clamp(h, 0.0, 1.0), 0.45));
            c += stars(d, 0.004) * smoothstep(0.06, 0.35, h);
        } else {
            c = mix(hor * 0.55, vec3(0.035, 0.035, 0.05), pow(clamp(-h, 0.0, 1.0), 0.35));
        }
        return c + vec3(0.12, 0.06, 0.13) * exp(-abs(h) * 28.0);
    }
    if (k == DAY) {
        vec3 c;
        if (h >= 0.0) {
            c = mix(vec3(0.90, 0.93, 0.97), vec3(0.36, 0.56, 0.86), pow(h, 0.6));
            c = clouds(d, c, vec3(1.0));
        } else {
            vec2 f = floor_at(d, 1.6);
            float grass = fbm(vec3(f * 0.4, 0.0));
            vec3 g = mix(vec3(0.30, 0.45, 0.20), vec3(0.42, 0.56, 0.26), grass);
            c = mix(vec3(0.80, 0.85, 0.90), g, exp(-length(f) * 0.012));
        }
        return c;
    }
    if (k == SUNSET) {
        vec3 sun = normalize(vec3(0.0, 0.05, -1.0));
        float s = max(dot(d, sun), 0.0);
        vec3 c;
        if (h >= 0.0) {
            c = mix(vec3(1.0, 0.50, 0.24), vec3(0.10, 0.10, 0.30), pow(h, 0.5));
            c = mix(c, vec3(0.55, 0.25, 0.45), smoothstep(0.1, 0.6, h) * 0.4);
            c = clouds(d, c, mix(vec3(0.95, 0.45, 0.35), vec3(0.25, 0.15, 0.30), pow(h, 0.4)));
        } else {
            c = mix(vec3(0.30, 0.13, 0.12), vec3(0.06, 0.04, 0.07), pow(-h, 0.4));
        }
        c += vec3(1.0, 0.6, 0.3) * pow(s, 12.0) * 0.6;
        c += vec3(1.0, 0.85, 0.6) * smoothstep(0.9993, 0.9996, s);
        return c;
    }
    if (k == AURORA) {
        vec3 c;
        if (h >= 0.0) {
            c = mix(vec3(0.02, 0.05, 0.08), vec3(0.005, 0.01, 0.03), pow(h, 0.5));
            c += stars(d, 0.005) * smoothstep(0.03, 0.3, h);
            vec2 p = d.xz / (h + 0.25);
            float wav = fbm(vec3(p.x * 0.5, p.y * 0.12, 2.0));
            float band = exp(-pow((p.y * 0.35 + wav * 1.8 - 0.9) * 3.0, 2.0));
            float rays = 0.6 + 0.4 * vnoise(vec3(p.x * 6.0, 0.0, 5.0));
            vec3 col = mix(vec3(0.15, 1.0, 0.55), vec3(0.6, 0.25, 0.9), smoothstep(0.15, 0.6, h));
            c += col * band * rays * smoothstep(0.02, 0.25, h) * smoothstep(0.95, 0.5, h) * 0.9;
        } else {
            vec2 f = floor_at(d, 1.6);
            float snow = fbm(vec3(f * 0.6, 4.0));
            c = mix(vec3(0.06, 0.08, 0.11), vec3(0.10, 0.13, 0.17), snow);
            c += vec3(0.02, 0.10, 0.06) * exp(-abs(h) * 6.0);
        }
        return c;
    }
    if (k == SPACE) {
        vec3 c = vec3(0.004, 0.004, 0.012) + stars(d, 0.012);
        vec3 band_axis = normalize(vec3(0.35, 1.0, 0.2));
        float band = exp(-pow(dot(d, band_axis) * 3.5, 2.0));
        float n = fbm(d * 2.2 + 3.0);
        float n2 = fbm(d * 3.7 - 2.0);
        vec3 neb = mix(vec3(0.45, 0.10, 0.55), vec3(0.05, 0.45, 0.60), n2);
        c += neb * pow(n, 3.0) * (0.5 + 1.6 * band);
        c += vec3(0.9, 0.85, 1.0) * stars(d * 1.7, 0.02) * band * 0.6;
        // a planet low on one side
        vec3 pd = normalize(vec3(0.75, -0.15, -0.65));
        float pr = dot(d, pd);
        if (pr > 0.985) {
            vec3 side = normalize(d - pd * pr);
            float lit = clamp(dot(side, normalize(vec3(-0.3, 1.0, 0.4))) * 0.5 + 0.55, 0.0, 1.0);
            vec3 surf = mix(vec3(0.15, 0.25, 0.55), vec3(0.85, 0.75, 0.55), fbm(d * 40.0));
            c = mix(c, surf * lit, smoothstep(0.985, 0.9865, pr));
        } else {
            c += vec3(0.3, 0.5, 1.0) * exp(-(0.985 - pr) * 90.0) * 0.5;
        }
        return c;
    }
    if (k == SYNTHWAVE) {
        vec3 c;
        if (h >= 0.0) {
            c = mix(vec3(1.0, 0.30, 0.55), vec3(0.06, 0.02, 0.16), pow(h, 0.45));
            c += stars(d, 0.004) * smoothstep(0.2, 0.5, h);
            vec3 sun = normalize(vec3(0.0, 0.16, -1.0));
            float sd = acos(clamp(dot(d, sun), -1.0, 1.0));
            if (sd < 0.22) {
                float v = (d.y - (sun.y - 0.22)) / 0.44; // 0 bottom … 1 top of the sun
                vec3 sc = mix(vec3(1.0, 0.2, 0.55), vec3(1.0, 0.9, 0.3), clamp(v, 0.0, 1.0));
                float cut = v < 0.55 ? step(fract(v * 14.0), 0.35 + v * 0.9) : 1.0;
                c = mix(c, sc, cut * smoothstep(0.22, 0.215, sd));
            }
            c += vec3(1.0, 0.3, 0.7) * exp(-sd * 5.0) * 0.25;
        } else {
            vec2 f = floor_at(d, 1.6);
            vec2 g = abs(fract(f * 0.5) - 0.5) / max(fwidth(f * 0.5), vec2(1e-4));
            float line = 1.0 - clamp(min(g.x, g.y) - 0.5, 0.0, 1.0);
            float fade = exp(-length(f) * 0.015);
            c = vec3(0.04, 0.0, 0.08) + vec3(1.0, 0.15, 0.85) * line * fade;
            c += vec3(1.0, 0.3, 0.6) * exp(-abs(h) * 20.0) * 0.6;
        }
        return c;
    }
    if (k == OCEAN) {
        vec3 sun = normalize(vec3(0.4, 0.25, -1.0));
        vec3 skyc = mix(vec3(0.85, 0.90, 0.95), vec3(0.25, 0.50, 0.85), pow(max(h, 0.0), 0.55));
        if (h >= 0.0) {
            vec3 c = clouds(d, skyc, vec3(1.0, 0.98, 0.95));
            float s = max(dot(d, sun), 0.0);
            return c + vec3(1.0, 0.9, 0.7) * (pow(s, 40.0) * 0.5 + smoothstep(0.9994, 0.9997, s));
        }
        vec2 f = floor_at(d, 1.6);
        float w = fbm(vec3(f * vec2(0.25, 0.6), 7.0));
        vec3 deep = vec3(0.02, 0.13, 0.22) * (0.8 + 0.4 * w);
        float fres = pow(1.0 - min(-h, 1.0), 6.0);
        vec3 c = mix(deep, vec3(0.75, 0.85, 0.92), fres);
        vec3 r = reflect(d, normalize(vec3(w - 0.5, 6.0, w - 0.5)));
        c += vec3(1.0, 0.9, 0.7) * pow(max(dot(r, sun), 0.0), 120.0) * 2.0;
        return c;
    }
    if (k == STUDIO) {
        // a soft photo-studio sweep
        float t = smoothstep(-0.6, 0.8, h);
        vec3 c = mix(vec3(0.42, 0.43, 0.46), vec3(0.86, 0.87, 0.89), t);
        return c * (0.9 + 0.1 * exp(-abs(h) * 4.0));
    }
    return vec3(0.006, 0.006, 0.008); // VOID
}

// a 360° photo: the image's centre is ahead (-Z), its top straight up
vec3 photo(vec3 d) {
    float u = 0.5 + atan(d.x, -d.z) / (2.0 * PI);
    float v = acos(clamp(d.y, -1.0, 1.0)) / PI;
    return textureLod(pano, vec2(u, v), 0.0).rgb;
}

// d turned about the vertical by a radians (from ahead, -Z, towards the right, +X)
vec3 turned(vec3 d, float a) {
    float c = cos(a), s = sin(a);
    return vec3(d.x * c - d.z * s, d.y, d.z * c + d.x * s);
}

vec3 base_at(vec2 q, int k) {
    vec3 p = pc.fc.xyz + (q.x * 2.0 - 1.0) * pc.fx.xyz + (1.0 - q.y * 2.0) * pc.fy.xyz;
    // the look turned (each look, drawn or photo, can be turned to face your room)
    vec3 dir = turned(normalize(p - pc.ctr.xyz), pc.eye0.w * 2.0 * PI);
    return k >= PHOTO ? photo(dir) : look(dir, k);
}

void main() {
    if (pc.ctr.w < 0.5) {
        // the base: the whole face, the same for both eyes
        int k = int(pc.fy.w + 0.5);
        vec3 c;
        if (k >= PHOTO) {
            // four samples a pixel: near straight up and down the photo is squeezed, and one
            // sample would shimmer
            vec2 px = vec2(dFdx(uv.x), dFdy(uv.y));
            c = 0.25 * (base_at(uv + px * vec2(-0.125, -0.375), k)
                      + base_at(uv + px * vec2(0.375, -0.125), k)
                      + base_at(uv + px * vec2(0.125, 0.375), k)
                      + base_at(uv + px * vec2(-0.375, 0.125), k));
        } else {
            c = base_at(uv, k);
        }
        color = vec4(clamp(c, 0.0, 1.0), 1.0);
        return;
    }
    bool right = uv.x >= 0.5;
    float u = right ? uv.x * 2.0 - 1.0 : uv.x * 2.0;
    vec3 p = pc.fc.xyz + (u * 2.0 - 1.0) * pc.fx.xyz + (1.0 - uv.y * 2.0) * pc.fy.xyz;
    vec3 e = right ? pc.eye1.xyz : pc.eye0.xyz;

    float alpha = 1.0;
    int n = int(pc.fc.w + 0.5);
    float feather = max(pc.fx.w, 1e-4);
    for (int i = 0; i < 4; i++) {
        if (i >= n) break;
        vec3 c = vec3(pc.z[i * 9 + 0], pc.z[i * 9 + 1], pc.z[i * 9 + 2]);
        vec3 hx = vec3(pc.z[i * 9 + 3], pc.z[i * 9 + 4], pc.z[i * 9 + 5]);
        vec3 hy = vec3(pc.z[i * 9 + 6], pc.z[i * 9 + 7], pc.z[i * 9 + 8]);
        vec3 nrm = cross(hx, hy);
        vec3 d = p - e;
        float denom = dot(d, nrm);
        if (abs(denom) < 1e-9) continue;
        float t = dot(c - e, nrm) / denom;
        if (t <= 0.0 || t >= 1.0) continue; // the zone isn't between the eye and the face
        vec3 q = e + t * d - c;
        float lx = length(hx), ly = length(hy);
        float ox = abs(dot(q, hx)) / lx - lx; // metres outside the edge (negative: inside)
        float oy = abs(dot(q, hy)) / ly - ly;
        float a = clamp(max(ox, oy) / feather + 1.0, 0.0, 1.0);
        alpha = min(alpha, a * a * (3.0 - 2.0 * a));
    }

    color = vec4(texture(base, vec2(u, uv.y)).rgb, alpha);
}
