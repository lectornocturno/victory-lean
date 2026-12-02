//! Direct draws, rectangle lists, dispatches and mesh dispatches.

use super::*;

// ---------------------------------------------------------------- settings

/// The twelve programs of the title's per-frame compute chain that hangs the
/// card with translation on (digest section 23: run s28c-d5 left them out and
/// ran 600 s clean; every card-stuck report named this chain).
pub(super) const HANG_CHAIN: [&str; 12] = [
    "17af15c4015cb4b6", "24317e785c8688e3", "4fb416369fc50b6e", "55679a0547649d0b",
    "91b10a73e48b2192", "b83629b90cd2b7bc", "c1488f485ad606fb", "89d08e561897d4e5",
    "9209777e8face9dd", "42f717f1b4d18e94", "1c4b3c0547e3e6fa", "fdd56d97a806bcca",
];

/// `VICTORY_HANG_CHAIN_OFF=1` (off by default) leaves out every dispatch of
/// the twelve programs above, so translation-on runs are stable while the
/// hang is found. shortcut: the chain's work is not done at all (ledger:
/// until the hang session names the dispatch). Counted on the translate line
/// as `hang-chain dispatches`.
fn hang_chain_off() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_HANG_CHAIN_OFF").is_ok_and(|v| v == "1"))
}

/// Whether `p` is one of the chain's programs and the chain is left out.
pub(super) fn hang_chain(p: &PipelineInfo) -> bool {
    hang_chain_off() && HANG_CHAIN.iter().any(|h| p.name.contains(h))
}

/// The bytes between view slots of the host's view heaps.
fn view_step(device: &ID3D12Device) -> u32 {
    static STEP: OnceLock<u32> = OnceLock::new();
    // (The device the host heaps are made on.)
    let device = crate::descriptor::device().unwrap_or(device);
    // SAFETY: a plain query.
    *STEP.get_or_init(|| unsafe { device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) })
}

/// The title's description of the texture the view in slot `handle` shows
/// (of its resource object, or the one a placed view carries); `None` for
/// anything else.
fn texture_desc(handle: u64) -> Option<crate::resource::sizes::ResourceDesc> {
    use crate::descriptor::View;
    let d = match crate::descriptor::view(handle)? {
        View::Shader(r, _) | View::Unordered(r, _, _) => crate::resource::of(crate::resource::ResourceRef(r))?.desc,
        View::Placed(_, resource, _) => crate::texture::desc::from_words(&resource),
        _ => return None,
    };
    (d.dimension != crate::resource::sizes::BUFFER).then_some(d)
}

impl Recorder {
    pub(super) fn draw(&mut self, indexed: bool, w: &[u64]) {
        let word = |i: usize| w.get(i).copied().unwrap_or(0);
        let Some((l, p)) = self.prepare(false, false, None) else { return };
        // Rectangles without the pipeline's rectangle stage. shortcut: left
        // out, counted on `rects` (ledger, 2.8c): the CPU expansion
        // ([`Self::rectangles`]) reads the vertices when the list is closed,
        // not when it is submitted, so a list sent again with new vertices
        // would draw old ones; it moves to submission before it is used.
        if !p.mesh && !indexed && self.t.topology == RECTANGLES && !p.rects {
            count(C::Rects, 1);
            once!(pipeline = p.name, "translate: a rectangle list without the rectangle stage is left out (counted; CPU expansion is off until it reads at submission)");
            return;
        }
        let expand = false;
        if !self.graphics(&l, &p, indexed, expand) {
            return;
        }
        let (mut n, mut first) = (word(0) as u32, word(2) as u32);
        if expand {
            if !self.rectangles(&l, &p, first, n) {
                return;
            }
            (n, first) = (n / 3 * 6, 0);
        }
        // SAFETY: an open list with everything set.
        unsafe {
            if indexed {
                l.DrawIndexedInstanced(n, word(1) as u32, first, word(3) as i64 as i32, word(4) as u32);
            } else {
                l.DrawInstanced(n, word(1) as u32, first, word(3) as u32);
            }
        }
        self.commit();
        count(C::Draws, 1);
    }

    /// Binds vertex buffers holding the rectangles of the `n` vertices from
    /// `first` on as triangles (`primitive::expand_rects`), expanded now from
    /// title memory into upload memory (mirrored; it goes up with the
    /// batch's harvest). Refused, loudly, where a list writes the vertices
    /// on the card: title memory may not hold the card's bytes yet.
    pub(super) fn rectangles(&mut self, l: &ID3D12GraphicsCommandList, p: &PipelineInfo, first: u32, n: u32) -> bool {
        let rects = u64::from(n / 3);
        if rects == 0 {
            return false;
        }
        for slot in 0..32u32 {
            let elements: Vec<(u32, u32)> =
                p.inputs.iter().filter(|e| e.slot == slot && !e.per_instance).map(|e| (e.offset, e.format)).collect();
            if elements.is_empty() {
                continue;
            }
            let v = self.t.vertex[slot as usize];
            let stride = u64::from(v.stride);
            let from = v.address + u64::from(first) * stride;
            let bytes = rects * 3 * stride;
            if v.address == 0 || stride == 0 || u64::from(first) * stride + bytes > u64::from(v.size) {
                count(C::Rects, 1);
                once!(slot, "translate: rectangle vertices outside their buffer: the draw is left out");
                return false;
            }
            if crate::memory::card_written(from, bytes) {
                count(C::RectsCardWritten, 1);
                static SAID: AtomicU64 = AtomicU64::new(0);
                if SAID.fetch_add(1, Relaxed) < 8 {
                    tracing::error!(
                        pipeline = p.name,
                        "translate: rectangle vertices the card writes cannot be expanded on the CPU: the draw is left out (first 8 said, all counted)"
                    );
                }
                return false;
            }
            let mut src = vec![0u8; bytes as usize];
            crate::memory::read_title(from, &mut src);
            let out = rects * 6 * stride;
            let Some(at) = crate::memory::allocate_upload(out, 256) else {
                count(C::Rects, 1);
                once!("translate: no upload memory for expanded rectangles: the draw is left out");
                return false;
            };
            self.kept.push(Box::new(Upload(at, out)));
            // SAFETY: upload memory of ours, `out` bytes, written only here.
            let dst = unsafe { std::slice::from_raw_parts_mut(at as *mut u8, out as usize) };
            crate::primitive::expand_rects(&src, dst, stride as usize, &elements);
            let Some((gpu, len)) = self.mirror(at, out, crate::memory::asks::Asker::Rects) else {
                count(C::Unmirrored, 1);
                once!("translate: upload memory is not mirrored: expanded rectangles are left out");
                return false;
            };
            let view = D3D12_VERTEX_BUFFER_VIEW { BufferLocation: gpu, SizeInBytes: len as u32, StrideInBytes: v.stride };
            // SAFETY: an open list; the view is in the mirror.
            unsafe { l.IASetVertexBuffers(slot, Some(&[view])) };
        }
        count(C::RectsExpanded, 1);
        true
    }

    pub(super) fn dispatch(&mut self, x: u32, y: u32, z: u32, flags: u32) {
        let threads = flags & THREAD_DIMENSIONS != 0;
        let threads_x = threads.then_some(x);
        let Some((l, p)) = self.prepare(true, false, threads_x) else { return };
        if hang_chain(&p) {
            count(C::HangChain, 1);
            once!(pipeline = p.name, "translate: VICTORY_HANG_CHAIN_OFF: a dispatch of the hanging compute chain is left out");
            return;
        }
        let size = threads.then(|| p.stages.first().and_then(|s| s.translated().threads)).flatten();
        if threads && size.is_none() {
            count(C::WrongKind, 1);
            once!(pipeline = p.name, "translate: a dispatch counted in threads of a program whose group size is unknown is left out");
            return;
        }
        let [x, y, z] = size.map_or([x, y, z], |s| [x.div_ceil(s[0].max(1)), y.div_ceil(s[1].max(1)), z.div_ceil(s[2].max(1))]);
        if x > 65_535 || y > 65_535 || z > 65_535 {
            once!(x, y, z, "translate: a dispatch of more groups than the host takes: cut to 65,535");
        }
        #[cfg(feature = "diagnostics")]
        if crate::list::probe::on() && HANG_CHAIN.iter().any(|h| p.name.contains(h)) {
            self.probe(&p, [x, y, z], threads_x);
        }
        #[cfg(feature = "diagnostics")]
        let mark = {
            self.marks.1 += 1;
            crate::list::marks::before(&self.device, &l, self.marks.0, self.marks.1, &p.name, [x, y, z])
        };
        // SAFETY: an open list with everything set (the host takes 65,535).
        unsafe { l.Dispatch(x.min(65_535), y.min(65_535), z.min(65_535)) };
        #[cfg(feature = "diagnostics")]
        crate::list::marks::after(&l, mark);
        self.commit();
        count(C::Dispatches, 1);
        // The ambient stand-in after the programs it follows (C6): its
        // passes set their own root signature and pipeline, so the title's
        // are set again at the next draw or dispatch.
        if let Some(role) = p.stages.first().and_then(|s| s.shader.ambient)
            && self.ambient(&l, &p, role)
        {
            self.set.signatures[1] = 0;
            self.set.pso = 0;
        }
    }

    /// The ambient stand-in after a dispatch of `p`, a program of `role`
    /// (C6; the old core's `draw.rs` `ambient`). Its views are host views of
    /// the title's own slots (at their host slots: D2's fold), so nothing is
    /// made: the two slots are looked up and their textures'
    /// descriptions checked, once per such dispatch at translation (three
    /// programs, a few dispatches a frame). Whether it recorded anything.
    pub(super) fn ambient(&self, l: &ID3D12GraphicsCommandList, p: &PipelineInfo, role: crate::ambient::Role) -> bool {
        use crate::ambient::{AIR, COUNTS, DEPTH, LIGHT, RADIANCE, Role, Views, image_ok};
        use victory_shader::ResourceType;
        let Some(t) = p.stages.first().map(|s| s.translated()) else {
            return false;
        };
        let entry = |kind: ResourceType, (slot, offset): (u8, u32)| {
            t.used.iter().find(|u| {
                u.kind == kind && u.root == RootType::Table && (u.slot, u.table_offset_dwords) == (slot, offset)
            })?;
            let Root::Table(table) = self.t.root(true, slot) else {
                return None;
            };
            let handle = table + u64::from(offset) * 4;
            let desc = texture_desc(handle)?;
            let at = crate::descriptor::slot_of(crate::descriptor::GpuHandle(handle))?;
            // (Only a heap the list set: a slot past the table's heap would
            // name another.)
            if !self.t.heaps.contains(&(at.heap as u64)) {
                return None;
            }
            let (heap, _) = crate::descriptor::host_heap(at.heap)?;
            // SAFETY: plain queries on a live heap and the device.
            let (start, count) = unsafe { (heap.GetGPUDescriptorHandleForHeapStart().ptr, heap.GetDesc().NumDescriptors) };
            // (A title slot with no host slot, past the host's cap or in a
            // hole of the fold, reads the null slot, the heap's last: no view
            // of the image there.)
            let index = crate::descriptor::host_slot(at.heap, at.index)?;
            if index >= count.saturating_sub(1) {
                return None;
            }
            Some((desc, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: start + u64::from(index) * u64::from(view_step(&self.device)) }))
        };
        let at = match role {
            Role::Resolve => LIGHT,
            Role::Radiance => RADIANCE,
            Role::Air => AIR,
        };
        let image = entry(ResourceType::Uav, at);
        let depth = match role {
            Role::Resolve => entry(ResourceType::Srv, DEPTH),
            Role::Radiance | Role::Air => image,
        };
        let (Some((of, image)), Some((seen, depth))) = (image, depth) else {
            COUNTS[3].fetch_add(1, Relaxed);
            once!(?role, "ambient stand-in: not for this dispatch: other tables (counted)");
            return false;
        };
        if !image_ok(role, &of, &seen) {
            COUNTS[3].fetch_add(1, Relaxed);
            once!(?role, format = of.format, "ambient stand-in: not for this dispatch: another image (counted)");
            return false;
        }
        crate::ambient::after(
            l,
            role,
            &Views { image, depth, size: [of.width as u32, of.height], slices: u32::from(of.depth_or_array_size) },
        )
    }

    /// Chain probe (C9, diagnostics): this dispatch's root constants and
    /// the buffers it reads or writes, kept for the card-stuck report.
    #[cfg(feature = "diagnostics")]
    pub(super) fn probe(&self, p: &PipelineInfo, groups: [u32; 3], threads_x: Option<u32>) {
        use crate::list::probe::{Probe, note, view};
        let mut constants = Vec::new();
        let mut views = Vec::new();
        for stage in &p.stages {
            let tr = stage.translated();
            if let Some((_, dwords)) = stage.user_data {
                let mut values = vec![0u32; dwords as usize];
                for u in &tr.host.user_data {
                    if let Some(v) = values.get_mut(u.index as usize) {
                        *v = self.user_word(true, u, threads_x);
                    }
                }
                constants.extend(values);
            }
            let roots = [("cbv", &stage.root_cbvs), ("srv", &stage.root_srvs), ("uav", &stage.root_uavs)];
            for (kind, slots) in roots {
                for &(slot, _) in slots.iter() {
                    if let Root::View(address) = self.t.root(true, slot) {
                        views.push(view(kind, u32::from(slot), *address, 0));
                    }
                }
            }
            for group in &tr.tables.groups {
                let Root::Table(table) = self.t.root(true, group.slot) else { continue };
                for u in &group.entries {
                    let kind = match u.kind {
                        victory_shader::ResourceType::Uav => "t-uav",
                        victory_shader::ResourceType::Srv => "t-srv",
                        victory_shader::ResourceType::Cbv => "t-cbv",
                        _ => continue,
                    };
                    let handle = *table + u64::from(u.table_offset_dwords) * 4;
                    if let Some((address, bytes, _)) = crate::descriptor::buffer_view(handle) {
                        views.push(view(kind, u.table_offset_dwords, address, bytes));
                    }
                }
            }
        }
        note(Probe {
            list: self.list_id,
            recording: self.marks.0,
            index: self.marks.1 + 1,
            program: p.name.clone(),
            groups,
            frame: crate::frame::current(),
            constants,
            views,
        });
    }

    pub(super) fn dispatch_mesh(&mut self, x: u32, y: u32, z: u32) {
        let Some((l, p)) = self.prepare(false, true, None) else { return };
        if !self.graphics(&l, &p, false, false) {
            return;
        }
        let Ok(l6) = l.cast::<ID3D12GraphicsCommandList6>() else { return };
        // SAFETY: an open list with everything set (the host takes 65,535).
        // (The host takes 65,535 groups a dimension and 2^22 in all.)
        let (x, y, z) = (x.clamp(1, 65_535), y.clamp(1, 65_535), z.clamp(1, 65_535));
        let x = x.min(((1u64 << 22) / (u64::from(y) * u64::from(z))).max(1) as u32);
        let y = if u64::from(x) * u64::from(y) * u64::from(z) > 1 << 22 { ((1u64 << 22) / u64::from(z)).max(1) as u32 } else { y };
        let z = if u64::from(x) * u64::from(y) * u64::from(z) > 1 << 22 { 1 } else { z };
        unsafe { l6.DispatchMesh(x, y, z) };
        self.commit();
        count(C::Draws, 1);
    }
}
