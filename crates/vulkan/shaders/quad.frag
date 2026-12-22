#version 450
#include "dither.glsl"
#include "rounded.glsl"
layout(set=0,binding=0) uniform sampler2D image;
layout(push_constant) uniform Push { vec4 vertices[4]; vec4 color; uint textured; float radius; vec4 mask; } p;
layout(location=0) in vec2 uv;
layout(location=0) out vec4 color;
void main() {
    color = p.textured != 0 ? texture(image,uv)*p.color : p.color;
    color *= rounded_coverage(gl_FragCoord.xy, p.mask, p.radius);
    color.rgb += dither(ivec2(gl_FragCoord.xy));
}
