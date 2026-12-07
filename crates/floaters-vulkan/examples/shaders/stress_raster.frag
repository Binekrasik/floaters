#version 450

layout(push_constant) uniform Push {
    float time;
    float aspect;
    uint pass_index;
    uint _pad;
} push;

layout(location = 0) in vec3 in_world_pos;
layout(location = 1) in vec3 in_normal;
layout(location = 2) in vec2 in_uv;
layout(location = 3) in float in_layer;

layout(location = 0) out vec4 out_color;

float hash31(vec3 p) {
    p = fract(p * 0.1031);
    p += dot(p, p.yzx + 33.33);
    return fract((p.x + p.y) * p.z);
}

float noise3(vec3 p) {
    vec3 i = floor(p);
    vec3 f = fract(p);
    f = f * f * (3.0 - 2.0 * f);
    float n000 = hash31(i + vec3(0.0, 0.0, 0.0));
    float n100 = hash31(i + vec3(1.0, 0.0, 0.0));
    float n010 = hash31(i + vec3(0.0, 1.0, 0.0));
    float n110 = hash31(i + vec3(1.0, 1.0, 0.0));
    float n001 = hash31(i + vec3(0.0, 0.0, 1.0));
    float n101 = hash31(i + vec3(1.0, 0.0, 1.0));
    float n011 = hash31(i + vec3(0.0, 1.0, 1.0));
    float n111 = hash31(i + vec3(1.0, 1.0, 1.0));
    float nx00 = mix(n000, n100, f.x);
    float nx10 = mix(n010, n110, f.x);
    float nx01 = mix(n001, n101, f.x);
    float nx11 = mix(n011, n111, f.x);
    float nxy0 = mix(nx00, nx10, f.y);
    float nxy1 = mix(nx01, nx11, f.y);
    return mix(nxy0, nxy1, f.z);
}

float fbm(vec3 p) {
    float value = 0.0;
    float amp = 0.5;
    for (int octave = 0; octave < 5; ++octave) {
        value += amp * noise3(p);
        p = p * 2.03 + vec3(1.7, 9.2, 4.3);
        amp *= 0.5;
    }
    return value;
}

vec3 shade_light(vec3 n, vec3 v, vec3 l_dir, vec3 l_col, vec3 albedo, float roughness) {
    vec3 l = normalize(l_dir);
    vec3 h = normalize(l + v);
    float ndl = max(dot(n, l), 0.0);
    float ndh = max(dot(n, h), 0.0);
    float alpha = roughness * roughness;
    float a2 = alpha * alpha;
    float denom = ndh * ndh * (a2 - 1.0) + 1.0;
    float d = a2 / max(3.14159265 * denom * denom, 0.0001);
    float fresnel = 0.04 + 0.96 * pow(1.0 - max(dot(h, v), 0.0), 5.0);
    vec3 diffuse = albedo * (1.0 - fresnel) / 3.14159265;
    return (diffuse + vec3(d * fresnel * 0.25)) * l_col * ndl;
}

void main() {
    vec3 n = normalize(in_normal);
    vec3 v = normalize(-in_world_pos);
    float pattern = fbm(in_world_pos * 3.5 + vec3(push.time * 0.35, in_layer * 0.2, 0.0));
    float detail = fbm(vec3(in_uv * 11.0, push.time * 0.25 + float(push.pass_index)));
    vec3 perturbed = normalize(n + vec3(pattern - 0.5, detail - 0.5, (pattern - detail) * 0.5) * 0.35);
    vec3 albedo = mix(vec3(0.18, 0.35, 0.62), vec3(0.82, 0.44, 0.22), pattern);
    float roughness = clamp(0.18 + 0.65 * detail, 0.12, 0.95);

    vec3 color = albedo * 0.06;
    color += shade_light(perturbed, v, vec3(2.5, 3.0, 2.0) - in_world_pos, vec3(1.6, 1.4, 1.2), albedo, roughness);
    color += shade_light(perturbed, v, vec3(-3.0, 1.5, 1.5) - in_world_pos, vec3(0.7, 1.0, 1.5), albedo, roughness);
    color += shade_light(perturbed, v, vec3(0.0, -2.5, 2.5) - in_world_pos, vec3(1.1, 0.6, 0.9), albedo, roughness);
    color = color / (color + vec3(1.0));
    out_color = vec4(color, 0.35);
}
