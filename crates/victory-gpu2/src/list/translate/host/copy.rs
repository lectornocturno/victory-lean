//! Copies and resolves: buffer copies card-side in the mirror
//! (`Card::record_copy`), texture copies, resolves.

use super::*;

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
        match card.record_copy(&l, dst, src, len) {
            Ok(route) => {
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
            Err(e) => once!(%e, "translate: a title copy could not be recorded"),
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
                count(C::BufferTextureCopies, 1);
                once!("translate: a copy between a buffer and a texture is left out (counted)");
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
        if dst_kind != 0 || src_kind != 0 {
            count(C::BufferTextureCopies, 1);
            once!("translate: a copy between a buffer and a texture is left out (counted)");
            return;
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
