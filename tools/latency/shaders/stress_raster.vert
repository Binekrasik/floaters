#version 450

layout(location = 0) in vec3 in_pos;
layout(location = 1) in vec3 in_normal;
layout(location = 2) in vec2 in_uv;

layout(push_constant) uniform Push {
    float time;
    float aspect;
    uint pass_index;
    uint _pad;
} push;

layout(location = 0) out vec3 out_world_pos;
layout(location = 1) out vec3 out_normal;
layout(location = 2) out vec2 out_uv;
layout(location = 3) out float out_layer;

void main() {
    float inst = float(gl_InstanceIndex);
    float layer = float(push.pass_index) * 0.37 + inst * 0.13;
    float angle = push.time * (0.45 + 0.03 * inst) + layer;
    float c = cos(angle);
    float s = sin(angle);
    float tilt = angle * 0.61;
    float ct = cos(tilt);
    float st = sin(tilt);

    vec3 p = in_pos;
    // Rotate around Y then X for continuous 3D motion.
    vec3 r1 = vec3(p.x * c + p.z * s, p.y, -p.x * s + p.z * c);
    vec3 r2 = vec3(r1.x, r1.y * ct - r1.z * st, r1.y * st + r1.z * ct);

    vec3 n1 = vec3(in_normal.x * c + in_normal.z * s, in_normal.y, -in_normal.x * s + in_normal.z * c);
    vec3 n2 = vec3(n1.x, n1.y * ct - n1.z * st, n1.y * st + n1.z * ct);

    float offset_x = sin(layer * 1.7) * 0.35;
    float offset_y = cos(layer * 1.3) * 0.25;
    float depth = 1.65 + mod(inst, 8.0) * 0.18 + 0.04 * sin(push.time + inst);
    vec3 world = vec3(r2.x * 1.35 + offset_x, r2.y * 1.35 + offset_y, r2.z * 0.45 - depth);

    // Perspective projection mapping [-1, 1] x [-1, 1] with depth in [0, 1].
    float fov = 1.15;
    float near_z = 0.2;
    float far_z = 12.0;
    float z = -world.z;
    float clip_z = (far_z * (z - near_z)) / (far_z - near_z);
    gl_Position = vec4(world.x * fov / push.aspect, world.y * fov, clip_z, z);

    out_world_pos = world;
    out_normal = normalize(n2);
    out_uv = in_uv;
    out_layer = inst;
}
