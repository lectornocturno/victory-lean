//! Copies and resolves: buffer copies card-side in the mirror
//! (`Card::record_copy`), texture copies, copies between a buffer's placed
//! footprint and a texture straight to and from the mirror (C5), resolves.

use super::*;
use crate::list::translate::footprint::Footprint;

impl Recorder {
    pub(super) fn copy_buffer_region(&mut self, w: &[u64]) {
        let word = |i: usize| w.get(i).copied().unwrap_or(0);
        let (dst, src) = (Self::buffer_address(word(0)), Self::buffer_address(word(2)));
        if let (Some((d, dl)), Some((s, sl))) = (dst, src) {
            let len = word(4).min(dl.saturating_sub(word(1))).min(sl.saturating_sub(word(3)));
            self.copy_buffer(d + word(1), s + word(3), len);
        }
    }

    pub(super) fn copy_buffer(&mut self, dst: u64, src: u64, len: u64) {
        let Some(card) = self.card else { return };
        if len == 0 || dst == 0 || src == 0 {
            return;
        }
        let Some(l) = self.list() else { return };
        // (A copy from or to a descriptor heap's own memory: counted.)
        crate::descriptor::count_over_heap_copy(dst, src, len);
        // (The read scope: the source is read by the card.)
        self.scope_read(src, len);
        match card.record_copy(&l, dst, src, len) {
            Ok(route) => self.routed(dst, len, route),
            Err(e) => once!(%e, "translate: a title copy could not be recorded"),
        }
    }

    /// What translation keeps of a title copy into buffer memory
    /// `[dst, dst + len)` that went by `route` (a buffer copy, or C5's copy
    /// from a texture).
    fn routed(&mut self, dst: u64, len: u64, route: crate::memory::card::CopyRoute) {
        {
            {
                use crate::memory::card::CopyRoute;
                // Arguments the open clamp batch bounded may be copied over.
                self.ind.batching.copied();
                let index = match route {
                    // (Card: the copy told the spine and recorded its own
                    // readback; its entry covers the destination. Carried:
                    // the same copy with no entry of its own, for want of
                    // staging room. Either way the destination is one of
                    // the piece's written ranges (`copied`, `end_piece`), so
                    // the next harvest's readback reads it back, and carries
                    // it while the staging is full.)
                    CopyRoute::Card(_) | CopyRoute::Carried => {
                        if self.instr {
                            crate::memory::instr::add(crate::memory::instr::N::DeclCopy, 1);
                            crate::memory::instr::add(crate::memory::instr::N::DeclCopyBytes, len);
                        }
                        crate::memory::writes_alive(dst, len, true);
                        self.told.push((dst, len));
                        self.copied.push((dst, len));
                        match route {
                            CopyRoute::Card(i) => Some(i),
                            _ => None,
                        }
                    }
                    CopyRoute::Readback(i) | CopyRoute::Cpu(i) => Some(i),
                };
                if let Some(index) = index {
                    self.piece.push(index);
                    self.entries.push(index);
                }
            }
        }
    }

    pub(super) fn buffer_address(resource: u64) -> Option<(u64, u64)> {
        match crate::resource::describe(crate::resource::ResourceRef(resource as usize))?.kind {
            crate::resource::ResourceKind::Buffer { address, len } => Some((address, len)),
            crate::resource::ResourceKind::Texture => None,
        }
    }

    pub(super) fn copy_resource(&mut self, dst: u64, src: u64) {
        use crate::texture::state::host::{COPY_DEST, COPY_SOURCE};
        match (Self::buffer_address(dst), Self::buffer_address(src)) {
            (Some((d, dl)), Some((s, sl))) => self.copy_buffer(d, s, dl.min(sl)),
            (None, None) => {
                let (Some(d), Some(s)) = (self.texture(dst, Ask::ListCopy), self.texture(src, Ask::ListCopy)) else { return };
                if smaller(&d) || smaller(&s) {
                    return;
                }
                if !usable(&d) || !usable(&s) {
                    count(C::NotUploaded, 1);
                    return;
                }
                let Some(l) = self.list() else { return };
                self.need(&l, &d, ALL, COPY_DEST);
                self.need(&l, &s, ALL, COPY_SOURCE);
                // SAFETY: an open list; textures kept with the translation.
                unsafe { l.CopyResource(&d.texture, &s.texture) };
            }
            _ => {
                // (A whole-resource copy between a buffer and a texture: not
                // a copy D3D12 has; the old core made none either.)
                left_out(C::BtResource);
                once!("translate: a whole-resource copy between a buffer and a texture is left out (counted)");
            }
        }
    }

    pub(super) fn copy_texture(&mut self, w: &[u64]) {
        use crate::texture::state::host::{COPY_DEST, COPY_SOURCE};
        let word = |i: usize| w.get(i).copied().unwrap_or(0);
        let (x, y) = (word(0) as u32, (word(0) >> 32) as u32);
        let (z, boxed) = (word(1) as u32, (word(1) >> 32) != 0);
        // Locations: resource, kind, then four words.
        let loc = |at: usize| (word(at), word(at + 1) as u32, word(at + 2) as u32);
        let (dst, dst_kind, dst_sub) = loc(2);
        let (src, src_kind, src_sub) = loc(8);
        match (dst_kind, src_kind) {
            (0, 0) => {}
            (1, 0) => return self.texture_into_buffer(w, (x, y, z), (src, src_sub), boxed),
            (0, 1) => return self.buffer_into_texture(w, (x, y, z), (dst, dst_sub), boxed),
            _ => {
                left_out(C::BtOther);
                once!(dst_kind, src_kind, "translate: a copy between two buffer footprints is left out (counted)");
                return;
            }
        }
        let (Some(d), Some(s)) = (self.texture(dst, Ask::ListCopy), self.texture(src, Ask::ListCopy)) else { return };
        if smaller(&d) || smaller(&s) {
            return;
        }
        if !usable(&d) || !usable(&s) {
            count(C::NotUploaded, 1);
            return;
        }
        if !sub_ok(&d, dst_sub) || !sub_ok(&s, src_sub) || (d.serial == s.serial && dst_sub == src_sub) {
            once!("translate: a texture copy naming a subresource the host texture lacks, or onto itself, is left out");
            return;
        }
        let Some(l) = self.list() else { return };
        self.need(&l, &d, dst_sub, COPY_DEST);
        self.need(&l, &s, src_sub, COPY_SOURCE);
        let location = |t: &HostTexture, sub: u32| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed interface pointer, not released (ManuallyDrop).
            pResource: unsafe { std::mem::transmute_copy(&t.texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
        };
        let (dl, sl) = (location(&d, dst_sub), location(&s, src_sub));
        let b = D3D12_BOX {
            left: word(14) as u32,
            top: (word(14) >> 32) as u32,
            front: word(15) as u32,
            right: (word(15) >> 32) as u32,
            bottom: word(16) as u32,
            back: (word(16) >> 32) as u32,
        };
        // SAFETY: an open list; textures kept with the translation.
        unsafe { l.CopyTextureRegion(&dl, x, y, z, &sl, boxed.then_some(&raw const b)) };
    }

    /// C5: a copy from a texture subresource into a buffer's placed
    /// footprint (a read back: the exposure's among them), on the card at
    /// list position straight into the mirror; the footprint's span is then
    /// a card-written range read back like a buffer copy's destination
    /// (`Card::record_texture_into`).
    fn texture_into_buffer(&mut self, w: &[u64], (x, y, z): (u32, u32, u32), (src, sub): (u64, u32), boxed: bool) {
        use crate::texture::state::host::COPY_SOURCE;
        let Some(card) = self.card else { return };
        let to = Footprint::parse(w, 2);
        let Some((_, at, len)) = self.footprint_in(w.get(2).copied().unwrap_or(0), &to) else { return };
        let Some(s) = self.texture(src, Ask::ListCopy) else {
            left_out(C::BtOther);
            return;
        };
        if !self.footprint_takes(&s, sub, &to) {
            return;
        }
        let Some(l) = self.list() else { return };
        self.need(&l, &s, sub, COPY_SOURCE);
        let b = source_box(w);
        // The bytes it writes, when one run (for a destination no mirror
        // region covers: staged and landed whole), and the placement a
        // footprint's offset needs on this host.
        let size = if boxed { (b.right.saturating_sub(b.left), b.bottom.saturating_sub(b.top), b.back.saturating_sub(b.front)) } else { sub_size(&s, sub) };
        let written = to.written((x, y, z), size).map(|(o, n)| (at + o, n));
        let align = if unrestricted_copies() { to.element().unwrap_or(1).max(4) } else { crate::list::translate::footprint::PLACEMENT };
        let recorded = card.record_texture_into(&l, at, len, written, align, |mirror, m| {
            let mut placed = to;
            placed.offset = m;
            let (dl, sl) = (placed_location(mirror, &placed), subresource_location(&s.texture, sub));
            // SAFETY: an open list; the texture kept with the translation, the
            // mirror and the staging alive for the process; the bytes written
            // inside the mirror (its span checked) or inside the staging piece
            // the copy entry owns (`record_texture_into`).
            unsafe { l.CopyTextureRegion(&dl, x, y, z, &sl, boxed.then_some(&raw const b)) };
        });
        match recorded {
            Ok(route) => {
                count(C::BtBack, 1);
                if matches!(route, crate::memory::card::CopyRoute::Readback(_)) {
                    count(C::BtBackStaged, 1);
                }
                self.routed(at, len, route);
            }
            Err(e) => {
                left_out(C::BtUnmirrored);
                once!(%e, "translate: a copy from a texture into a buffer could not be recorded (counted)");
            }
        }
    }

    /// C5: a copy from a buffer's placed footprint into a texture
    /// subresource (an upload through a placed footprint), on the card at
    /// list position straight from the mirror (`Card::record_texture_from`).
    fn buffer_into_texture(&mut self, w: &[u64], (x, y, z): (u32, u32, u32), (dst, sub): (u64, u32), boxed: bool) {
        use crate::texture::state::host::COPY_DEST;
        let Some(card) = self.card else { return };
        let from = Footprint::parse(w, 8);
        let Some((_, at, len)) = self.footprint_in(w.get(8).copied().unwrap_or(0), &from) else { return };
        // (The read scope: the footprint is read by the card.)
        self.scope_read(at, len);
        let Some(d) = self.texture(dst, Ask::ListCopy) else {
            left_out(C::BtOther);
            return;
        };
        if !self.footprint_takes(&d, sub, &from) {
            return;
        }
        let Some(l) = self.list() else { return };
        self.need(&l, &d, sub, COPY_DEST);
        let b = source_box(w);
        let recorded = card.record_texture_from(&l, at, len, |mirror, m| {
            let mut placed = from;
            placed.offset = m;
            let (dl, sl) = (subresource_location(&d.texture, sub), placed_location(mirror, &placed));
            // SAFETY: as in `texture_into_buffer`.
            unsafe { l.CopyTextureRegion(&dl, x, y, z, &sl, boxed.then_some(&raw const b)) };
        });
        match recorded {
            Ok(()) => count(C::BtUp, 1),
            Err(e) => {
                // shortcut: from memory no mirror region covers it is left
                // out (ledger): the old core uploaded it from title memory at
                // submission, a CPU step the mandate forbids there.
                left_out(C::BtUnmirroredUp);
                once!(%e, "translate: a copy from a buffer into a texture could not be recorded (counted)");
            }
        }
    }

    /// The title buffer behind a footprint of `resource`: (its address, the
    /// footprint's start address, its span), or None, counted, when the
    /// footprint is empty or unknown, passes its buffer, or the host cannot
    /// take it placed there (`Footprint::fits`).
    fn footprint_in(&mut self, resource: u64, f: &Footprint) -> Option<(u64, u64, u64)> {
        let Some((address, size)) = Self::buffer_address(resource) else {
            left_out(C::BtOther);
            once!("translate: a placed footprint on a resource that is not a buffer is left out (counted)");
            return None;
        };
        let Some(span) = f.span().filter(|&n| f.offset.checked_add(n).is_some_and(|end| end <= size)) else {
            left_out(C::BtOther);
            once!(offset = f.offset, format = f.format, "translate: a placed footprint that is empty, of an unknown format, or past its buffer is left out (counted)");
            return None;
        };
        let at = address + f.offset;
        if !f.fits(at, unrestricted_copies()) {
            left_out(C::BtUnaligned);
            once!(offset = f.offset, pitch = f.row_pitch, format = f.format, "translate: a placed footprint the host cannot place (offset or pitch) is left out (counted)");
            return None;
        }
        Some((address, at, span))
    }

    /// Whether texture `t`'s subresource `sub` can be copied by footprint
    /// `f` byte for byte: its own subresource (not a copy made smaller),
    /// uploaded, colour, its host format's element the footprint's. Counted
    /// when not.
    fn footprint_takes(&mut self, t: &HostTexture, sub: u32, f: &Footprint) -> bool {
        if smaller(t) {
            left_out(C::BtOther);
            return false;
        }
        if !usable(t) {
            count(C::NotUploaded, 1);
            left_out(C::BtOther);
            return false;
        }
        if !sub_ok(t, sub) || sub == ALL || sub >= t.subresources() {
            left_out(C::BtOther);
            once!(sub, "translate: a buffer-texture copy naming a subresource the host texture lacks (or a second plane) is left out (counted)");
            return false;
        }
        // (Bytes and block shape both: a BC1 texture and an R32G32
        // footprint are both 8 bytes; review of C5.)
        let host = crate::resource::sizes::element(t.host.format);
        if t.host.flags & ALLOW_DEPTH != 0 || host.is_none() || host != f.element_block() {
            left_out(C::BtFormat);
            once!(host = t.host.format, footprint = f.format, depth = t.host.flags & ALLOW_DEPTH != 0, "translate: a buffer-texture copy whose footprint format is not the host texture's size, or of a depth texture, is left out (counted)");
            return false;
        }
        true
    }

    pub(super) fn resolve(&mut self, w: &[u64]) {
        use crate::texture::state::host::{COPY_DEST, COPY_SOURCE};
        // (Resolve states are the copy states' neighbours; the host takes
        // RESOLVE_DEST 0x1000, RESOLVE_SOURCE 0x2000.)
        let _ = (COPY_DEST, COPY_SOURCE);
        let word = |i: usize| w.get(i).copied().unwrap_or(0);
        let (Some(d), Some(s)) = (self.texture(word(0), Ask::ListResolve), self.texture(word(2), Ask::ListResolve)) else { return };
        if smaller(&d) || smaller(&s) {
            return;
        }
        if !sub_ok(&d, word(1) as u32) || !sub_ok(&s, word(3) as u32) || !usable(&d) || !usable(&s) {
            return;
        }
        let Some(l) = self.list() else { return };
        self.need(&l, &d, word(1) as u32, 0x1000);
        self.need(&l, &s, word(3) as u32, 0x2000);
        let format = crate::texture::desc::pc_format(word(4) as u32);
        // SAFETY: an open list; textures kept with the translation.
        unsafe { l.ResolveSubresource(&d.texture, word(1) as u32, &s.texture, word(3) as u32, DXGI_FORMAT(format as i32)) };
    }

}

/// C5: counts a buffer-texture copy left out, by reason and in all (the
/// translate line's `buffer-texture copies`). shortcut: each reason is a
/// left-out kind (ledger).
fn left_out(reason: C) {
    count(C::BufferTextureCopies, 1);
    count(reason, 1);
}

/// The title's source box (words 14-16), as the host takes it.
fn source_box(w: &[u64]) -> D3D12_BOX {
    let word = |i: usize| w.get(i).copied().unwrap_or(0);
    D3D12_BOX {
        left: word(14) as u32,
        top: (word(14) >> 32) as u32,
        front: word(15) as u32,
        right: (word(15) >> 32) as u32,
        bottom: word(16) as u32,
        back: (word(16) >> 32) as u32,
    }
}

fn subresource_location(t: &ID3D12Resource, sub: u32) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed interface pointer, not released (ManuallyDrop).
        pResource: unsafe { std::mem::transmute_copy(t) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
    }
}

/// `f` placed in buffer `b` (its offset already the buffer's).
fn placed_location(b: &ID3D12Resource, f: &Footprint) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(b) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: f.offset,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: DXGI_FORMAT(crate::texture::desc::pc_format(f.format) as i32),
                    Width: f.width,
                    Height: f.height,
                    Depth: f.depth,
                    RowPitch: f.host_pitch(),
                },
            },
        },
    }
}

/// Whether the host copies between buffers and textures with unrestricted
/// pitch and placement (`D3D12_OPTIONS13`), asked once and said.
fn unrestricted_copies() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS13::default();
        // SAFETY: the out structure of its feature, its own size.
        let asked = unsafe {
            crate::host::host().device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS13,
                (&raw mut o).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS13>() as u32,
            )
        };
        let on = asked.is_ok() && o.UnrestrictedBufferTextureCopyPitchSupported.as_bool();
        tracing::info!(on, asked = asked.is_ok(), "translate: buffer-texture copies with unrestricted pitch and placement (D3D12_OPTIONS13)");
        on
    })
}

/// The size in texels of subresource `sub` of `t` (width, height, depth).
fn sub_size(t: &HostTexture, sub: u32) -> (u32, u32, u32) {
    // (The host texture's own count: the title's description may say 0,
    // "the whole chain"; review of C5.)
    let mips = t.mips();
    let mip = sub % mips;
    let at = |n: u64| u32::try_from((n >> mip).max(1)).unwrap_or(u32::MAX);
    let depth = if t.host.dimension == 4 { at(u64::from(t.host.depth_or_array_size)) } else { 1 };
    (at(t.host.width), at(u64::from(t.host.height)), depth)
}
