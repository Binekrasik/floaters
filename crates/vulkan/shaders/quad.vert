#version 450
layout(push_constant) uniform Push { vec4 vertices[4]; vec4 color; uint textured; float radius; vec4 mask; } p;
layout(location=0) out vec2 uv;
void main() {
    vec4 vertex;
    switch (gl_VertexIndex) {
        case 0: vertex = p.vertices[0]; break;
        case 1: case 4: vertex = p.vertices[1]; break;
        case 2: case 3: vertex = p.vertices[2]; break;
        default: vertex = p.vertices[3]; break;
    }
    gl_Position = vec4(vertex.xy, 0, 1);
    uv = vertex.zw;
}
