// One level of box downsampling, by `factor` 1 or 2, onto a grid aligned to multiples of
// `factor` source texels. Each output texel averages factor x factor source texels whose
// coordinates are clamped to `area`, so texels outside it never contribute. Chained
// levels average blocks aligned to the canvas, the same blocks a single larger factor
// would average away from the area's clamped edges.
// The including shader declares `source` at binding 0.

layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 1, rgba16f) uniform writeonly image2D low;

layout(push_constant) uniform Push {
    ivec4 area;   // Source texels [x0, y0, x1, y1) to read, in source grid units.
    ivec2 origin; // Source texel where output texel (0, 0) starts, a multiple of `factor`.
    ivec2 offset; // Subtracted from source grid coordinates to address `source`.
    ivec2 size;   // Output texels to write.
    int factor;
    uint swap;    // Nonzero swaps red and blue, for a BGRA target copied bit for bit.
} p;

void main() {
    ivec2 texel = ivec2(gl_GlobalInvocationID.xy);
    if (any(greaterThanEqual(texel, p.size))) {
        return;
    }
    ivec2 base = p.origin + texel * p.factor;
    vec3 sum = vec3(0.0);
    for (int y = 0; y < p.factor; y++) {
        int sy = clamp(base.y + y, p.area.y, p.area.w - 1);
        for (int x = 0; x < p.factor; x++) {
            int sx = clamp(base.x + x, p.area.x, p.area.z - 1);
            sum += imageLoad(source, ivec2(sx, sy) - p.offset).rgb;
        }
    }
    vec3 rgb = sum / float(p.factor * p.factor);
    imageStore(low, texel, vec4(p.swap != 0u ? rgb.bgr : rgb, 1.0));
}
