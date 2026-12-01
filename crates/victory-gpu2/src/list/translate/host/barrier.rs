//! Barriers: texture moves against their rest ([`super::rest`]), the title's
//! barriers, and unordered-access barriers on the mirror.

use super::*;

impl Recorder {
    /// Moves `texture`'s subresource `sub` into host state `state` in the
    /// open list (from its rest at first use).
    pub(super) fn need(&mut self, l: &ID3D12GraphicsCommandList, texture: &HostTexture, sub: u32, state: u32) {
        let state = crate::texture::desc::legal_for(texture.host.flags, state);
        let rest = rest_of(texture);
        let moves = self.rest.need(texture.serial, rest, sub, state);
        self.barriers(l, &moves);
    }

    pub(super) fn barriers(&self, l: &ID3D12GraphicsCommandList, moves: &[Move]) {
        let barriers: Vec<D3D12_RESOURCE_BARRIER> = moves
            .iter()
            .filter_map(|m| {
                let t = self.textures.get(&m.texture)?;
                let mut b = crate::host::transition(
                    &t.texture,
                    D3D12_RESOURCE_STATES(m.before as i32),
                    D3D12_RESOURCE_STATES(m.after as i32),
                );
                // SAFETY: a transition barrier (just made); its union field.
                unsafe { (*b.Anonymous.Transition).Subresource = if m.sub == ALL { D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES } else { m.sub } };
                Some(b)
            })
            .collect();
        if !barriers.is_empty() {
            // SAFETY: an open list; the textures are kept with the translation.
            unsafe { l.ResourceBarrier(&barriers) };
        }
    }

    /// A barrier on every unordered access before it (buffers: the mirror).
    pub(super) fn uav_barrier(l: &ID3D12GraphicsCommandList) {
        let b = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
            },
        };
        // SAFETY: an open list; a barrier naming no resource.
        unsafe { l.ResourceBarrier(&[b]) };
    }

    // ------------------------------------------------------------ calls

    pub(super) fn barrier(&mut self, w: &[u64]) {
        // The title waits: what dispatches wrote may be arguments now.
        self.ind.batching.synced();
        let Some(l) = self.list() else { return };
        let n = w.first().copied().unwrap_or(0) as usize;
        let mut uav = false;
        for i in 0..n {
            let at = 1 + i * 4;
            let Some(b) = w.get(at..at + 4) else { break };
            let kind = b[0] as u32;
            let resource = b[1];
            match kind {
                // Transition: the texture into "after" (our model knows "before").
                0 => {
                    let sub = b[2] as u32;
                    let after = b[3] as u32;
                    match crate::resource::describe(crate::resource::ResourceRef(resource as usize)).map(|d| d.kind) {
                        Some(crate::resource::ResourceKind::Texture) => {
                            // (Filled textures rest in shader resource for our
                            // lists; their copies move them themselves.)
                            // (C8: filled textures are not asked for here, so a
                            // barrier neither makes nor grows a filled copy.)
                            if crate::texture::is_written(crate::resource::ResourceRef(resource as usize))
                                && let Some(t) = self.texture(resource, Ask::ListBarrier)
                                && sub_ok(&t, sub)
                                && !t.filled
                            {
                                let state = crate::texture::desc::texture_state(after);
                                self.need(&l, &t, if sub == u32::MAX { ALL } else { sub }, state);
                            }
                        }
                        // Buffers live in the mirror: order shader writes.
                        _ => uav = true,
                    }
                }
                // Unordered access: every shader write before it.
                2 => uav = true,
                _ => {}
            }
        }
        if uav {
            Self::uav_barrier(&l);
        }
    }

}
