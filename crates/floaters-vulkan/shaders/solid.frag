#version 450
#include "dither.glsl"
layout(push_constant) uniform Push { vec4 vertices[4]; vec4 color; uint textured; } p;
layout(location=0) out vec4 color;
void main() {
    color = p.color;
    color.rgb += dither(ivec2(gl_FragCoord.xy));
}
