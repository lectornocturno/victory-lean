//! Render targets and depth: the view cache ([`Targets`]), binding the
//! title's targets, their states, and clears.

use super::*;

// ---------------------------------------------------------------- target views

/// Render target and depth views by (host texture, description), made once
/// each on worker threads, in two rings of CPU slots. A ring slot is taken
/// again only after `RING` other views: the host copies a target's
/// descriptor when the list records it (`OMSetRenderTargets`,
/// `Clear*View`), which happens under this lock.
struct Targets {
    rtv: ID3D12DescriptorHeap,
    dsv: ID3D12DescriptorHeap,
    rtv_step: usize,
    dsv_step: usize,
    by_key: HashMap<(u32, bool, [u32; 6]), u32>,
    in_slot: [Vec<Option<(u32, bool, [u32; 6])>>; 2],
    next: [u32; 2],
    null_made: bool,
}

/// Slots of each ring (the render target heap has one more: the null view).
const RING: u32 = 4096;

// SAFETY: descriptor heaps are free-threaded; the maps are under the lock.
unsafe impl Send for Targets {}

fn targets() -> Option<&'static Mutex<Targets>> {
    static T: OnceLock<Option<Mutex<Targets>>> = OnceLock::new();
    T.get_or_init(|| {
        let device = &crate::host::host().device;
        let heap = |kind| -> Option<ID3D12DescriptorHeap> {
            // SAFETY: plain creation.
            unsafe {
                device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: kind, NumDescriptors: RING + 1, ..Default::default() })
                    .ok()
            }
        };
        let (rtv, dsv) = (heap(D3D12_DESCRIPTOR_HEAP_TYPE_RTV)?, heap(D3D12_DESCRIPTOR_HEAP_TYPE_DSV)?);
        // SAFETY: plain queries.
        let (rtv_step, dsv_step) = unsafe {
            (
                device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize,
                device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_DSV) as usize,
            )
        };
        Some(Mutex::new(Targets {
            rtv,
            dsv,
            rtv_step,
            dsv_step,
            by_key: HashMap::new(),
            in_slot: [vec![None; RING as usize], vec![None; RING as usize]],
            next: [0; 2],
            null_made: false,
        }))
    })
    .as_ref()
}

impl Targets {
    /// The null render target view (the last slot, made once).
    fn null(&mut self) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: a plain query.
        let mut at = unsafe { self.rtv.GetCPUDescriptorHandleForHeapStart() };
        at.ptr += RING as usize * self.rtv_step;
        if !self.null_made {
            self.null_made = true;
            let d = D3D12_RENDER_TARGET_VIEW_DESC {
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
                ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            // SAFETY: our slot; a null view with a description.
            unsafe { crate::host::host().device.CreateRenderTargetView(None, Some(&d), at) };
        }
        at
    }

    /// The view of `texture` described by `desc` (`depth`: a depth view).
    fn view(&mut self, texture: &HostTexture, depth: bool, desc: [u32; 6]) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let key = (texture.serial, depth, desc);
        let k = usize::from(depth);
        let (heap, step) = if depth { (&self.dsv, self.dsv_step) } else { (&self.rtv, self.rtv_step) };
        // SAFETY: a plain query.
        let start = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
        let at = |slot: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + slot as usize * step };
        if let Some(&slot) = self.by_key.get(&key) {
            return at(slot);
        }
        let slot = self.next[k];
        self.next[k] = (slot + 1) % RING;
        if let Some(old) = self.in_slot[k][slot as usize].take() {
            self.by_key.remove(&old);
        }
        self.in_slot[k][slot as usize] = Some(key);
        self.by_key.insert(key, slot);
        count(C::TargetViews, 1);
        let device = &crate::host::host().device;
        // SAFETY: a slot of our heap; the description words are the host
        // view description's layout (24 bytes); a live texture.
        unsafe {
            if depth {
                let d = (&raw const desc).cast::<D3D12_DEPTH_STENCIL_VIEW_DESC>().read_unaligned();
                device.CreateDepthStencilView(&texture.texture, Some(&d), at(slot));
            } else {
                let d = (&raw const desc).cast::<D3D12_RENDER_TARGET_VIEW_DESC>().read_unaligned();
                device.CreateRenderTargetView(&texture.texture, Some(&d), at(slot));
            }
        }
        at(slot)
    }
}

/// The host view description words of a target record on `texture`.
fn target_desc(record: &TargetRecord, texture: &HostTexture, depth: bool) -> [u32; 6] {
    // Texture2D: RTV 4, DSV 3.
    let mut words = if record.described { record.desc } else { [texture.title_desc().format, if depth { 3 } else { 4 }, 0, 0, 0, 0] };
    let format = crate::texture::desc::pc_format(words[0]);
    words[0] = if depth { format } else { crate::texture::desc::target_format(format, crate::texture::host_refuses) };
    words
}

/// The subresource a target view names (Texture2D views; else all).
fn target_sub(desc: &[u32; 6], depth: bool) -> u32 {
    match (depth, desc[1]) {
        (false, 4) => desc[2],
        // Depth: every subresource (a stencil plane is a subresource of its own).
        _ => ALL,
    }
}

impl Recorder {
    /// The title's targets onto host textures (views from the cache).
    pub(super) fn bind_targets(&mut self, l: &ID3D12GraphicsCommandList) -> bool {
        let Some(cache) = targets() else {
            once!("translate: no target view heaps: draws go without targets");
            return false;
        };
        let records = self.t.targets.clone();
        let depth = self.t.depth;
        // A target slot without a texture keeps its place with a null
        // view (left out, the next target would move into it).
        let mut found: Vec<Option<(Arc<HostTexture>, [u32; 6])>> = Vec::new();
        for r in &records {
            let t = (r.resource != 0).then(|| self.texture(r.resource, Ask::ListTargets)).flatten();
            found.push(t.map(|t| {
                let d = target_desc(r, &t, false);
                (t, d)
            }));
        }
        while matches!(found.last(), Some(None)) {
            found.pop();
        }
        let depth = depth.and_then(|r| {
            let t = (r.resource != 0).then(|| self.texture(r.resource, Ask::ListTargets)).flatten()?;
            let d = target_desc(&r, &t, true);
            Some((t, d))
        });
        // The host refuses a view of a texture made without the flag.
        if found.iter().flatten().any(|(t, _)| t.host.flags & ALLOW_TARGET == 0)
            || depth.as_ref().is_some_and(|(t, _)| t.host.flags & ALLOW_DEPTH == 0)
        {
            count(C::NotTarget, 1);
            once!("translate: a target or depth view of a texture made without that use: the draw is left out");
            return false;
        }
        use crate::texture::state::host::{DEPTH_READ, DEPTH_WRITE, RENDER_TARGET};
        self.bound = found.iter().flatten().map(|(t, d)| (t.clone(), target_sub(d, false), RENDER_TARGET)).collect();
        if let Some((t, d)) = &depth {
            // A view that writes neither plane only tests.
            let state = if d[2] & 3 == 3 { DEPTH_READ } else { DEPTH_WRITE };
            self.bound.push((t.clone(), target_sub(d, true), state));
        }
        self.target_states(l);
        let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
        let rtvs: Vec<D3D12_CPU_DESCRIPTOR_HANDLE> =
            found.iter().map(|f| match f {
                Some((t, d)) => c.view(t, false, *d),
                None => c.null(),
            }).collect();
        let dsv = depth.as_ref().map(|(t, d)| c.view(t, true, *d));
        // SAFETY: an open list; the views were made under the lock, which is
        // held while the list copies them.
        unsafe {
            l.OMSetRenderTargets(
                rtvs.len() as u32,
                (!rtvs.is_empty()).then_some(rtvs.as_ptr()),
                false,
                dsv.as_ref().map(std::ptr::from_ref),
            )
        };
        drop(c);
        self.set.targets = true;
        true
    }

    /// The bound targets into target and depth states.
    pub(super) fn target_states(&mut self, l: &ID3D12GraphicsCommandList) {
        use crate::texture::state::host::DEPTH_READ;
        for (t, sub, state) in self.bound.clone() {
            // A depth view that only tests keeps a state that also lets
            // shaders read the texture (the title's barrier put it there).
            if state == DEPTH_READ && self.rest.state(t.serial, rest_of(&t), sub) & DEPTH_READ != 0 {
                continue;
            }
            self.need(l, &t, sub, state);
        }
    }

    pub(super) fn clear_rtv(&mut self, w: &[u64]) {
        use crate::texture::state::host::RENDER_TARGET;
        let n = w.first().copied().unwrap_or(0) as usize;
        let record = TargetRecord::parse(w.get(1..6).unwrap_or(&[]));
        let color: [f32; 4] = {
            let a = w.get(6).copied().unwrap_or(0);
            let b = w.get(7).copied().unwrap_or(0);
            [f32::from_bits(a as u32), f32::from_bits((a >> 32) as u32), f32::from_bits(b as u32), f32::from_bits((b >> 32) as u32)]
        };
        let rects = rects(w.get(8..).unwrap_or(&[]), n);
        let Some(t) = (record.resource != 0).then(|| self.texture(record.resource, Ask::ListClear)).flatten() else { return };
        if t.host.flags & ALLOW_TARGET == 0 {
            count(C::NotTarget, 1);
            return;
        }
        let Some(cache) = targets() else { return };
        let Some(l) = self.list() else { return };
        let d = target_desc(&record, &t, false);
        self.need(&l, &t, target_sub(&d, false), RENDER_TARGET);
        let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
        let view = c.view(&t, false, d);
        // SAFETY: an open list; the view was made under the lock.
        unsafe { l.ClearRenderTargetView(view, &color, (!rects.is_empty()).then_some(&rects[..])) };
    }

    pub(super) fn clear_dsv(&mut self, w: &[u64]) {
        use crate::texture::state::host::DEPTH_WRITE;
        let n = w.first().copied().unwrap_or(0) as usize;
        let flags = w.get(1).copied().unwrap_or(0);
        let depth = f32::from_bits(w.get(2).copied().unwrap_or(0) as u32);
        let record = TargetRecord::parse(w.get(3..8).unwrap_or(&[]));
        let rects = rects(w.get(8..).unwrap_or(&[]), n);
        let Some(t) = (record.resource != 0).then(|| self.texture(record.resource, Ask::ListClear)).flatten() else { return };
        if t.host.flags & ALLOW_DEPTH == 0 {
            count(C::NotTarget, 1);
            return;
        }
        let Some(cache) = targets() else { return };
        let Some(l) = self.list() else { return };
        let mut d = target_desc(&record, &t, true);
        // A clear writes: no read-only flags.
        d[2] = 0;
        self.need(&l, &t, target_sub(&d, true), DEPTH_WRITE);
        let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
        let view = c.view(&t, true, d);
        // SAFETY: an open list; the view was made under the lock.
        unsafe {
            l.ClearDepthStencilView(
                view,
                D3D12_CLEAR_FLAGS(flags as u32 as i32 & 3),
                depth,
                (flags >> 32) as u8,
                (!rects.is_empty()).then_some(&rects[..]),
            )
        };
    }

}
