//! CPU encoding for compute composition: draw commands become `compose.comp` command
//! records, and every 16x16 tile gets the ordered list of commands that touch it.
//!
//! A batch holds consecutive commands whose distinct textures fit the shader's sampler
//! array; batches run in order with a storage-image barrier between them. A tile's list
//! starts at the last command that overwrites the whole tile without reading it (a clear,
//! or an axis-aligned quad that is opaque there), so covered work is skipped. A batch
//! dispatches only the tiles it has commands for. GPU work therefore scales with the
//! commands each tile needs rather than with tiles times batch length. Encoding allocates
//! and never touches Vulkan handles.
use super::{Draw, RoundedMask, image::Image};
use crate::Error;
use smithay::backend::renderer::TextureFilter;
use std::{collections::HashMap, hash::Hash, ops::Range, rc::Rc};

/// Edge length of the square pixel tile one workgroup composites.
const TILE: u32 = 16;
/// Distinct textures per dispatch, equal to the shader's sampler array length.
pub(super) const BATCH_TEXTURES: usize = 256;
/// Upper bound on batches per frame. A batch closes only when its sampler array is full,
/// so every batch but the last holds at least [`BATCH_TEXTURES`] commands.
pub(super) fn max_batches() -> u32 {
    u32::try_from(crate::MAX_COMMANDS.div_ceil(BATCH_TEXTURES)).expect("batch bound fits u32")
}
/// Size of one std430 `Command` record in `compose.comp`.
const COMMAND_BYTES: usize = 128;
/// Words in one tile record: packed tile coordinate, first list word, list length.
const RECORD_WORDS: usize = 3;

const CLEAR: u32 = 0;
const SOLID: u32 = 1;
const TEXTURED: u32 = 2;
/// Coverage modes in `meta.z`.
const TRIANGLES: u32 = 0;
const RECTANGLE: u32 = 1;

/// One dispatch: byte ranges into `Encoded::bytes` and the textures its slots sample.
///
/// The tile segment holds `tile_count` records of [`RECORD_WORDS`] u32 words, followed by
/// the command lists. List entries are batch-local command indices packed two per word,
/// the even entry in the low half; each list starts on a word boundary.
pub(super) struct Batch<'a> {
    pub(super) commands: Range<usize>,
    pub(super) tiles: Range<usize>,
    pub(super) tile_count: u32,
    /// Whether some command is a pair of triangles rather than an axis-aligned rectangle;
    /// batches without one run the shader variant that has no triangle coverage.
    pub(super) triangles: bool,
    /// Slot `n` of the shader's sampler array, in slot order.
    pub(super) textures: Vec<(&'a Rc<Image>, TextureFilter)>,
}

/// Storage-buffer contents and the dispatches that read them.
#[cfg(test)]
pub(super) struct Encoded<'a> {
    pub(super) bytes: Vec<u8>,
    pub(super) batches: Vec<Batch<'a>>,
}

/// Reusable per-flight scratch buffers for compute composition encoding.
#[derive(Default)]
pub(super) struct Scratch {
    replacing: Vec<[u32; 4]>,
    first: Vec<u32>,
    pub(super) bytes: Vec<u8>,
    bins: Bins,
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
    mask: Option<RoundedMask>,
    /// Range of `[x0, y0, x1, y1)` rectangles in the encoder's replacement list where this
    /// command writes every pixel without reading the target.
    replaces: Range<usize>,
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
#[cfg(test)]
pub(super) fn encode(
    draws: &[Draw],
    width: u32,
    height: u32,
    alignment: usize,
) -> Result<Encoded<'_>, Error> {
    let mut scratch = Scratch::default();
    let batches = encode_with(draws, width, height, alignment, &mut scratch)?;
    Ok(Encoded {
        bytes: scratch.bytes,
        batches,
    })
}

/// Encodes `draws` into `scratch.bytes`, reusing allocations across frames.
#[expect(
    clippy::too_many_lines,
    reason = "single-command fast path and general tiled batch encoding share the same scratch state"
)]
pub(super) fn encode_with<'a>(
    draws: &'a [Draw],
    width: u32,
    height: u32,
    alignment: usize,
    scratch: &mut Scratch,
) -> Result<Vec<Batch<'a>>, Error> {
    if width == 0 || height == 0 {
        return Err(Error::Invalid("empty composition target"));
    }
    if !alignment.is_power_of_two() {
        return Err(Error::Invalid("storage buffer alignment"));
    }
    let grid = Grid::new(width, height)?;
    let mut commands = Vec::with_capacity(draws.len());
    scratch.replacing.clear();
    for draw in draws {
        expand(draw, width, height, &mut commands, &mut scratch.replacing);
        if commands.len() > crate::MAX_COMMANDS {
            return Err(Error::CommandCapacity);
        }
    }
    if commands.is_empty() {
        scratch.bytes.clear();
        return Ok(Vec::new());
    }
    scratch.bytes.clear();
    let mut batches = Vec::new();
    let mut start = 0;
    while start < commands.len() {
        let (slots, firsts) = assign_slots(
            commands[start..].iter().map(|command| {
                command
                    .texture
                    .map(|(image, filter)| (Rc::as_ptr(image), filter))
            }),
            BATCH_TEXTURES,
        );
        let end = start + slots.len();
        let batch = &commands[start..end];
        // Fast path: a single-command batch (e.g. steady-state vsync window repaint) touches a
        // single rectangle of tiles and every tile runs only command 0, sharing one list word.
        if start == 0 && end == commands.len() && batch.len() == 1 {
            let command = &batch[0];
            let (tx0, tx1, ty0, ty1) = grid.touched_range(command.rect);
            let tile_count = (tx1 - tx0) * (ty1 - ty0);
            start = end;
            if tile_count == 0 {
                continue;
            }
            align(&mut scratch.bytes, alignment);
            let commands_start = scratch.bytes.len();
            write_command(&mut scratch.bytes, command, slots[0])?;
            let commands_range = commands_start..scratch.bytes.len();
            align(&mut scratch.bytes, alignment);
            let tiles_start = scratch.bytes.len();
            let header = tile_count
                .checked_mul(u32::try_from(RECORD_WORDS).expect("small record size"))
                .ok_or(Error::Invalid("tile record overflow"))?;
            let total_words = (header as usize) + 1;
            scratch.bytes.reserve(total_words * 4);
            for ty in ty0..ty1 {
                let y_bits = ty << 16;
                for tx in tx0..tx1 {
                    let record = [tx | y_bits, header, 1u32];
                    for word in record {
                        scratch.bytes.extend_from_slice(&word.to_ne_bytes());
                    }
                }
            }
            // Single shared command-list word holding [cmd 0, padding 0].
            scratch.bytes.extend_from_slice(&0u32.to_ne_bytes());
            batches.push(Batch {
                commands: commands_range,
                tiles: tiles_start..scratch.bytes.len(),
                tile_count,
                triangles: matches!(command.shape, Shape::Triangles { .. }),
                textures: firsts
                    .into_iter()
                    .filter_map(|index| batch[index].texture)
                    .collect(),
            });
            continue;
        }
        if start == 0 {
            let mut union_rect = commands[0].rect;
            for command in &commands[1..] {
                union_rect[0] = union_rect[0].min(command.rect[0]);
                union_rect[1] = union_rect[1].min(command.rect[1]);
                union_rect[2] = union_rect[2].max(command.rect[2]);
                union_rect[3] = union_rect[3].max(command.rect[3]);
            }
            // The first command each tile needs: the last one that replaces all of its pixels.
            if scratch.first.len() < grid.len() {
                scratch.first.resize(grid.len(), 0);
            }
            let (ux0, ux1, uy0, uy1) = grid.touched_range(union_rect);
            let cols = grid.columns as usize;
            for ty in uy0..uy1 {
                let row = ty as usize * cols;
                scratch.first[row + ux0 as usize..row + ux1 as usize].fill(0);
            }
            for (index, command) in commands.iter().enumerate() {
                let index_u32 = u32::try_from(index).expect("command count fits u32");
                for rect in &scratch.replacing[command.replaces.clone()] {
                    let (ix0, ix1, iy0, iy1) = grid.inside_range(*rect);
                    for ty in iy0..iy1 {
                        let row = ty as usize * cols;
                        scratch.first[row + ix0 as usize..row + ix1 as usize].fill(index_u32);
                    }
                }
            }
            scratch.bins.reset(grid.len());
        }
        scratch.bins.fill(&grid, batch, start, &scratch.first);
        start = end;
        if scratch.bins.listed.is_empty() {
            continue;
        }
        align(&mut scratch.bytes, alignment);
        let commands_start = scratch.bytes.len();
        for (command, slot) in batch.iter().zip(&slots) {
            write_command(&mut scratch.bytes, command, *slot)?;
        }
        let commands_range = commands_start..scratch.bytes.len();
        align(&mut scratch.bytes, alignment);
        let tiles_start = scratch.bytes.len();
        scratch.bins.write(&mut scratch.bytes)?;
        batches.push(Batch {
            commands: commands_range,
            tiles: tiles_start..scratch.bytes.len(),
            tile_count: u32::try_from(scratch.bins.listed.len()).expect("tile count fits u32"),
            triangles: batch
                .iter()
                .any(|command| matches!(command.shape, Shape::Triangles { .. })),
            textures: firsts
                .into_iter()
                .filter_map(|index| batch[index].texture)
                .collect(),
        });
    }
    Ok(batches)
}

/// Gives each texture key a sampler slot until a new key would exceed `capacity`.
///
/// Returns one entry per command that fits, holding its slot or `None` for an untextured
/// command, and for each slot in order the index of the first command that used it.
fn assign_slots<K: Eq + Hash>(
    keys: impl Iterator<Item = Option<K>>,
    capacity: usize,
) -> (Vec<Option<usize>>, Vec<usize>) {
    let mut small: Vec<K> = Vec::new();
    let mut assigned: Option<HashMap<K, usize>> = None;
    let mut slots = Vec::new();
    let mut firsts = Vec::new();
    for key in keys {
        let slot = match key {
            None => None,
            Some(key) => {
                if let Some(map) = &mut assigned {
                    if let Some(&slot) = map.get(&key) {
                        Some(slot)
                    } else if firsts.len() == capacity {
                        break;
                    } else {
                        let slot = firsts.len();
                        map.insert(key, slot);
                        firsts.push(slots.len());
                        Some(slot)
                    }
                } else if let Some(slot) = small.iter().position(|existing| *existing == key) {
                    Some(slot)
                } else if firsts.len() == capacity {
                    break;
                } else {
                    let slot = firsts.len();
                    firsts.push(slots.len());
                    if small.len() < 16 {
                        small.push(key);
                    } else {
                        let mut map = HashMap::with_capacity(small.len() + 8);
                        for (idx, prev) in small.drain(..).enumerate() {
                            map.insert(prev, idx);
                        }
                        map.insert(key, slot);
                        assigned = Some(map);
                    }
                    Some(slot)
                }
            }
        };
        slots.push(slot);
    }
    (slots, firsts)
}

fn align(bytes: &mut Vec<u8>, alignment: usize) {
    let padded = bytes.len().next_multiple_of(alignment);
    bytes.resize(padded, 0);
}

/// Appends one draw's clipped commands, one per scissor in submission order, and the
/// rectangles each of them replaces.
fn expand<'a>(
    draw: &'a Draw,
    width: u32,
    height: u32,
    commands: &mut Vec<Command<'a>>,
    replacing: &mut Vec<[u32; 4]>,
) {
    match draw {
        // The engine runs backdrop filters between encoded segments; they draw nothing here.
        Draw::Blur { .. } => {}
        Draw::Clear { color, scissor } => {
            if let Some(rect) = clip(*scissor, [0, 0, width, height]) {
                replacing.push(rect);
                commands.push(Command {
                    shape: Shape::Clear,
                    color: *color,
                    rect,
                    texture: None,
                    mask: None,
                    replaces: replacing.len() - 1..replacing.len(),
                });
            }
        }
        Draw::Quad {
            image,
            vertices,
            color,
            scissors,
            opaque,
            filter,
            mask,
        } => {
            if vertices.iter().flatten().any(|value| !value.is_finite()) {
                return;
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
                    return;
                };
                let positions = points.map(|point| point.map(narrow));
                let uvs = uvs.map(|uv| uv.map(narrow));
                (Shape::Triangles { positions, uvs }, bounds)
            };
            let coverage = Coverage::of(shape, *color, image.as_deref());
            let solid = mask.map_or_else(Vec::new, solid_parts);
            for rect in scissors.iter().filter_map(|scissor| clip(*scissor, bounds)) {
                let start = replacing.len();
                let replaced = match coverage {
                    Coverage::Blended => Vec::new(),
                    Coverage::Opaque => vec![rect],
                    Coverage::OpaqueRegions => opaque
                        .iter()
                        .filter_map(|region| clip(*region, rect))
                        .collect(),
                };
                if mask.is_some() {
                    // Only the parts of the clip that cover whole pixels replace the target.
                    for part in &replaced {
                        replacing.extend(solid.iter().filter_map(|inner| intersect(*inner, *part)));
                    }
                } else {
                    replacing.extend(replaced);
                }
                commands.push(Command {
                    shape,
                    color: *color,
                    rect,
                    texture: image.as_ref().map(|image| (image, *filter)),
                    mask: *mask,
                    replaces: start..replacing.len(),
                });
            }
        }
    }
}

/// How far a rounded corner reaches along each edge, as a multiple of its radius, as in
/// `rounded.glsl`.
const SMOOTH_REACH: f32 = 1.6;

/// The `[x0, y0, x1, y1)` pixel rectangles a rounded clip covers completely: its bounds without
/// the corner squares, as one rectangle across and one down. Pixels outside the clip's
/// integral bounds are never covered completely.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clip bounds are clamped to non-negative frame coordinates before conversion"
)]
fn solid_parts(mask: RoundedMask) -> Vec<[u32; 4]> {
    let [x0, y0, x1, y1] = mask.bounds;
    let half = ((x1 - x0).min(y1 - y0) / 2.0).max(0.0);
    let reach = (mask.radius.max(0.0) * SMOOTH_REACH).min(half);
    let pixel = |value: f32| value.clamp(0.0, f32::from(u16::MAX)) as u32;
    let (left, top, right, bottom) = (
        pixel(x0.ceil()),
        pixel(y0.ceil()),
        pixel(x1.floor()),
        pixel(y1.floor()),
    );
    let (inner_left, inner_top) = (pixel((x0 + reach).ceil()), pixel((y0 + reach).ceil()));
    let (inner_right, inner_bottom) = (pixel((x1 - reach).floor()), pixel((y1 - reach).floor()));
    [
        [inner_left, top, inner_right, bottom],
        [left, inner_top, right, inner_bottom],
    ]
    .into_iter()
    .filter(|[left, top, right, bottom]| left < right && top < bottom)
    .collect()
}

/// The overlap of two `[x0, y0, x1, y1)` rectangles, if any.
fn intersect(a: [u32; 4], b: [u32; 4]) -> Option<[u32; 4]> {
    let rect = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    (rect[0] < rect[2] && rect[1] < rect[3]).then_some(rect)
}

/// Where a quad's result ignores the pixels beneath it.
#[derive(Clone, Copy)]
enum Coverage {
    /// Nowhere: the quad blends, or its triangle edges cover pixels partially.
    Blended,
    /// Its whole rectangle.
    Opaque,
    /// The draw's opaque regions inside its rectangle.
    OpaqueRegions,
}
impl Coverage {
    /// Premultiplied blending replaces the target exactly when the source alpha is one:
    /// an untextured color with alpha one, or a texture without alpha (or inside the
    /// client's opaque region) multiplied by an all-ones color.
    #[expect(
        clippy::float_cmp,
        reason = "only an exact alpha of one makes the blend ignore the target"
    )]
    fn of(shape: Shape, color: [f32; 4], image: Option<&Image>) -> Self {
        if !matches!(shape, Shape::Rectangle { .. }) || color[3] != 1.0 {
            return Self::Blended;
        }
        match image {
            None => Self::Opaque,
            Some(image) if super::formats::opaque_format(image.format) => Self::Opaque,
            Some(_) => Self::OpaqueRegions,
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
    let (bounds, radius) = command
        .mask
        .map_or(([0.0; 4], -1.0_f32), |mask| (mask.bounds, mask.radius));
    for value in [kind, slot, coverage, radius.to_bits()] {
        bytes.extend_from_slice(&value.to_ne_bytes());
    }
    for value in bounds {
        bytes.extend_from_slice(&value.to_ne_bytes());
    }
    debug_assert_eq!(bytes.len() - start, COMMAND_BYTES);
    Ok(())
}

/// The target's 16x16 tiles, indexed in row-major order.
struct Grid {
    columns: u32,
    rows: u32,
    width: u32,
    height: u32,
}
impl Grid {
    fn new(width: u32, height: u32) -> Result<Self, Error> {
        let columns = width.div_ceil(TILE);
        let rows = height.div_ceil(TILE);
        if columns > 0xffff || rows > 0xffff {
            return Err(Error::Invalid(
                "composition target exceeds tile coordinates",
            ));
        }
        Ok(Self {
            columns,
            rows,
            width,
            height,
        })
    }
    fn len(&self) -> usize {
        self.columns as usize * self.rows as usize
    }
    /// Inclusive-exclusive `(x0, x1, y0, y1)` tile range sharing at least one pixel with `rect`.
    fn touched_range(&self, rect: [u32; 4]) -> (u32, u32, u32, u32) {
        let x0 = rect[0] / TILE;
        let x1 = rect[2].div_ceil(TILE).min(self.columns);
        let y0 = rect[1] / TILE;
        let y1 = rect[3].div_ceil(TILE).min(self.rows);
        if x0 < x1 && y0 < y1 {
            (x0, x1, y0, y1)
        } else {
            (0, 0, 0, 0)
        }
    }
    /// Inclusive-exclusive `(x0, x1, y0, y1)` tile range whose in-target pixels all lie in `rect`.
    fn inside_range(&self, rect: [u32; 4]) -> (u32, u32, u32, u32) {
        let end = |value: u32, extent: u32, count: u32| {
            if value >= extent { count } else { value / TILE }
        };
        let x0 = rect[0].div_ceil(TILE);
        let x1 = end(rect[2], self.width, self.columns);
        let y0 = rect[1].div_ceil(TILE);
        let y1 = end(rect[3], self.height, self.rows);
        if x0 < x1 && y0 < y1 {
            (x0, x1, y0, y1)
        } else {
            (0, 0, 0, 0)
        }
    }
    #[cfg(test)]
    fn touched(&self, rect: [u32; 4]) -> impl Iterator<Item = usize> + use<> {
        let (x0, x1, y0, y1) = self.touched_range(rect);
        let columns = self.columns as usize;
        (y0..y1).flat_map(move |y| (x0..x1).map(move |x| y as usize * columns + x as usize))
    }
    #[cfg(test)]
    fn inside(&self, rect: [u32; 4]) -> impl Iterator<Item = usize> + use<> {
        let (x0, x1, y0, y1) = self.inside_range(rect);
        let columns = self.columns as usize;
        (y0..y1).flat_map(move |y| (x0..x1).map(move |x| y as usize * columns + x as usize))
    }
}

const _: () = assert!(
    crate::MAX_COMMANDS <= 1 << 16,
    "batch-local command indices are packed as u16"
);

/// Per-tile command lists for one batch, reused across batches.
#[derive(Default)]
struct Bins {
    counts: Vec<u32>,
    /// After [`Bins::fill`], the entry position just past each listed tile's list.
    ends: Vec<usize>,
    /// `(tile_index, packed_coord)` for tiles with at least one command, in row-major order.
    listed: Vec<(usize, u32)>,
    /// Batch-local command indices; each list is padded to an even length.
    entries: Vec<u16>,
}
impl Bins {
    fn reset(&mut self, tiles: usize) {
        if self.counts.len() < tiles {
            self.counts.resize(tiles, 0);
        }
        if self.ends.len() < tiles {
            self.ends.resize(tiles, 0);
        }
        self.listed.clear();
        self.entries.clear();
    }
    /// Lists each tile's commands from `batch`, whose first command has frame index
    /// `start`, skipping commands before the tile's `first` needed command.
    fn fill(&mut self, grid: &Grid, batch: &[Command<'_>], start: usize, first: &[u32]) {
        self.listed.clear();
        let Some(first_cmd) = batch.first() else {
            return;
        };
        let mut bounds = first_cmd.rect;
        for command in &batch[1..] {
            bounds[0] = bounds[0].min(command.rect[0]);
            bounds[1] = bounds[1].min(command.rect[1]);
            bounds[2] = bounds[2].max(command.rect[2]);
            bounds[3] = bounds[3].max(command.rect[3]);
        }
        let cols = grid.columns as usize;
        let (bx0, bx1, by0, by1) = grid.touched_range(bounds);
        for ty in by0..by1 {
            let row = ty as usize * cols;
            self.counts[row + bx0 as usize..row + bx1 as usize].fill(0);
        }
        for (local, command) in batch.iter().enumerate() {
            let cmd_index = u32::try_from(start + local).expect("command count fits u32");
            let (x0, x1, y0, y1) = grid.touched_range(command.rect);
            for ty in y0..y1 {
                let row = ty as usize * cols;
                let counts = &mut self.counts[row + x0 as usize..row + x1 as usize];
                let firsts = &first[row + x0 as usize..row + x1 as usize];
                for (c, &f) in counts.iter_mut().zip(firsts) {
                    *c += u32::from(cmd_index >= f);
                }
            }
        }
        let mut total = 0;
        for ty in by0..by1 {
            let row = ty as usize * cols;
            let y_bits = ty << 16;
            for tx in bx0..bx1 {
                let tile = row + tx as usize;
                let count = self.counts[tile];
                if count > 0 {
                    self.listed.push((tile, tx | y_bits));
                    self.ends[tile] = total;
                    total += (count as usize).next_multiple_of(2);
                }
            }
        }
        self.entries.clear();
        self.entries.resize(total, 0);
        for (local, command) in batch.iter().enumerate() {
            let cmd_index = u32::try_from(start + local).expect("command count fits u32");
            let entry = u16::try_from(local).expect("a batch holds at most MAX_COMMANDS commands");
            let (x0, x1, y0, y1) = grid.touched_range(command.rect);
            for ty in y0..y1 {
                let row = ty as usize * cols;
                for tx in x0..x1 {
                    let tile = row + tx as usize;
                    if cmd_index >= first[tile] {
                        let end = &mut self.ends[tile];
                        self.entries[*end] = entry;
                        *end += 1;
                    }
                }
            }
        }
    }
    /// Appends the tile records and packed lists described on [`Batch`].
    fn write(&self, bytes: &mut Vec<u8>) -> Result<(), Error> {
        let header = self.listed.len() * RECORD_WORDS;
        let list_words = self.entries.len() / 2;
        bytes.reserve((header + list_words) * 4);
        for &(tile, coord) in &self.listed {
            let count = self.counts[tile];
            let begin = self.ends[tile] - count as usize;
            let first = u32::try_from(header + begin / 2)
                .map_err(|_| Error::Invalid("tile list offset"))?;
            for word in [coord, first, count] {
                bytes.extend_from_slice(&word.to_ne_bytes());
            }
        }
        for [low, high] in self.entries.as_chunks::<2>().0 {
            let word = u32::from(*low) | u32::from(*high) << 16;
            bytes.extend_from_slice(&word.to_ne_bytes());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_clips_replace_only_pixels_away_from_their_corners() {
        let mask = RoundedMask {
            bounds: [10.0, 20.0, 50.0, 40.0],
            radius: 4.5,
        };
        // The corners reach 7.2 pixels.
        assert_eq!(solid_parts(mask), vec![[18, 20, 42, 40], [10, 28, 50, 32]]);
        let tiny = RoundedMask {
            bounds: [0.0, 0.0, 6.0, 4.0],
            radius: 9.0,
        };
        assert_eq!(solid_parts(tiny), vec![[2, 0, 4, 4]]);
        assert_eq!(intersect([0, 0, 4, 4], [4, 0, 8, 4]), None);
    }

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
            scissors: super::super::RectList::Heap(scissors),
            opaque: super::super::RectList::new(),
            filter: TextureFilter::Linear,
            mask: None,
        }
    }

    /// Each listed tile's coordinates and its batch-local command list.
    fn lists(encoded: &Encoded<'_>, batch: usize) -> Vec<((u32, u32), Vec<u32>)> {
        let batch = &encoded.batches[batch];
        let words: Vec<u32> = encoded.bytes[batch.tiles.clone()]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| u32::from_ne_bytes(*chunk))
            .collect();
        (0..batch.tile_count as usize)
            .map(|tile| {
                let [packed, first, count] = words[tile * RECORD_WORDS..][..RECORD_WORDS] else {
                    unreachable!()
                };
                let entries = (0..count)
                    .map(|k| {
                        let word = words[(first + k / 2) as usize];
                        if k % 2 == 0 {
                            word & 0xffff
                        } else {
                            word >> 16
                        }
                    })
                    .collect();
                ((packed & 0xffff, packed >> 16), entries)
            })
            .collect()
    }

    fn tiles(encoded: &Encoded<'_>, batch: usize) -> Vec<(u32, u32)> {
        lists(encoded, batch)
            .into_iter()
            .map(|(tile, _)| tile)
            .collect()
    }

    fn command_count(encoded: &Encoded<'_>, batch: usize) -> usize {
        encoded.batches[batch].commands.len() / COMMAND_BYTES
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
            command_count(&encoded, 0),
            2,
            "the disjoint scissor is dropped"
        );
        assert_eq!(rect(&encoded, 0, 0), [4, 4, 10, 14]);
        assert_eq!(rect(&encoded, 0, 1), [10, 4, 24, 14]);
        assert_eq!(
            lists(&encoded, 0),
            vec![((0, 0), vec![0, 1]), ((1, 0), vec![1])]
        );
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
    fn untextured_commands_share_one_batch_with_aligned_segments() {
        let draws: Vec<_> = (0..BATCH_TEXTURES + 3)
            .map(|_| solid([0.0, 0.0, 1.0, 1.0], vec![[0, 0, 1, 1]], (40, 40)))
            .collect();
        let encoded = encode(&draws, 40, 40, 256).unwrap();
        assert_eq!(encoded.batches.len(), 1);
        let batch = &encoded.batches[0];
        assert_eq!(batch.commands.start % 256, 0);
        assert_eq!(batch.tiles.start % 256, 0);
        assert!(batch.textures.is_empty());
        let expected: Vec<u32> = (0..u32::try_from(BATCH_TEXTURES).unwrap() + 3).collect();
        assert_eq!(lists(&encoded, 0), vec![((0, 0), expected)]);
    }

    #[test]
    fn texture_slots_are_shared_until_the_sampler_array_is_full() {
        let keys = [
            Some(1),
            None,
            Some(2),
            Some(1),
            Some(3),
            Some(2),
            Some(4),
            Some(1),
        ];
        let (slots, firsts) = assign_slots(keys.into_iter(), 3);
        assert_eq!(
            slots,
            vec![Some(0), None, Some(1), Some(0), Some(2), Some(1)],
            "the fourth distinct texture starts the next batch"
        );
        assert_eq!(firsts, vec![0, 2, 4]);
    }

    #[test]
    fn opaque_rectangles_drop_earlier_commands_from_the_tiles_they_cover() {
        let translucent = |rect, size| {
            let mut draw = solid(rect, vec![[0, 0, 40, 40]], size);
            if let Draw::Quad { color, .. } = &mut draw {
                *color = [0.25, 0.25, 0.25, 0.5];
            }
            draw
        };
        let draws = [
            translucent([0.0, 0.0, 40.0, 40.0], (40, 40)),
            // Reaches the right edge, so it covers the partial third column as well.
            solid([16.0, 0.0, 24.0, 40.0], vec![[0, 0, 40, 40]], (40, 40)),
            translucent([0.0, 0.0, 20.0, 20.0], (40, 40)),
        ];
        let encoded = encode(&draws, 40, 40, 16).unwrap();
        assert_eq!(
            lists(&encoded, 0),
            vec![
                ((0, 0), vec![0, 2]),
                ((1, 0), vec![1, 2]),
                ((2, 0), vec![1]),
                ((0, 1), vec![0, 2]),
                ((1, 1), vec![1, 2]),
                ((2, 1), vec![1]),
                ((0, 2), vec![0]),
                ((1, 2), vec![1]),
                ((2, 2), vec![1]),
            ]
        );
    }

    #[test]
    fn clears_hide_everything_beneath_them() {
        let draws = [
            solid([0.0, 0.0, 32.0, 16.0], vec![[0, 0, 32, 16]], (32, 16)),
            Draw::Clear {
                color: [0.0; 4],
                scissor: [0, 0, 16, 16],
            },
        ];
        let encoded = encode(&draws, 32, 16, 16).unwrap();
        assert_eq!(
            lists(&encoded, 0),
            vec![((0, 0), vec![1]), ((1, 0), vec![0])]
        );
    }

    #[test]
    fn tiles_inside_a_rectangle_include_edge_tiles_it_reaches() {
        let grid = Grid::new(40, 40).unwrap();
        let inside = |rect| grid.inside(rect).collect::<Vec<_>>();
        assert_eq!(inside([16, 0, 40, 40]), vec![1, 2, 4, 5, 7, 8]);
        assert_eq!(inside([16, 0, 39, 40]), vec![1, 4, 7]);
        assert_eq!(inside([1, 0, 40, 16]), vec![1, 2]);
        assert_eq!(inside([0, 0, 15, 40]), Vec::<usize>::new());
        assert_eq!(
            grid.touched([15, 15, 17, 17]).collect::<Vec<_>>(),
            vec![0, 1, 3, 4]
        );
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
