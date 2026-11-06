#version 450
layout(push_constant) uniform Push { vec4 vertices[4]; vec4 color; vec4 effect; vec4 bias; uint textured; } p;
layout(location=0) out vec4 color;
void main() { color = p.color; }
