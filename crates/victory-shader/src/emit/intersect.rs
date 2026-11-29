//! The console's ray-tracing node test, `image_bvh_intersect_ray` and
//! `image_bvh64_intersect_ray`, as inline DXIL: the host has no instruction
//! that tests one ray against one node of the title's own structures.
//!
//! Every node test answers "no hit" and reads nothing: a box node enters no
//! child, any other node is missed, as in a scene with nothing in it. The
//! title's structure builder does not run in the layer, and the title's
//! ray-traced passes run all the same: a test that read its node would read
//! whatever bytes lie where a structure would be, in a walk the title bounds
//! at 65,535 steps a wave, and what came back would not be the scene but
//! differ from launch to launch. With no hit every ray leaves at its first
//! test, shadow rays find no occluder, and the answer is the same in every
//! run. (The idea is fork pull request #994's, which asks a host word at
//! run time; here it is a translation.)

use super::{Bin, Fields, Inst, Lower, Operand, Reg, Why, pred};
use crate::bvh;
use crate::resource::BvhNodes;

impl<'a> Lower<'a> {
    /// `image_bvh_intersect_ray` and `image_bvh64_intersect_ray`.
    pub(super) fn bvh(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Image {
            data,
            addr,
            dmask,
            a16,
            d16,
            tfe,
            lwe,
            ..
        } = &inst.fields
        else {
            unreachable!()
        };
        if *a16 || *d16 || *tfe || *lwe || *dmask != 0xf {
            return Err("a ray-tracing node test with 16-bit operands or a partial result");
        }
        let wide = inst.name() == "image_bvh64_intersect_ray";
        // Operand VGPRs in order: the node pointer (two dwords in the
        // 64-bit form), the ray's extent, origin, direction and inverse
        // direction.
        let mut regs = Vec::new();
        for a in addr {
            if let Operand::Vector { reg, dwords } = *a {
                regs.extend((0..dwords).map(|k| reg + k));
            }
        }
        if regs.len() != if wide { 12 } else { 11 } {
            return Err("a ray-tracing node test's operands");
        }
        let Operand::Vector { reg: dst, .. } = *data else {
            return Err("a ray-tracing node test's result");
        };
        let site = (b, i);
        let nodes = self
            .x
            .res
            .bvh
            .iter()
            .find(|n| n.0 == site)
            .map(|n| n.1)
            .ok_or("an untracked ray-tracing structure")?;
        let barycentrics = match nodes {
            BvhNodes::Resource => true,
            BvhNodes::Memory { word3 } => word3 & bvh::RETURN_BARYCENTRICS != 0,
        };
        if !barycentrics {
            // Mode 0 returns a triangle id and a hit status in the last two
            // dwords; no program of the title asks for it.
            return Err("a ray-tracing structure that returns triangle ids");
        }
        let guard = self.guard(b, i)?;
        let mut x = Vec::with_capacity(regs.len());
        for &r in &regs {
            let v = inst.read(Reg::V(r)).ok_or("an unread operand")?;
            x.push(self.i32_of(v)?);
        }
        let pointer = x[0];
        // The ray's extent, origin, direction and inverse direction as
        // floats: unused, but the translations have always carried these
        // casts, and a change of them would be a new translation of every
        // program with a node test.
        for &v in &x[1 + usize::from(wide)..] {
            self.as_float(v);
        }
        // A box enters no child (`NONE` in every dword), anything else is
        // missed.
        let c = self.cur;
        let (k4, k6) = (self.s.m.i32(4), self.s.m.i32(6));
        let pair = self.s.m.bin(c, Bin::And, pointer, k6);
        let is_box = self.s.m.cmp(c, pred::EQ, pair, k4);
        let none = self.s.m.i32(bvh::NONE);
        for (k, miss) in bvh::MISS.into_iter().enumerate() {
            let miss = self.s.m.i32(miss.to_bits());
            let r = self.s.m.select(c, is_box, none, miss);
            self.write(inst, Reg::V(dst + k as u8), r, guard);
        }
        Ok(())
    }
}
