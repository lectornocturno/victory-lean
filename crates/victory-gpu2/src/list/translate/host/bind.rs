//! Binding for a draw or dispatch: heaps, root signature, pipeline, root
//! constants and views (mirror addresses), and the draw state besides the
//! pipeline's ([`Recorder::graphics`], [`Recorder::fixed`]).

use super::*;


/// The most of a root view that is bound and, when written, read back:
/// `VICTORY_ROOT_VIEW_MB`, default 1 MiB (T3; 16 before, which broke the
/// character at the house: N1's run t9, digest 55; every run line since
/// speed check 1 has used 1). shortcut: a root view has no size (the
/// console's has none either); it reaches to the end of its region, capped
/// here.
fn root_view_cap() -> u64 {
    static CAP: OnceLock<u64> = OnceLock::new();
    *CAP.get_or_init(|| std::env::var("VICTORY_ROOT_VIEW_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(1u64) << 20)
}

/// The most of a root UAV taken as written (told to the spine and read
/// back): `VICTORY_ROOT_WRITE_MB`, default 1 MiB (taken overnight, for the
/// PM to confirm; the view is still bound to its region's end, capped by
/// [`root_view_cap`]). shortcut: a shader that writes past it through a root
/// view leaves "last sent" stale there.
fn root_write_cap() -> u64 {
    static CAP: OnceLock<u64> = OnceLock::new();
    *CAP.get_or_init(|| std::env::var("VICTORY_ROOT_WRITE_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(1u64) << 20)
}

/// Bytes of a root constant buffer that are bound (D3D12's limit).
const ROOT_CBV_BYTES: u64 = 64 << 10;

// ---------------------------------------------------------------- fallback heaps

/// One-slot heaps bound when the title's heap is not there yet (a root
/// signature that indexes heaps directly needs both set).
fn fallback(sampler: bool) -> Option<ID3D12DescriptorHeap> {
    static F: OnceLock<[Option<ID3D12DescriptorHeap>; 2]> = OnceLock::new();
    F.get_or_init(|| {
        let device = &crate::host::host().device;
        let make = |kind| -> Option<ID3D12DescriptorHeap> {
            // SAFETY: plain creation; the slot is left as the runtime makes it.
            unsafe {
                device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: 1,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
                    .ok()
            }
        };
        [make(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV), make(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER)]
    })[usize::from(sampler)]
        .clone()
}

impl Recorder {
    // ------------------------------------------------------------ binding

    /// Brings the open list up to date for a draw (`compute` false) or
    /// dispatch; the host pipeline, or None if it must not run (counted).
    pub(super) fn prepare(&mut self, compute: bool, mesh: bool, threads_x: Option<u32>) -> Option<(ID3D12GraphicsCommandList, Arc<PipelineInfo>)> {
        self.pending.clear();
        self.pending_how.clear();
        self.pending_stages = (0, 0);
        // shortcut: (carried over) the ray-tracing structure builder never
        // runs (the old core's rule, M3; ledger). Asked before its host pipeline, which
        // is never needed.
        if self.held.get(self.t.pipeline).is_some_and(|h| h.builder()) {
            count(C::Builder, 1);
            once!("translate: a dispatch of the ray-tracing structure builder is left out (it never runs, as in the old core)");
            return None;
        }
        let Some(p) = self.info(self.t.pipeline) else {
            count(C::NoPipeline, 1);
            once!("translate: a draw or dispatch without a host pipeline is left out (counted)");
            return None;
        };
        if p.compute != compute || (!compute && p.mesh != mesh) {
            count(C::WrongKind, 1);
            once!(compute, mesh, "translate: a draw or dispatch with another kind of pipeline is left out");
            return None;
        }
        let l = self.list()?;
        // (For the clamp batch's end at this draw's commit.)
        self.ind.compute = compute;
        self.ind.stores = p.stages.iter().any(|s| s.translated().stores);
        // Heaps first: a root signature that indexes heaps directly is set
        // after them.
        let mut view_heap = None;
        let mut view_start = None;
        let mut sampler_heap = None;
        let mut strides = None;
        let mut missing = false;
        for &start in &self.t.heaps {
            // A heap the title set that shaders cannot read (or that is gone):
            // its tables would index a heap of one slot.
            let Some((_, _, sampler)) = crate::descriptor::heap_of(start) else {
                missing = true;
                continue;
            };
            match crate::descriptor::host_heap(start as usize) {
                Some((heap, _)) if sampler => sampler_heap = Some(heap),
                Some((heap, s)) => {
                    view_heap = Some(heap);
                    view_start = Some(start);
                    strides = s;
                }
                // Not made yet (2.6 makes it at its first sync): shaders
                // would index a heap of one slot.
                None => missing = true,
            }
        }
        // A one-slot heap only where the title set none of that kind.
        // (Counted: its one slot is as the runtime makes it, so a shader
        // that indexes it reads an unwritten descriptor.)
        if view_heap.is_none() || sampler_heap.is_none() {
            count(C::FallbackHeap, 1);
        }
        let view_heap = view_heap.or_else(|| fallback(false));
        let sampler_heap = sampler_heap.or_else(|| fallback(true));
        let (false, Some(view_heap), Some(sampler_heap)) = (missing, view_heap, sampler_heap) else {
            count(C::NoHeap, 1);
            once!("translate: no host heap to bind: the draw is left out");
            return None;
        };
        // Every table a stage reads must lie in a heap the list set (its
        // offset is taken against that heap).
        for stage in &p.stages {
            for u in stage.translated().host.user_data.iter().filter(|u| u.root == RootType::Table) {
                if let Root::Table(handle) = self.t.root(compute, u.slot)
                    && !crate::descriptor::heap_of(*handle).is_some_and(|(start, _, _)| self.t.heaps.contains(&start))
                {
                    count(C::NoHeap, 1);
                    once!("translate: a descriptor table outside the heaps the list set: the draw is left out");
                    return None;
                }
            }
        }
        // Tables whose slots read null for want of a host slot, and tables
        // crossing a piece of the view heap's fold (D2's second alarm):
        // counted, once a draw (the ledger's heap-cap shortcut, D1's count).
        let mut null = false;
        for stage in &p.stages {
            for group in &stage.translated().tables.groups {
                let Root::Table(handle) = self.t.root(compute, group.slot) else { continue };
                let last = group.entries.iter().map(|u| u.table_offset_dwords).max().unwrap_or(0);
                null |= crate::descriptor::table_reads(*handle, last).0;
            }
        }
        if null {
            crate::descriptor::fold::null_table(compute);
        }
        let key = (view_heap.as_raw() as usize, sampler_heap.as_raw() as usize);
        if self.set.heaps != Some(key) {
            // SAFETY: an open list and shader-visible heaps, kept below.
            unsafe { l.SetDescriptorHeaps(&[Some(view_heap.clone()), Some(sampler_heap.clone())]) };
            self.set.heaps = Some(key);
            self.set.signatures = [0; 2];
            self.kept.push(Box::new(Keep(view_heap.clone())));
            self.kept.push(Box::new(Keep(sampler_heap.clone())));
        }
        let k = usize::from(compute);
        let root = p.root.as_raw() as usize;
        if self.set.signatures[k] != root {
            // SAFETY: an open list and a live root signature (the info is kept).
            unsafe {
                if compute {
                    l.SetComputeRootSignature(&p.root);
                } else {
                    l.SetGraphicsRootSignature(&p.root);
                }
            }
            self.set.signatures[k] = root;
        }
        if self.set.pso != p.pso.as_raw() as usize {
            // SAFETY: an open list and a live pipeline (the info is kept).
            unsafe { l.SetPipelineState(&p.pso) };
            self.set.pso = p.pso.as_raw() as usize;
        }
        if self.scope_on {
            for stage in &p.stages {
                self.scope_stage(compute, stage, &p.name);
            }
        }
        for stage in &p.stages {
            let tr = stage.translated();
            let stores = tr.stores;
            // Title memory by address (M3, the old core's rule,
            // `memory::address`): what its root arguments name is made ready
            // now; it binds the directory, the faults and the run's slot.
            let memory = if stage.root_srvs.iter().any(|&(slot, _)| slot == SLOT_MEMORY) || stage.root_uavs.iter().any(|&(slot, _)| slot == SLOT_FAULTS) {
                let base = view_start.and_then(|v| crate::descriptor::memory_base(v as usize));
                let Some(ready) = base.and_then(|base| self.memory_ready(compute, tr).map(|r| (r, base))) else {
                    count(C::Memory, 1);
                    once!(pipeline = p.name, "translate: a shader that reads title memory by address has no directory or no run in its heap: it is left out (counted)");
                    return None;
                };
                Some(ready)
            } else {
                None
            };
            self.memory_base = memory.map_or(0, |m| m.1);
            if stores && self.instr {
                self.pending_stages.0 += 1;
                self.pending_stages.1 += u64::from(tr.writes.unknown);
            }
            if let Some((param, dwords)) = stage.user_data {
                let mut values = vec![0u32; dwords as usize];
                for u in &tr.host.user_data {
                    let Some(v) = values.get_mut(u.index as usize) else { continue };
                    *v = self.user_word(compute, u, threads_x);
                }
                #[cfg(feature = "diagnostics")]
                if crate::list::probe::view_check_on() {
                    let chain = super::draw::HANG_CHAIN.iter().any(|h| p.name.contains(h));
                    for u in tr.host.user_data.iter().filter(|u| u.root == RootType::Other(victory_shader::emit::USER_VIEW_ADDRESS)) {
                        if let Root::Table(table) = self.t.root(compute, u.slot) {
                            let handle = table + u64::from(u.dword) * 4;
                            let address = crate::descriptor::buffer_view(handle).map(|(a, _, _)| a);
                            crate::list::probe::view_taken(self.list_id, self.marks.0, handle, address, chain, &p.name);
                        }
                    }
                }
                // SAFETY: an open list; `values` covers the parameter.
                unsafe {
                    if compute {
                        l.SetComputeRoot32BitConstants(param, dwords, values.as_ptr().cast(), 0);
                    } else {
                        l.SetGraphicsRoot32BitConstants(param, dwords, values.as_ptr().cast(), 0);
                    }
                }
            }
            for &(slot, param) in &stage.root_cbvs {
                let gpu = match self.t.root(compute, slot) {
                    Root::View(address) => self.mirror(*address, ROOT_CBV_BYTES, crate::memory::asks::Asker::Root).map(|(g, _)| g),
                    _ => None,
                };
                let Some(gpu) = gpu else {
                    count(C::Unmirrored, 1);
                    once!(slot, "translate: a root constant buffer that is not set or not mirrored: the draw is left out");
                    return None;
                };
                // SAFETY: an open list; the mirror lives as long as the process.
                unsafe {
                    if compute {
                        l.SetComputeRootConstantBufferView(param, gpu);
                    } else {
                        l.SetGraphicsRootConstantBufferView(param, gpu);
                    }
                }
            }
            for &(slot, param) in &stage.root_srvs {
                let gpu = if slot == SLOT_STRIDES || slot == SLOT_TABLE_STRIDES {
                    strides
                } else if slot == SLOT_MEMORY {
                    memory.map(|m| m.0.directory)
                } else {
                    match self.t.root(compute, slot) {
                        Root::View(address) => {
                            let bias = if biased(tr, slot) { address & 15 } else { 0 };
                            self.mirror(address - bias, root_view_cap(), crate::memory::asks::Asker::Root).map(|(g, _)| g)
                        }
                        _ => None,
                    }
                };
                let Some(gpu) = gpu else {
                    count(C::Unmirrored, 1);
                    once!(slot, "translate: a root SRV that is not set or not mirrored: the draw is left out");
                    return None;
                };
                // SAFETY: an open list; the mirror lives as long as the process.
                unsafe {
                    if compute {
                        l.SetComputeRootShaderResourceView(param, gpu);
                    } else {
                        l.SetGraphicsRootShaderResourceView(param, gpu);
                    }
                }
            }
            for &(slot, param) in &stage.root_uavs {
                // D2's third alarm: our own buffer, not title memory (no write set).
                if slot == SLOT_HEAP_GUARD {
                    let Some(gpu) = crate::descriptor::fold::guard_gpu() else {
                        count(C::Unmirrored, 1);
                        once!("translate: no view heap fold alarm buffer: the draw is left out");
                        return None;
                    };
                    // SAFETY: an open list; the buffer lives for good.
                    unsafe {
                        if compute {
                            l.SetComputeRootUnorderedAccessView(param, gpu);
                        } else {
                            l.SetGraphicsRootUnorderedAccessView(param, gpu);
                        }
                    }
                    continue;
                }
                if slot == SLOT_FAULTS {
                    // Ours: where shaders note the pages they found empty
                    // (not title memory: nothing to declare).
                    let Some(m) = memory else { return None };
                    // SAFETY: an open list; the buffer lives as long as the process.
                    unsafe {
                        if compute {
                            l.SetComputeRootUnorderedAccessView(param, m.0.faults);
                        } else {
                            l.SetGraphicsRootUnorderedAccessView(param, m.0.faults);
                        }
                    }
                    continue;
                }
                let found = match self.t.root(compute, slot) {
                    Root::View(address) => {
                        let address = *address;
                        let bias = if biased(tr, slot) { address & 15 } else { 0 };
                        self.mirror(address - bias, root_view_cap(), crate::memory::asks::Asker::Root).map(|(g, len)| (g, address - bias, len))
                    }
                    _ => None,
                };
                let Some((gpu, at, len)) = found else {
                    count(C::Unmirrored, 1);
                    once!(slot, "translate: a root UAV that is not set or not mirrored: the draw is left out");
                    return None;
                };
                if stores {
                    let in_set = self.instr && tr.writes.root(slot);
                    self.writes(at, len.min(root_write_cap()), false, in_set);
                }
                // SAFETY: an open list; the mirror lives as long as the process.
                unsafe {
                    if compute {
                        l.SetComputeRootUnorderedAccessView(param, gpu);
                    } else {
                        l.SetGraphicsRootUnorderedAccessView(param, gpu);
                    }
                }
            }
            // Unordered buffer views its tables name: written ranges.
            if stores {
                for group in tr.tables.groups.iter().filter(|g| g.has_uav) {
                    let Root::Table(table) = self.t.root(compute, group.slot) else { continue };
                    let table = *table;
                    for u in group.entries.iter().filter(|u| u.kind == victory_shader::ResourceType::Uav) {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        // (A view of memory the mirror does not hold is null:
                        // nothing is written there.)
                        match crate::descriptor::buffer_view(handle) {
                            Some((address, bytes, true)) => {
                                if let Some(r) = crate::memory::locate_clipped(address, bytes) {
                                    count(C::TableUavs, 1);
                                    let in_set = self.instr && tr.writes.table(group.slot, u.table_offset_dwords);
                                    self.writes(address, r.len, true, in_set);
                                }
                            }
                            // C5: a texture of a water kind the title's CPU
                            // reads: copied back at the piece's end.
                            None if crate::texture::desc::water_made() => self.note_water(handle),
                            _ => {}
                        }
                    }
                }
            }
        }
        Some((l, p))
    }

    /// The read scope (`memory::scope`): the buffer and constant views at the
    /// stage's table entries (and those whose address it takes as a word) go
    /// to the piece's reads; the piece is wide when the stage picks buffer
    /// views from the heap by a computed index (the strides table), reads
    /// title memory by address, or picks a table view by a root constant:
    /// what it reads then cannot be named here.
    ///
    /// With the view check on (`VICTORY_VIEW_CHECK=1`, diagnostics builds), every such view is kept
    /// with its slot and read again at each send (`list::probe::views_sent`): a differing address is
    /// a named range that is not what the card will read (review: table views are resolved here,
    /// once, and a recording may be sent again).
    fn scope_stage(&mut self, compute: bool, stage: &crate::pipeline::host::Stage, name: &str) {
        use victory_shader::ResourceType;
        let tr = stage.translated();
        let heap = stage.root_srvs.iter().any(|&(slot, _)| slot == SLOT_STRIDES);
        let by_address = stage.root_srvs.iter().any(|&(slot, _)| slot == SLOT_MEMORY) || stage.root_uavs.iter().any(|&(slot, _)| slot == SLOT_FAULTS);
        let indexed = !tr.host.root_indexed_views.is_empty() || tr.tables.groups.iter().any(|g| !g.indexed.is_empty());
        self.scope_wide |= heap || by_address || indexed;
        let mut found: Vec<(u64, u64)> = Vec::new();
        #[cfg(feature = "diagnostics")]
        let (check, list_id, recording) = (crate::list::probe::view_check_on(), self.list_id, self.marks.0);
        #[cfg(not(feature = "diagnostics"))]
        let _ = name;
        let mut view = |handle: u64| {
            let v = crate::descriptor::buffer_view(handle);
            #[cfg(feature = "diagnostics")]
            if check {
                crate::list::probe::view_taken(list_id, recording, handle, v.map(|(a, _, _)| a), false, name);
            }
            if let Some((address, bytes, _)) = v
                && let Some(r) = crate::memory::locate_clipped(address, bytes)
            {
                found.push((address, r.len));
            }
        };
        for group in &tr.tables.groups {
            let Root::Table(table) = self.t.root(compute, group.slot) else { continue };
            let table = *table;
            for u in group.entries.iter().filter(|u| u.kind != ResourceType::Sampler) {
                view(table + u64::from(u.table_offset_dwords) * 4);
            }
        }
        for u in tr.host.user_data.iter().filter(|u| u.root == RootType::Other(victory_shader::emit::USER_VIEW_ADDRESS)) {
            if let Root::Table(table) = self.t.root(compute, u.slot) {
                view(table + u64::from(u.dword) * 4);
            }
        }
        if !found.is_empty() {
            self.scope_reads.get_mut().unwrap_or_else(|e| e.into_inner()).append(&mut found);
        }
    }

    /// For a stage that reads title memory by address (old core `draw.rs`
    /// `memory_ready`): what it is, what its root arguments name made ready
    /// (`memory::address::plan`), and the small title buffers whose stores
    /// come back declared written. None if there is no directory.
    fn memory_ready(&mut self, compute: bool, tr: &crate::pipeline::Translated) -> Option<crate::memory::address::Ready> {
        use crate::memory::address::{self, Use};
        use victory_shader::ResourceType;
        // Only through a store by address: what it stores through views is
        // declared with them. (The builder never comes here.)
        let use_ = if tr.stores && tr.stores_by_address { Use::Builds { back: tr.stores } } else { Use::Reads };
        // (What it may write: its root views of unordered access.)
        let written: Vec<u64> = tr
            .used
            .iter()
            .filter(|u| u.kind == ResourceType::Uav && u.root == RootType::Descriptor)
            .filter_map(|u| match self.t.root(compute, u.slot) {
                Root::View(a) => Some(*a),
                _ => None,
            })
            .collect();
        let (mut addresses, mut constants) = (Vec::new(), Vec::new());
        for root in &self.t.roots[usize::from(compute)] {
            match root {
                // (Of a program that only walks structures, the structures'
                // views below: its root views are constants and tables.)
                Root::View(a) if use_ != Use::Reads => addresses.push(*a),
                Root::Constants(values) => constants.extend_from_slice(values),
                _ => {}
            }
        }
        for u in tr.host.user_data.iter().filter(|u| u.root == RootType::Other(victory_shader::emit::USER_VIEW_ADDRESS)) {
            let a = match self.t.root(compute, u.slot) {
                Root::Table(table) => crate::descriptor::view_address(table + u64::from(u.dword) * 4),
                _ => 0,
            };
            addresses.push(a);
        }
        let named = &mut self.named;
        let asks = address::plan(&constants, &addresses, &written, use_, |kind, key| named.insert((kind, key)), |at| address::in_buffer(at, 1));
        let mut back = Vec::new();
        let ready = address::ready(&asks, use_, &mut back)?;
        for (start, len) in back {
            // Declared as any root view a program writes: read back by the
            // next harvest (only what the mirror holds).
            if let Some(r) = crate::memory::locate_clipped(start, len) {
                self.writes(start, r.len, false, true);
            }
        }
        Some(ready)
    }

    /// A user-data dword (`draw.rs` `user_value` and `host_word`).
    pub(super) fn user_word(&self, compute: bool, u: &victory_shader::emit::UserData, threads_x: Option<u32>) -> u32 {
        use victory_shader::emit::{USER_DISPATCH_THREADS_X, USER_MEMORY_BASE, USER_ROOT_ADDRESS, USER_VIEW_ADDRESS, USER_VIEW_BIAS};
        let root = self.t.root(compute, u.slot);
        match u.root {
            RootType::Table => match root {
                // The byte offset of its first descriptor in its host heap
                // (D2: folded in the title's view heap).
                Root::Table(handle) => crate::descriptor::table_word(*handle).unwrap_or_else(|| {
                    once!("translate: a descriptor table outside the heaps shaders read: it reads offset 0");
                    0
                }),
                _ => 0,
            },
            RootType::Constants => match root {
                Root::Constants(c) => c.get(u.dword as usize).copied().unwrap_or(0),
                _ => 0,
            },
            RootType::Other(kind) if kind == USER_DISPATCH_THREADS_X => threads_x.unwrap_or(0),
            RootType::Other(kind) if kind == USER_MEMORY_BASE => self.memory_base,
            RootType::Other(kind) if kind == USER_ROOT_ADDRESS || kind == USER_ROOT_ADDRESS + 1 => match root {
                Root::View(a) if kind == USER_ROOT_ADDRESS => *a as u32,
                Root::View(a) => (*a >> 32) as u32,
                _ => 0,
            },
            RootType::Other(kind) if kind == USER_VIEW_BIAS => match root {
                Root::View(a) => (*a & 15) as u32,
                _ => 0,
            },
            RootType::Other(kind) if kind == USER_VIEW_ADDRESS || kind == USER_VIEW_ADDRESS + 1 => {
                let address = match root {
                    // (A structure's view too: old core `host_word`.)
                    Root::Table(table) => crate::descriptor::view_address(table + u64::from(u.dword) * 4),
                    _ => 0,
                };
                if kind == USER_VIEW_ADDRESS { address as u32 } else { (address >> 32) as u32 }
            }
            _ => 0,
        }
    }

    /// Draw state the draw needs besides the pipeline's: vertex and index
    /// views, topology, targets, viewports and the rest.
    pub(super) fn graphics(&mut self, l: &ID3D12GraphicsCommandList, p: &PipelineInfo, indexed: bool, expanded: bool) -> bool {
        let mut views = [D3D12_VERTEX_BUFFER_VIEW::default(); 32];
        let mut n = 0;
        for (slot, view) in views.iter_mut().enumerate() {
            if p.slots & 1 << slot == 0 {
                continue;
            }
            n = slot + 1;
            let v = self.t.vertex[slot];
            if let Some((gpu, len)) = self.mirror(v.address, u64::from(v.size), crate::memory::asks::Asker::VertexIndex) {
                *view = D3D12_VERTEX_BUFFER_VIEW { BufferLocation: gpu, SizeInBytes: len as u32, StrideInBytes: v.stride };
            }
        }
        // SAFETY: an open list; the views are in the mirror.
        unsafe {
            if n > 0 {
                l.IASetVertexBuffers(0, Some(&views[..n]));
            }
        }
        if indexed {
            let v = self.t.index;
            let Some((gpu, len)) = self.mirror(v.address, u64::from(v.size), crate::memory::asks::Asker::VertexIndex) else {
                count(C::Unmirrored, 1);
                once!("translate: an index buffer that is not mirrored: the draw is left out");
                return false;
            };
            let view = D3D12_INDEX_BUFFER_VIEW { BufferLocation: gpu, SizeInBytes: len as u32, Format: DXGI_FORMAT(v.format as i32) };
            // SAFETY: an open list; the view is in the mirror.
            unsafe { l.IASetIndexBuffer(Some(&view)) };
        }
        // A mesh pipeline has no input assembly: the topology the list last
        // set is not its (2.8c review: a rectangle topology left over from an
        // earlier draw must not leave a mesh dispatch out).
        if !p.mesh {
            let topology = match self.t.topology {
                RECTANGLES if p.rects || expanded => 4,
                RECTANGLES => {
                    count(C::Rects, 1);
                    once!(pipeline = p.name, "translate: an indexed rectangle list without the rectangle stage is left out (counted)");
                    return false;
                }
                LINE_LOOP | QUADS | QUAD_STRIP => {
                    count(C::Quads, 1);
                    once!(topology = self.t.topology, "translate: a console topology with no host form (line loop, quads, quad strip) is left out (counted on `quads`)");
                    return false;
                }
                // Not set (D3D12's default is undefined): triangles.
                u32::MAX => 4,
                // D3D's: points, lines, strips, fans, the adjacency ones, patches.
                t @ (1..=6 | 10..=13 | 33..=64) => t,
                t => {
                    // A value the host does not know is never sent (the host
                    // layer would draw something else on a pipeline made for
                    // another kind: 2.8c).
                    count(C::UnknownTopology, 1);
                    once!(topology = t, "translate: a draw with a topology the host does not know is left out (counted)");
                    return false;
                }
            };
            if self.set.topology != Some(topology) {
                // SAFETY: an open list.
                unsafe { l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(topology as i32)) };
                self.set.topology = Some(topology);
            }
        }
        if !self.set.fixed {
            self.fixed(l);
        }
        if !self.set.targets && !self.bind_targets(l) {
            return false;
        }
        // States: what a barrier or copy since moved comes back for the draw
        // (a lookup per bound target).
        self.target_states(l);
        true
    }

    /// Viewports, scissors, blend factor, stencil reference, depth bounds.
    pub(super) fn fixed(&mut self, l: &ID3D12GraphicsCommandList) {
        // SAFETY: an open list.
        unsafe {
            if !self.t.viewports.is_empty() {
                l.RSSetViewports(&self.t.viewports);
            }
            if !self.t.scissors.is_empty() {
                l.RSSetScissorRects(&self.t.scissors);
            }
            l.OMSetBlendFactor(self.t.blend.as_ref());
            if let Some(s) = self.t.stencil {
                l.OMSetStencilRef(s);
            }
            if let Some((min, max)) = self.t.depth_bounds
                && let Ok(l1) = l.cast::<ID3D12GraphicsCommandList1>()
            {
                l1.OMSetDepthBounds(min, max);
            }
        }
        self.set.fixed = true;
    }
}
