// Noise within three eighths of a step of an 8-bit target, fixed per pixel and the same on
// both composition paths. Added to a color just before it is stored, it splits a value that falls between two
// steps over both in proportion, so a smooth gradient seen through a translucent surface, such
// as a blurred backdrop, does not break into bands. Values already on a step stay exact.
vec3 dither(ivec2 pixel) {
    // Interleaved gradient noise: neighbouring pixels differ as much as possible.
    float noise = fract(52.9829189 * fract(dot(vec2(pixel), vec2(0.06711056, 0.00583715))));
    // Float to UNORM conversion may round either way within a tenth of a step of the midpoint,
    // so noise close to half a step would move exact values.
    return vec3((noise - 0.5) * (0.75 / 255.0));
}
