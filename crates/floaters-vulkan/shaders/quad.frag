#version 450
layout(set=0,binding=0) uniform sampler2D image;
layout(push_constant) uniform Push { vec4 vertices[4]; vec4 color; vec4 effect; vec4 bias; uint textured; } p;
layout(location=0) in vec2 uv;
layout(location=0) out vec4 color;
vec4 filtered(sampler2D image, vec2 uv, vec4 effect, vec3 bias) {
    vec2 step = effect.xy;
    vec3 rgb = textureLod(image, uv, 0.0).rgb * 0.375;
    rgb += (textureLod(image, uv - step, 0.0).rgb + textureLod(image, uv + step, 0.0).rgb) * 0.25;
    rgb += (textureLod(image, uv - 2.0 * step, 0.0).rgb + textureLod(image, uv + 2.0 * step, 0.0).rgb) * 0.0625;
    float luminance = dot(rgb, vec3(0.2126, 0.7152, 0.0722));
    rgb = mix(vec3(luminance), rgb, effect.z);
    rgb = (rgb - 0.5) * effect.w + 0.5 + bias;
    return vec4(clamp(rgb, 0.0, 1.0), 1.0);
}
void main() { color = p.textured == 2 ? filtered(image, uv, p.effect, p.bias.rgb) : texture(image, uv) * p.color; }
