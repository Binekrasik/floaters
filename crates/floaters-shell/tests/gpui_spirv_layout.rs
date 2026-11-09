//! Keeps GPUI's Vulkan shaders within `VUID-StandaloneSpirv-None-10684`.
//!
//! Vulkan forbids `Offset`, `ArrayStride` and `MatrixStride` on types reachable from a pointer in
//! memory that has no host-visible layout. This test compiles the WGSL GPUI ships with the same
//! Naga version wgpu uses and inspects the resulting SPIR-V, so it needs no GPU or validation
//! layer. The vendored Naga and `gpui_ce_render` patches in `vendor/` are what make it pass.

use std::collections::{HashMap, HashSet};

use gpui_render::artifacts::{BASE_WGSL, SUBPIXEL_DUAL_SOURCE_WGSL};
use naga::back::spv;
use naga::valid::{Capabilities, ValidationFlags, Validator};

const OP_TYPE_ARRAY: u32 = 28;
const OP_TYPE_RUNTIME_ARRAY: u32 = 29;
const OP_TYPE_STRUCT: u32 = 30;
const OP_TYPE_POINTER: u32 = 32;
const OP_DECORATE: u32 = 71;
const OP_MEMBER_DECORATE: u32 = 72;

const DECORATION_ARRAY_STRIDE: u32 = 6;
const DECORATION_MATRIX_STRIDE: u32 = 7;
const DECORATION_OFFSET: u32 = 35;

const STORAGE_WORKGROUP: u32 = 4;
const STORAGE_PRIVATE: u32 = 6;
const STORAGE_FUNCTION: u32 = 7;

const SPIRV_HEADER_WORDS: usize = 5;

fn compile(source: &str) -> Vec<u32> {
    let module = naga::front::wgsl::parse_str(source).expect("GPUI WGSL parses");
    let info = Validator::new(ValidationFlags::all(), Capabilities::all())
        .validate(&module)
        .expect("GPUI WGSL validates");
    let options = spv::Options {
        lang_version: (1, 6),
        ..Default::default()
    };
    spv::write_vec(&module, &info, &options, None).expect("GPUI WGSL compiles to SPIR-V")
}

/// Returns the ids of pointers into layout-free memory whose pointee carries a layout decoration.
fn pointers_with_explicit_layout(words: &[u32]) -> Vec<u32> {
    let mut laid_out = HashSet::new();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut pointers = Vec::new();

    let mut rest = &words[SPIRV_HEADER_WORDS..];
    while let Some(&first) = rest.first() {
        let count = (first >> 16) as usize;
        assert!(count > 0 && count <= rest.len(), "malformed SPIR-V");
        let (instruction, tail) = rest.split_at(count);
        rest = tail;
        let operands = &instruction[1..];
        match first & 0xffff {
            OP_DECORATE if operands[1] == DECORATION_ARRAY_STRIDE => {
                laid_out.insert(operands[0]);
            }
            OP_MEMBER_DECORATE
                if matches!(operands[2], DECORATION_OFFSET | DECORATION_MATRIX_STRIDE) =>
            {
                laid_out.insert(operands[0]);
            }
            OP_TYPE_ARRAY | OP_TYPE_RUNTIME_ARRAY => {
                children.insert(operands[0], vec![operands[1]]);
            }
            OP_TYPE_STRUCT => {
                children.insert(operands[0], operands[1..].to_vec());
            }
            OP_TYPE_POINTER
                if matches!(
                    operands[1],
                    STORAGE_WORKGROUP | STORAGE_PRIVATE | STORAGE_FUNCTION
                ) =>
            {
                pointers.push((operands[0], operands[2]));
            }
            _ => {}
        }
    }

    let reaches_layout = |pointee: u32| {
        let mut pending = vec![pointee];
        let mut seen = HashSet::new();
        while let Some(id) = pending.pop() {
            if laid_out.contains(&id) {
                return true;
            }
            if seen.insert(id) {
                pending.extend(children.get(&id).into_iter().flatten());
            }
        }
        false
    };
    pointers
        .into_iter()
        .filter(|&(_, pointee)| reaches_layout(pointee))
        .map(|(pointer, _)| pointer)
        .collect()
}

#[test]
fn gpui_shaders_have_no_layout_on_local_memory() {
    for (name, source) in [("base", BASE_WGSL), ("subpixel", SUBPIXEL_DUAL_SOURCE_WGSL)] {
        let offending = pointers_with_explicit_layout(&compile(source));
        assert!(
            offending.is_empty(),
            "{name}: {} pointer types into local memory reach layout decorations",
            offending.len()
        );
    }
}
