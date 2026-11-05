//! CPU encoding for compute composition: draw commands become `compose.comp` command
//! records and per-batch lists of 16x16 tiles.
//!
//! A batch holds at most [`BATCH_COMMANDS`] commands, so its textures fit the shader's
//! sampler array; batches run in order with a storage-image barrier between them. Tiles
//! cover only the pixels a batch can touch, which bounds GPU work by covered area times
//! batch length. Encoding allocates and never touches Vulkan handles.
use super::{Draw, Image};
use crate::Error;
use smithay::backend::renderer::TextureFilter;
use std::{ops::Range, rc::Rc};

/// Edge length of the square pixel tile one workgroup composites.
pub(super) const TILE: u32 = 16;
/// Commands per dispatch, equal to the shader's sampler array length.
pub(super) const BATCH_COMMANDS: usize = 256;
/// Upper bound on batches per frame: the frame command budget in full batches.
pub(super) fn max_batches() -> u32 {
    u32::try_from(crate::MAX_COMMANDS.div_ceil(BATCH_COMMANDS)).expect("batch bound fits u32")
}
/// Size of one std430 `Command` record in `compose.comp`.
const COMMAND_BYTES: usize = 112;

const CLEAR: u32 = 0;
const SOLID: u32 = 1;
const TEXTURED: u32 = 2;
/// Coverage modes in `meta.z`.
const TRIANGLES: u32 = 0;
const RECTANGLE: u32 = 1;

/// One dispatch: byte ranges into [`Encoded::bytes`] and the textures its slots sample.
pub(super) struct Batch<'a> {
    pub(super) commands: Range<usize>,
    pub(super) command_count: u32,
    pub(super) tiles: Range<usize>,
    pub(super) tile_count: u32,
    /// Slot `n` of the shader's sampler array, in slot order.
    pub(super) textures: Vec<(&'a Rc<Image>, TextureFilter)>,
}

/// Storage-buffer contents and the dispatches that read them.
pub(super) struct Encoded<'a> {
    pub(super) bytes: Vec<u8>,
    pub(super) batches: Vec<Batch<'a>>,
}

/// How a command covers pixels inside its rectangle and where it samples.
#[derive(Clone, Copy)]
enum Shape {
    /// Every pixel in the rectangle takes the color without blending.
    Clear,
    /// Every pixel in the rectangle is covered; texture coordinates are
    /// `uv + gx * (x - origin.x) + gy * (y - origin.y)` at the pixel center.
    Rectangle {
        origin: [f32; 2],
        uv: [f32; 2],
        gx: [f32; 2],
        gy: [f32; 2],
    },
    /// Triangles (v0, v1, v2) and (v2, v1, v3) with interpolated texture coordinates.
    Triangles {
        positions: [[f32; 2]; 4],
        uvs: [[f32; 2]; 4],
    },
}

/// One clipped command before serialization.
struct Command<'a> {
    shape: Shape,
    color: [f32; 4],
    rect: [u32; 4],
    texture: Option<(&'a Rc<Image>, TextureFilter)>,
}

/// Encodes `draws` for a `width` x `height` target, aligning each buffer segment to
/// `alignment` bytes (the device's storage-buffer offset alignment, a power of two).
///
/// Commands whose clipped area is empty or whose vertices are not finite are dropped,
/// as the graphics rasterizer would draw nothing for them.
///
/// # Errors
/// [`Error::Invalid`] for a zero-sized target, a non-power-of-two alignment, or a target
/// wider or taller than 16-bit tile coordinates allow; [`Error::CommandCapacity`] when the
/// clipped commands exceed the frame budget.
pub(super) fn encode(
    draws: &[Draw],
    width: u32,
    height: u32,
    alignment: usize,
) -> Result<Encoded<'_>, Error> {
    if width == 0 || height == 0 {
        return Err(Error::Invalid("empty composition target"));
    }
    if !alignment.is_power_of_two() {
        return Err(Error::Invalid("storage buffer alignment"));
    }
    let tiles_x = width.div_ceil(TILE);
    let tiles_y = height.div_ceil(TILE);
    if tiles_x > 0xffff || tiles_y > 0xffff {
        return Err(Error::Invalid(
            "composition target exceeds tile coordinates",
        ));
    }
    let commands: Vec<Command<'_>> = draws
        .iter()
        .flat_map(|draw| commands(draw, width, height))
        .collect();
    if commands.len() > crate::MAX_COMMANDS {
        return Err(Error::CommandCapacity);
    }
    let mut encoded = Encoded {
        bytes: Vec::new(),
        batches: Vec::new(),
    };
    let mut covered = TileSet::new(tiles_x, tiles_y);
    for chunk in commands.chunks(BATCH_COMMANDS) {
        align(&mut encoded.bytes, alignment);
        let start = encoded.bytes.len();
        let mut textures = Vec::new();
        covered.clear();
        for command in chunk {
            let slot = command.texture.map(|texture| {
                textures.push(texture);
                textures.len() - 1
            });
            write_command(&mut encoded.bytes, command, slot)?;
            covered.insert(command.rect);
        }
        let commands = start..encoded.bytes.len();
        align(&mut encoded.bytes, alignment);
        let tiles_start = encoded.bytes.len();
        let mut tile_count = 0u32;
        for tile in covered.iter() {
            encoded.bytes.extend_from_slice(&tile.to_ne_bytes());
            tile_count += 1;
        }
        encoded.batches.push(Batch {
            commands,
            command_count: u32::try_from(chunk.len()).expect("batch length fits u32"),
            tiles: tiles_start..encoded.bytes.len(),
            tile_count,
            textures,
        });
    }
    Ok(encoded)
}

fn align(bytes: &mut Vec<u8>, alignment: usize) {
    let padded = bytes.len().next_multiple_of(alignment);
    bytes.resize(padded, 0);
}

/// Expands one draw into clipped commands, one per scissor, in submission order.
fn commands(draw: &Draw, width: u32, height: u32) -> Vec<Command<'_>> {
    match draw {
        Draw::Clear { color, scissor } => clip(*scissor, [0, 0, width, height])
            .map(|rect| Command {
                shape: Shape::Clear,
                color: *color,
                rect,
                texture: None,
            })
            .into_iter()
            .collect(),
        Draw::Quad {
            image,
            vertices,
            color,
            scissors,
            filter,
        } => {
            if vertices.iter().flatten().any(|value| !value.is_finite()) {
                return Vec::new();
            }
            let half_w = f64::from(width) / 2.0;
            let half_h = f64::from(height) / 2.0;
            let points = vertices
                .map(|[x, y, _, _]| [(f64::from(x) + 1.0) * half_w, (f64::from(y) + 1.0) * half_h]);
            let uvs = vertices.map(|[_, _, u, v]| [f64::from(u), f64::from(v)]);
            let (shape, bounds) = if let Some(rectangle) = rectangle(&points, &uvs, width, height) {
                rectangle
            } else {
                let Some(bounds) = bounds(&points, width, height) else {
                    return Vec::new();
                };
                let positions = points.map(|point| point.map(narrow));
                let uvs = uvs.map(|uv| uv.map(narrow));
                (Shape::Triangles { positions, uvs }, bounds)
            };
            scissors
                .iter()
                .filter_map(|scissor| clip(*scissor, bounds))
                .map(|rect| Command {
                    shape,
                    color: *color,
                    rect,
                    texture: image.as_ref().map(|image| (image, *filter)),
                })
                .collect()
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "framebuffer coordinates of finite vertices are rounded to f32 shader inputs"
)]
fn narrow(value: f64) -> f32 {
    value as f32
}

/// Recognizes an axis-aligned rectangle whose texture coordinates vary linearly, the shape
/// of every untransformed or 90-degree-rotated element. Returns its shape and the pixels whose
/// centers lie in `[min, max)` on each axis, the graphics rasterizer's top-left rule; `None`
/// for other quads or an empty clamped area.
#[expect(
    clippy::float_cmp,
    reason = "only exactly axis-aligned corners match the half-open pixel rule; near misses use triangles"
)]
fn rectangle(
    points: &[[f64; 2]; 4],
    uvs: &[[f64; 2]; 4],
    width: u32,
    height: u32,
) -> Option<(Shape, [u32; 4])> {
    let [v0, v1, v2, v3] = *points;
    let [uv0, uv1, uv2, uv3] = *uvs;
    // v0/v3 and v1/v2 are opposite corners of the strip; the other two corners complete it.
    let spans = v0[0] != v3[0] && v0[1] != v3[1];
    let axis_aligned = spans
        && ((v1 == [v0[0], v3[1]] && v2 == [v3[0], v0[1]])
            || (v1 == [v3[0], v0[1]] && v2 == [v0[0], v3[1]]));
    let linear = (0..2).all(|i| {
        let (lhs, rhs) = (uv0[i] + uv3[i], uv1[i] + uv2[i]);
        (lhs - rhs).abs() <= 1e-6 * lhs.abs().max(rhs.abs()).max(1.0)
    });
    if !axis_aligned || !linear {
        return None;
    }
    let e1 = [v1[0] - v0[0], v1[1] - v0[1]];
    let e2 = [v2[0] - v0[0], v2[1] - v0[1]];
    let det = e1[0] * e2[1] - e1[1] * e2[0];
    let d1 = [uv1[0] - uv0[0], uv1[1] - uv0[1]];
    let d2 = [uv2[0] - uv0[0], uv2[1] - uv0[1]];
    // p - v0 = s e1 + t e2 with s and t linear in p, and uv = uv0 + s d1 + t d2.
    let (sx, sy) = (e2[1] / det, -e2[0] / det);
    let (tx, ty) = (-e1[1] / det, e1[0] / det);
    let gx = [d1[0] * sx + d2[0] * tx, d1[1] * sx + d2[1] * tx];
    let gy = [d1[0] * sy + d2[0] * ty, d1[1] * sy + d2[1] * ty];
    let (x0, x1) = (v0[0].min(v3[0]), v0[0].max(v3[0]));
    let (y0, y1) = (v0[1].min(v3[1]), v0[1].max(v3[1]));
    let rect = [
        clamp_pixel((x0 - 0.5).ceil(), width),
        clamp_pixel((y0 - 0.5).ceil(), height),
        clamp_pixel((x1 - 0.5).ceil(), width),
        clamp_pixel((y1 - 0.5).ceil(), height),
    ];
    let shape = Shape::Rectangle {
        origin: v0.map(narrow),
        uv: uv0.map(narrow),
        gx: gx.map(narrow),
        gy: gy.map(narrow),
    };
    (rect[0] < rect[2] && rect[1] < rect[3]).then_some((shape, rect))
}

/// Pixel rectangle `[x0, y0, x1, y1)` covering every sample the quad can touch, clamped
/// to the target; `None` when empty.
fn bounds(points: &[[f64; 2]; 4], width: u32, height: u32) -> Option<[u32; 4]> {
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for [x, y] in points {
        x0 = x0.min(*x);
        y0 = y0.min(*y);
        x1 = x1.max(*x);
        y1 = y1.max(*y);
    }
    // Samples sit at pixel centers, so pixel n is reachable when n + 0.5 lies in [min, max].
    let rect = [
        clamp_pixel((x0 - 0.5).ceil(), width),
        clamp_pixel((y0 - 0.5).ceil(), height),
        clamp_pixel((x1 - 0.5).floor() + 1.0, width),
        clamp_pixel((y1 - 0.5).floor() + 1.0, height),
    ];
    (rect[0] < rect[2] && rect[1] < rect[3]).then_some(rect)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the finite value is clamped to 0..=limit before conversion"
)]
fn clamp_pixel(value: f64, limit: u32) -> u32 {
    value.clamp(0.0, f64::from(limit)) as u32
}

/// Intersects a `[x, y, w, h]` scissor with a `[x0, y0, x1, y1)` rectangle.
fn clip(scissor: [u32; 4], bounds: [u32; 4]) -> Option<[u32; 4]> {
    let [x, y, w, h] = scissor;
    let rect = [
        x.max(bounds[0]),
        y.max(bounds[1]),
        x.saturating_add(w).min(bounds[2]),
        y.saturating_add(h).min(bounds[3]),
    ];
    (rect[0] < rect[2] && rect[1] < rect[3]).then_some(rect)
}

fn write_command(
    bytes: &mut Vec<u8>,
    command: &Command<'_>,
    slot: Option<usize>,
) -> Result<(), Error> {
    let start = bytes.len();
    let mut geometry = [0.0f32; 16];
    let coverage = match command.shape {
        Shape::Clear => RECTANGLE,
        Shape::Rectangle { origin, uv, gx, gy } => {
            geometry[..2].copy_from_slice(&origin);
            geometry[8..10].copy_from_slice(&uv);
            geometry[10..12].copy_from_slice(&gx);
            geometry[12..14].copy_from_slice(&gy);
            RECTANGLE
        }
        Shape::Triangles { positions, uvs } => {
            for (output, value) in geometry
                .iter_mut()
                .zip(positions.iter().flatten().chain(uvs.iter().flatten()))
            {
                *output = *value;
            }
            TRIANGLES
        }
    };
    for value in geometry.iter().chain(command.color.iter()) {
        bytes.extend_from_slice(&value.to_ne_bytes());
    }
    for value in command.rect {
        let value = i32::try_from(value).map_err(|_| Error::Invalid("command rectangle"))?;
        bytes.extend_from_slice(&value.to_ne_bytes());
    }
    let kind = match (command.shape, slot) {
        (Shape::Clear, _) => CLEAR,
        (_, None) => SOLID,
        (_, Some(_)) => TEXTURED,
    };
    let slot = slot
        .map_or(Ok(0), u32::try_from)
        .map_err(|_| Error::Invalid("texture slot"))?;
    for value in [kind, slot, coverage, 0] {
        bytes.extend_from_slice(&value.to_ne_bytes());
    }
    debug_assert_eq!(bytes.len() - start, COMMAND_BYTES);
    Ok(())
}

/// Bitset of tiles, emitted in row-major order as `x | y << 16`.
struct TileSet {
    columns: u32,
    rows: u32,
    words: Vec<u64>,
}
impl TileSet {
    fn new(columns: u32, rows: u32) -> Self {
        let count = usize::try_from(u64::from(columns) * u64::from(rows))
            .expect("tile count is bounded by 16-bit coordinates");
        Self {
            columns,
            rows,
            words: vec![0; count.div_ceil(64)],
        }
    }
    fn clear(&mut self) {
        self.words.fill(0);
    }
    fn insert(&mut self, rect: [u32; 4]) {
        let x0 = rect[0] / TILE;
        let y0 = rect[1] / TILE;
        let x1 = rect[2].div_ceil(TILE).min(self.columns);
        let y1 = rect[3].div_ceil(TILE).min(self.rows);
        for y in y0..y1 {
            let row = y as usize * self.columns as usize;
            for x in x0..x1 {
                let index = row + x as usize;
                self.words[index / 64] |= 1 << (index % 64);
            }
        }
    }
    fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        let columns = self.columns as usize;
        self.words
            .iter()
            .enumerate()
            .flat_map(|(word, bits)| {
                (0..64)
                    .filter(move |bit| bits & (1 << bit) != 0)
                    .map(move |bit| word * 64 + bit)
            })
            .map(move |index| {
                let x = u32::try_from(index % columns).expect("tile column fits u32");
                let y = u32::try_from(index / columns).expect("tile row fits u32");
                x | y << 16
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(rect: [f32; 4], scissors: Vec<[u32; 4]>, size: (u32, u32)) -> Draw {
        let ndc = |x: f32, extent: u32| x / f32::from(u16::try_from(extent).unwrap()) * 2.0 - 1.0;
        let (x0, y0) = (ndc(rect[0], size.0), ndc(rect[1], size.1));
        let (x1, y1) = (
            ndc(rect[0] + rect[2], size.0),
            ndc(rect[1] + rect[3], size.1),
        );
        Draw::Quad {
            image: None,
            vertices: [
                [x0, y0, 0.0, 0.0],
                [x1, y0, 1.0, 0.0],
                [x0, y1, 0.0, 1.0],
                [x1, y1, 1.0, 1.0],
            ],
            color: [1.0; 4],
            scissors,
            filter: TextureFilter::Linear,
        }
    }

    fn tiles(encoded: &Encoded<'_>, batch: usize) -> Vec<(u32, u32)> {
        encoded.bytes[encoded.batches[batch].tiles.clone()]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| {
                let packed = u32::from_ne_bytes(*chunk);
                (packed & 0xffff, packed >> 16)
            })
            .collect()
    }

    fn floats(encoded: &Encoded<'_>, batch: usize, index: usize) -> [f32; 16] {
        let start = encoded.batches[batch].commands.start + index * COMMAND_BYTES;
        let bytes = &encoded.bytes[start..start + 64];
        std::array::from_fn(|i| f32::from_ne_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()))
    }

    fn meta(encoded: &Encoded<'_>, batch: usize, index: usize) -> [u32; 4] {
        let start = encoded.batches[batch].commands.start + index * COMMAND_BYTES + 96;
        let bytes = &encoded.bytes[start..start + 16];
        std::array::from_fn(|i| u32::from_ne_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()))
    }

    fn rect(encoded: &Encoded<'_>, batch: usize, index: usize) -> [i32; 4] {
        let start = encoded.batches[batch].commands.start + index * COMMAND_BYTES + 80;
        let bytes = &encoded.bytes[start..start + 16];
        std::array::from_fn(|i| i32::from_ne_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()))
    }

    #[test]
    fn quad_rectangle_is_its_pixel_bounds_clipped_by_each_scissor() {
        let draws = [solid(
            [4.0, 4.0, 20.0, 10.0],
            vec![[0, 0, 10, 64], [30, 0, 10, 10], [10, 0, 54, 64]],
            (64, 32),
        )];
        let encoded = encode(&draws, 64, 32, 16).unwrap();
        assert_eq!(encoded.batches.len(), 1);
        assert_eq!(
            encoded.batches[0].command_count, 2,
            "the disjoint scissor is dropped"
        );
        assert_eq!(rect(&encoded, 0, 0), [4, 4, 10, 14]);
        assert_eq!(rect(&encoded, 0, 1), [10, 4, 24, 14]);
        assert_eq!(tiles(&encoded, 0), vec![(0, 0), (1, 0)]);
    }

    #[test]
    fn rectangles_cover_pixel_centers_in_half_open_ranges() {
        // Centers 0.5, 1.5 and 2.5 lie in [0.5, 2.5) only for pixels 0 and 1.
        let draws = [solid([0.5, 0.5, 2.0, 1.0], vec![[0, 0, 8, 8]], (8, 8))];
        let encoded = encode(&draws, 8, 8, 16).unwrap();
        assert_eq!(rect(&encoded, 0, 0), [0, 0, 2, 1]);
        assert_eq!(meta(&encoded, 0, 0)[2], RECTANGLE);
    }

    #[test]
    fn rectangle_texture_coordinates_are_linear_in_pixel_centers() {
        let draws = [solid([2.0, 4.0, 8.0, 4.0], vec![[0, 0, 16, 16]], (16, 16))];
        let encoded = encode(&draws, 16, 16, 16).unwrap();
        let floats = floats(&encoded, 0, 0);
        let (origin, uv) = (&floats[0..2], &floats[8..10]);
        let (gx, gy) = (&floats[10..12], &floats[12..14]);
        let at = |x: f32, y: f32| {
            [
                uv[0] + gx[0] * (x - origin[0]) + gy[0] * (y - origin[1]),
                uv[1] + gx[1] * (x - origin[0]) + gy[1] * (y - origin[1]),
            ]
        };
        assert_eq!(at(2.0, 4.0), [0.0, 0.0]);
        assert_eq!(at(10.0, 8.0), [1.0, 1.0]);
        assert_eq!(at(6.0, 6.0), [0.5, 0.5]);
    }

    #[test]
    fn rotated_quads_keep_triangle_coverage_and_conservative_bounds() {
        let mut quad = solid([0.0, 0.0, 4.0, 4.0], vec![[0, 0, 16, 16]], (16, 16));
        if let Draw::Quad { vertices, .. } = &mut quad {
            // A diamond centered at (8, 8) in a 16x16 target.
            let corners = [[8.0, 2.0], [14.0, 8.0], [2.0, 8.0], [8.0, 14.0]];
            for (vertex, [x, y]) in vertices.iter_mut().zip(corners) {
                vertex[0] = x / 8.0 - 1.0;
                vertex[1] = y / 8.0 - 1.0;
            }
        }
        let draws = [quad];
        let encoded = encode(&draws, 16, 16, 16).unwrap();
        assert_eq!(meta(&encoded, 0, 0)[2], TRIANGLES);
        assert_eq!(rect(&encoded, 0, 0), [2, 2, 14, 14]);
    }

    #[test]
    fn clears_ignore_vertices_and_clip_to_the_target() {
        let draws = [Draw::Clear {
            color: [0.0; 4],
            scissor: [16, 40, 100, 100],
        }];
        let encoded = encode(&draws, 64, 48, 16).unwrap();
        assert_eq!(rect(&encoded, 0, 0), [16, 40, 64, 48]);
        assert_eq!(tiles(&encoded, 0), vec![(1, 2), (2, 2), (3, 2)]);
    }

    #[test]
    fn batches_split_at_the_sampler_array_length_and_align_segments() {
        let draws: Vec<_> = (0..BATCH_COMMANDS + 3)
            .map(|_| solid([0.0, 0.0, 1.0, 1.0], vec![[0, 0, 1, 1]], (40, 40)))
            .collect();
        let encoded = encode(&draws, 40, 40, 256).unwrap();
        assert_eq!(encoded.batches.len(), 2);
        assert_eq!(encoded.batches[0].command_count as usize, BATCH_COMMANDS);
        assert_eq!(encoded.batches[1].command_count, 3);
        for batch in &encoded.batches {
            assert_eq!(batch.commands.start % 256, 0);
            assert_eq!(batch.tiles.start % 256, 0);
            assert_eq!(batch.tile_count, 1);
            assert!(batch.textures.is_empty());
        }
    }

    #[test]
    fn empty_and_non_finite_quads_are_dropped() {
        let mut nan = solid([0.0, 0.0, 4.0, 4.0], vec![[0, 0, 8, 8]], (8, 8));
        if let Draw::Quad { vertices, .. } = &mut nan {
            vertices[2][0] = f32::NAN;
        }
        let draws = [
            nan,
            solid([20.0, 20.0, 4.0, 4.0], vec![[0, 0, 8, 8]], (8, 8)),
            solid([0.0, 0.0, 4.0, 4.0], vec![[6, 6, 0, 2]], (8, 8)),
        ];
        let encoded = encode(&draws, 8, 8, 16).unwrap();
        assert!(encoded.batches.is_empty());
        assert!(encode(&draws, 0, 8, 16).is_err());
        assert!(encode(&draws, 8, 8, 12).is_err());
    }
}
