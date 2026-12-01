//! Title state the list sets (pipeline, roots, constants, views, fixed
//! state, vertex/index views, targets): kept in [`Title`] and bound at the
//! next draw or dispatch ([`super::bind`]). Nothing is recorded here.

use super::*;

impl Recorder {
    /// The state-setting calls, and every call the list does not record
    /// (queries are answered at the landing; upload memory is mirrored).
    pub(super) fn state(&mut self, o: u64, w: &[u64]) {
        let word = |i: usize| w.get(i).copied().unwrap_or(0);
        match o {
            op::RESET | op::SET_PIPELINE => {
                self.t.pipeline = word(1);
                if o == op::RESET {
                    // A reset starts the title's state afresh (D3D12).
                    let pipeline = self.t.pipeline;
                    self.t = Title { pipeline, topology: u32::MAX, ..Title::default() };
                    self.set = Set::default();
                    self.ind.batching.close();
                }
            }
            op::TOPOLOGY => self.t.topology = word(0) as u32,
            op::STENCIL_REF => {
                self.t.stencil = Some(word(0) as u32);
                self.set.fixed = false;
            }
            op::DEPTH_BOUNDS => {
                self.t.depth_bounds = Some((f32::from_bits(word(0) as u32), f32::from_bits(word(1) as u32)));
                self.set.fixed = false;
            }
            op::COMPUTE_ROOT | op::GRAPHICS_ROOT => {
                let k = usize::from(o == op::COMPUTE_ROOT);
                if self.t.signatures[k] != word(0) {
                    self.t.signatures[k] = word(0);
                    self.t.roots[k].clear();
                }
            }
            op::COMPUTE_TABLE | op::GRAPHICS_TABLE => self.t.set(o == op::COMPUTE_TABLE, word(0) as u32, Root::Table(word(1))),
            op::COMPUTE_CONSTANT | op::GRAPHICS_CONSTANT => {
                let compute = o == op::COMPUTE_CONSTANT;
                let (slot, value, offset) = (word(0) as u32, word(1) as u32, word(2) as usize);
                // (A root signature holds 64 dwords.)
                if offset >= 64 {
                    return;
                }
                let mut c = match self.t.root(compute, slot as u8) {
                    Root::Constants(c) => c.clone(),
                    _ => Vec::new(),
                };
                if c.len() <= offset {
                    c.resize(offset + 1, 0);
                }
                c[offset] = value;
                self.t.set(compute, slot, Root::Constants(c));
            }
            op::COMPUTE_CONSTANTS | op::GRAPHICS_CONSTANTS => {
                let compute = o == op::COMPUTE_CONSTANTS;
                let (slot, offset, n) = (word(0) as u32, (word(0) >> 32) as usize, word(1) as usize);
                if offset + n > 64 {
                    return;
                }
                let values: Vec<u32> = (0..n).map(|i| (word(2 + i / 2) >> (32 * (i % 2))) as u32).collect();
                let mut c = match self.t.root(compute, slot as u8) {
                    Root::Constants(c) => c.clone(),
                    _ => Vec::new(),
                };
                if c.len() < offset + n {
                    c.resize(offset + n, 0);
                }
                c[offset..offset + n].copy_from_slice(&values);
                self.t.set(compute, slot, Root::Constants(c));
            }
            op::COMPUTE_CBV | op::COMPUTE_SRV | op::COMPUTE_UAV => self.t.set(true, word(0) as u32, Root::View(word(1))),
            op::GRAPHICS_CBV | op::GRAPHICS_SRV | op::GRAPHICS_UAV => self.t.set(false, word(0) as u32, Root::View(word(1))),
            op::HEAPS => self.t.heaps = w.iter().copied().filter(|&s| s != 0).collect(),
            op::VIEWPORTS => {
                let n = (word(0) as usize).min(16);
                let f = floats(w.get(1..).unwrap_or(&[]), n * 6);
                self.t.viewports = f
                    .chunks_exact(6)
                    .map(|v| D3D12_VIEWPORT { TopLeftX: v[0], TopLeftY: v[1], Width: v[2], Height: v[3], MinDepth: v[4], MaxDepth: v[5] })
                    .collect();
                self.set.fixed = false;
            }
            op::SCISSORS => {
                self.t.scissors = rects(w.get(1..).unwrap_or(&[]), (word(0) as usize).min(16));
                self.set.fixed = false;
            }
            op::BLEND_FACTOR => {
                self.t.blend = (word(0) != 0).then(|| {
                    let f = floats(w.get(1..).unwrap_or(&[]), 4);
                    [f[0], f[1], f[2], f[3]]
                });
                self.set.fixed = false;
            }
            op::INDEX_BUFFER => {
                self.t.index = if word(0) != 0 {
                    IndexView { address: word(1), size: word(2) as u32, format: (word(2) >> 32) as u32 }
                } else {
                    IndexView::default()
                };
            }
            op::VERTEX_BUFFERS => {
                let (start, n, given) = (word(0) as u32 as usize, (word(0) >> 32) as usize, word(1) != 0);
                for i in 0..n {
                    let Some(v) = self.t.vertex.get_mut(start + i) else { break };
                    *v = if given {
                        VertexView { address: word(2 + i * 2), size: word(3 + i * 2) as u32, stride: (word(3 + i * 2) >> 32) as u32 }
                    } else {
                        VertexView::default()
                    };
                }
            }
            op::TARGETS => {
                let (n, present, has_depth) = (word(0) as usize, word(1), word(2) != 0);
                let records = w.get(3..).unwrap_or(&[]);
                self.t.targets = (0..n)
                    .map(|i| if present & 1 << i != 0 { TargetRecord::parse(records.get(i * 5..).unwrap_or(&[])) } else { TargetRecord::default() })
                    .collect();
                self.t.depth = has_depth.then(|| TargetRecord::parse(records.get(n * 5..).unwrap_or(&[])));
                self.set.targets = false;
                self.bound.clear();
            }
            // Queries are answered at the landing; upload memory is mirrored.
            _ => {}
        }
    }
}
