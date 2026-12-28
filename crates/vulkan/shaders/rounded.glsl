// The rounded box of ThornyUI's shape.rs, which explains the corners' curve and its numbers. The
// panels ThornyUI draws and the masks cut from it have to be the same shape. The pixel tests
// compare the two.
const float SMOOTH_REACH = 1.6;
const float SMOOTH_EXPONENT = 3.0;
const float CURVE_SOFTNESS = 0.5;

// Coverage of the pixel centered at `point` by `rect` [x0, y0, x1, y1) with corners of `radius`,
// clamped to half the shorter side; a negative radius means no mask.
float rounded_coverage(vec2 point, vec4 rect, float radius) {
    if (radius < 0.0) {
        return 1.0;
    }
    vec2 half_size = max((rect.zw - rect.xy) * 0.5, vec2(0.0));
    float limit = min(half_size.x, half_size.y);
    float r = min(radius, limit);
    float reach = min(r * SMOOTH_REACH, limit);
    vec2 q = abs(point - (rect.xy + rect.zw) * 0.5) - half_size + reach;
    float longer = max(q.x, q.y);
    float shorter = min(q.x, q.y);
    if (shorter <= 0.0) {
        return clamp(0.5 + reach - longer, 0.0, 1.0);
    }
    float smoothing = r > 0.0 ? (reach / r - 1.0) / (SMOOTH_REACH - 1.0) : 0.0;
    float exponent = mix(2.0, SMOOTH_EXPONENT, smoothing);
    float t = shorter / longer;
    float slope = pow(t, exponent - 1.0);
    float sum = 1.0 + slope * t;
    float steepness = sqrt(1.0 + slope * slope);
    float gradient = steepness / pow(sum, 1.0 - 1.0 / exponent);
    float from_center = longer * pow(sum, 1.0 / exponent);
    float near = min(from_center / max(reach, 0.001), 1.0);
    float distance = (from_center - reach) / mix(1.0, gradient, near);
    // The area of the pixel on the inner side of the curve, taken as a straight line.
    float a = 1.0 / steepness;
    float b = slope / steepness;
    float away = abs(distance);
    float half_span = (a + b) * 0.5;
    float outside = 0.0;
    if (away < half_span) {
        float left = half_span - away;
        outside = away <= (a - b) * 0.5 ? 0.5 - away / a : left * left / (2.0 * a * b);
    }
    float area = distance > 0.0 ? outside : 1.0 - outside;
    float sharp = clamp(0.5 - distance / CURVE_SOFTNESS, 0.0, 1.0);
    return mix(area, sharp, smoothing);
}
