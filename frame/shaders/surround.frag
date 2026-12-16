#version 450
// Full immersion: one face of the box drawn around you while Room View is on. It hides the room
// except through your peek zones, and shows a sky (or your 360° picture) everywhere else.
//
// The texture is side-by-side stereo: the left half is the left eye's, the right half the right
// eye's. A pixel is a point P on the face; if the line from that eye to P passes through a zone
// (in front of the face), the pixel is see-through, so the zone shows the real room, exactly
// lined up for each eye. The zone's inner edge fades over `feather` metres.
layout(set = 0, binding = 0) uniform sampler2D picture;
layout(push_constant) uniform Push {
    vec4 fc;   // the face's centre; w: number of zones (0..4)
    vec4 fx;   // from the centre to the face's right edge; w: feather (metres)
    vec4 fy;   // from the centre to the face's top edge; w: 1 dark theme, 0 light
    vec4 eye0; // left eye; w: 1 picture, 0 sky
    vec4 eye1; // right eye
    vec4 ctr;  // the box's centre (the sky is seen from here)
    float z[36]; // per zone: centre, half width vector, half height vector (9 floats)
} pc;
layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;

const float PI = 3.14159265;

float hash(vec3 p) {
    p = fract(p * 0.3183099 + vec3(0.71, 0.113, 0.419));
    p *= 17.0;
    return fract(p.x * p.y * p.z * (p.x + p.y + p.z));
}

vec3 sky(vec3 d, bool dark) {
    float h = d.y;
    vec3 c;
    if (dark) {
        vec3 top = vec3(0.015, 0.02, 0.06);
        vec3 horizon = vec3(0.16, 0.10, 0.24);
        vec3 floor_ = vec3(0.035, 0.035, 0.05);
        if (h >= 0.0) {
            c = mix(horizon, top, pow(clamp(h, 0.0, 1.0), 0.45));
            // sparse stars, fading in above the horizon glow
            vec3 cell = floor(d * 220.0);
            float s = hash(cell);
            float star = step(0.9965, s) * smoothstep(0.08, 0.35, h);
            c += vec3(0.9, 0.92, 1.0) * star * (0.35 + 0.65 * hash(cell + 7.0));
        } else {
            c = mix(horizon * 0.55, floor_, pow(clamp(-h, 0.0, 1.0), 0.35));
        }
        c += vec3(0.20, 0.10, 0.22) * exp(-abs(h) * 28.0) * 0.6; // horizon glow
    } else {
        vec3 top = vec3(0.40, 0.58, 0.84);
        vec3 horizon = vec3(0.90, 0.93, 0.97);
        vec3 floor_ = vec3(0.70, 0.68, 0.66);
        if (h >= 0.0) {
            c = mix(horizon, top, pow(clamp(h, 0.0, 1.0), 0.6));
        } else {
            c = mix(horizon * 0.92, floor_, pow(clamp(-h, 0.0, 1.0), 0.4));
        }
    }
    return c;
}

void main() {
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

    vec3 dir = normalize(p - pc.ctr.xyz);
    vec3 rgb;
    if (pc.eye0.w > 0.5) {
        float lon = atan(dir.x, -dir.z);
        float lat = acos(clamp(dir.y, -1.0, 1.0));
        rgb = texture(picture, vec2(0.5 + lon / (2.0 * PI), lat / PI)).rgb;
    } else {
        rgb = sky(dir, pc.fy.w > 0.5);
    }
    color = vec4(rgb, alpha);
}
