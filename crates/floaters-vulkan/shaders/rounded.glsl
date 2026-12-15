// Coverage of the pixel centered at `point` by `rect` [x0, y0, x1, y1) with circular corners of
// `radius`, clamped to half the shorter side; a negative radius means no mask. It is the shape
// of the blur shaders' rounded mask.
float rounded_coverage(vec2 point, vec4 rect, float radius) {
    if (radius < 0.0) {
        return 1.0;
    }
    vec2 half_size = max((rect.zw - rect.xy) * 0.5, vec2(0.0));
    float r = min(radius, min(half_size.x, half_size.y));
    vec2 q = abs(point - (rect.xy + rect.zw) * 0.5) - half_size + r;
    float distance = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
    return clamp(0.5 - distance, 0.0, 1.0);
}
