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
// Coverage of the pixel centered at `point` by `rect` [x0, y0, x1, y1) with circular corners.
float rounded_coverage(vec2 point, vec4 rect, float radius) {
    vec2 half_size = max((rect.zw - rect.xy) * 0.5, vec2(0.0));
    float r = min(radius, min(half_size.x, half_size.y));
    vec2 q = abs(point - (rect.xy + rect.zw) * 0.5) - half_size + r;
    float distance = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
    return clamp(0.5 - distance, 0.0, 1.0);
}
void main() {
    if (p.textured == 2u) {
        color = filtered(image, uv, p.effect, p.bias.rgb);
    } else if (p.textured == 3u) {
        color = texture(image, uv) * p.color * rounded_coverage(gl_FragCoord.xy, p.effect, p.bias.x);
    } else {
        color = texture(image, uv) * p.color;
    }
}
