// Upsamples a blurred low-resolution backdrop bilinearly onto the target pixels of a
// region, applies saturation, contrast and additive bias, computes the rounded mask's
// coverage, and passes each pixel to write(), which the including shader defines.

layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0, rgba16f) uniform readonly image2D low;

layout(push_constant) uniform Push {
    ivec4 region;     // Target pixels [x0, y0, x1, y1) to write.
    vec4 mask;        // Rounded rectangle [x0, y0, x1, y1) in target pixels.
    vec4 bias;        // Additive RGB in xyz; w is the corner radius, negative without a mask.
    ivec2 origin;     // Low texel (0, 0) in grid units of `factor` target pixels.
    ivec2 size;       // Texels in `low`.
    ivec2 offset;     // Subtracted from target pixels to address the written image.
    int factor;
    float saturation;
    float contrast;
} p;

void write(ivec2 pixel, vec3 rgb, float coverage);

// Coverage of the pixel centered at `point` by `rect` [x0, y0, x1, y1) with circular corners.
float rounded_coverage(vec2 point, vec4 rect, float radius) {
    vec2 half_size = max((rect.zw - rect.xy) * 0.5, vec2(0.0));
    float r = min(radius, min(half_size.x, half_size.y));
    vec2 q = abs(point - (rect.xy + rect.zw) * 0.5) - half_size + r;
    float distance = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
    return clamp(0.5 - distance, 0.0, 1.0);
}

void main() {
    ivec2 pixel = p.region.xy + ivec2(gl_GlobalInvocationID.xy);
    if (any(greaterThanEqual(pixel, p.region.zw))) {
        return;
    }
    vec2 point = vec2(pixel) + 0.5;
    float coverage = p.bias.w < 0.0 ? 1.0 : rounded_coverage(point, p.mask, p.bias.w);
    if (coverage <= 0.0) {
        write(pixel, vec3(0.0), 0.0);
        return;
    }
    // Power-of-two factors keep this position exact, so the result does not depend on
    // where the region lies on the grid.
    vec2 position = point / float(p.factor) - 0.5 - vec2(p.origin);
    ivec2 first = ivec2(floor(position));
    vec2 t = position - vec2(first);
    ivec2 last = p.size - 1;
    ivec2 a = clamp(first, ivec2(0), last);
    ivec2 b = clamp(first + 1, ivec2(0), last);
    vec3 top = mix(imageLoad(low, a).rgb, imageLoad(low, ivec2(b.x, a.y)).rgb, t.x);
    vec3 bottom = mix(imageLoad(low, ivec2(a.x, b.y)).rgb, imageLoad(low, b).rgb, t.x);
    vec3 rgb = mix(top, bottom, t.y);
    float luminance = dot(rgb, vec3(0.2126, 0.7152, 0.0722));
    rgb = mix(vec3(luminance), rgb, p.saturation);
    rgb = clamp((rgb - 0.5) * p.contrast + 0.5 + p.bias.rgb, 0.0, 1.0);
    write(pixel, rgb, coverage);
}
