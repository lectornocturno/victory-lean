//! The console GPU's ray-tracing node test, `image_bvh_intersect_ray` and
//! `image_bvh64_intersect_ray`: what of it the translation uses. The
//! instruction tests one ray against one 64-byte node of a bounding volume
//! hierarchy and returns four dwords; here every test answers "no hit"
//! (`emit/intersect.rs`).
//!
//! A node pointer's low three bits are the node's kind: 4 and 5 are box
//! nodes (16- and 32-bit floats), 0-3 a triangle of a triangle node, 6 and
//! 7 an instance and a procedural primitive. A box node returns the
//! pointers of the children the ray enters, [`NONE`] for the rest; a
//! triangle returns the hit distance's numerator, its denominator and the
//! numerators of two barycentrics, [`MISS`] when the ray misses it. The
//! formats and descriptor bits are those of the public software emulation
//! of this instruction in the open-source Vulkan driver for this GPU family.

/// The result dword for a box the ray misses, or a child that is not there.
pub const NONE: u32 = 0xffff_ffff;

/// Descriptor dword 3: triangles return the numerators of I and J (clear:
/// a triangle id and a hit status, which nothing here produces).
pub const RETURN_BARYCENTRICS: u32 = 1 << 24;
/// Descriptor dword 3, bits 31:28: the descriptor's type, a ray-tracing
/// structure.
pub const DESCRIPTOR_TYPE: u32 = 8;

/// What a triangle the ray misses returns.
pub const MISS: [f32; 4] = [f32::INFINITY, 1.0, 0.0, 0.0];
