//! Uploads by dirty page: the harvest subscriber ([`super::UploadTrigger`]).
//!
//! On the harvest worker, for one harvest's dirty runs:
//! 1. the filled textures whose tracked memory the runs touch
//!    (`super::filled_in`);
//! 2. for each, the subresources whose bytes lie in a dirty tile
//!    (`desc::dirty_spans`; all of them, from its first shown level, at its
//!    first upload);
//! 3. its title memory is read once (failing reads read as zeros) and those
//!    subresources detiled (`victory_formats::texture::Layout::detile`)
//!    straight into this module's upload ring, laid out as the host copy's
//!    footprints;
//! 4. one host list per harvest copies them in (the texture from the state it
//!    rests in to copy destination and back to shader resource), added to the
//!    harvest's card work. The line sends it before the batch.
//!
//! The ring's space comes back when the batch lands (`DirtySubscriber::landed`).
//! A texture whose subresources do not fit the ring now has its tiles forced
//! dirty again: it goes up at the next harvest.
//!
//! Nothing here runs without the card side (`memory::card`), made at host
//! device creation since 2.8.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

use super::desc::{self, state};
use super::host::{HostTexture, copy_location_buffer, copy_texture, device, filled_in, flush_pending, log_line, settle, sweep};
use crate::budget::{self, Counter};
use crate::memory::harvest::Ring;
use crate::memory::{CardWork, DirtySubscriber, HarvestEpoch, PageRun, TILE};

/// The upload ring's bytes.
const RING_BYTES: u64 = 128 << 20;
/// Copy sources must start on 512 bytes.
const PLACEMENT: u64 = 512;
/// Lists kept for reuse.
const LISTS: usize = 64;

struct Slot {
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    /// The harvest whose copies it holds (0: free).
    epoch: u64,
    /// The textures it copies into, held until it has landed (nothing may let
    /// one go while the card still writes it).
    held: Vec<Arc<HostTexture>>,
}

struct Uploads {
    res: ID3D12Resource,
    ptr: usize,
    ring: Ring,
    slots: Vec<Slot>,
    landed: u64,
}

// SAFETY: D3D12 objects are free-threaded; the mapped pointer is written
// only under the lock.
unsafe impl Send for Uploads {}

static UPLOADS: Mutex<Option<Uploads>> = Mutex::new(None);

fn uploads<R>(f: impl FnOnce(&mut Uploads) -> R) -> Result<R, String> {
    let mut u = UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
    if u.is_none() {
        let device = device();
        let mut res: Option<ID3D12Resource> = None;
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: RING_BYTES,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        // SAFETY: valid descriptions; out pointer.
        unsafe {
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut res,
            )
        }
        .map_err(|e| format!("texture upload ring: {e}"))?;
        let res = res.ok_or("no texture upload ring")?;
        let mut p = std::ptr::null_mut();
        // SAFETY: an upload buffer, subresource 0.
        unsafe { res.Map(0, None, Some(&mut p)) }.map_err(|e| format!("texture upload ring: {e}"))?;
        *u = Some(Uploads { res, ptr: p as usize, ring: Ring::new(RING_BYTES), slots: Vec::new(), landed: 0 });
    }
    Ok(f(u.as_mut().expect("made above")))
}

impl Uploads {
    /// A list for harvest `epoch` (one whose last use landed, or a new one),
    /// holding `held` until it lands.
    fn slot(&mut self, epoch: u64, held: Vec<Arc<HostTexture>>) -> Result<ID3D12GraphicsCommandList, String> {
        let landed = self.landed;
        let i = match self.slots.iter().position(|s| s.epoch == 0 || s.epoch <= landed) {
            Some(i) => i,
            None if self.slots.len() < LISTS => {
                let device = device();
                // SAFETY: plain object creation.
                let made = (|| unsafe {
                    let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                    let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)?;
                    list.Close()?;
                    windows::core::Result::Ok(Slot { alloc, list, epoch: 0, held: Vec::new() })
                })();
                self.slots.push(made.map_err(|e| e.to_string())?);
                self.slots.len() - 1
            }
            None => return Err("every texture upload list is in flight".into()),
        };
        let s = &mut self.slots[i];
        s.epoch = epoch;
        s.held = held;
        // SAFETY: its last use has landed (or it is new).
        unsafe {
            s.alloc.Reset().map_err(|e| e.to_string())?;
            s.list.Reset(&s.alloc, None).map_err(|e| e.to_string())?;
        }
        Ok(s.list.clone())
    }

    /// `len` bytes of the ring on 512: the offset.
    fn alloc(&mut self, len: u64) -> Option<u64> {
        let at = self.ring.alloc(len + PLACEMENT)?;
        Some(at.next_multiple_of(PLACEMENT))
    }

    fn bytes(&mut self, at: u64, len: u64) -> &mut [u8] {
        // SAFETY: inside the mapped ring; the piece was handed out to this harvest.
        unsafe { std::slice::from_raw_parts_mut((self.ptr + at as usize) as *mut u8, len as usize) }
    }
}

/// One copy: subresource `index` of a texture from ring offset `at`.
struct Copy {
    index: u32,
    at: u64,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
}

impl DirtySubscriber for super::UploadTrigger {
    fn dirty(&self, epoch: HarvestEpoch, runs: &[PageRun], into: &mut CardWork) {
        sweep(false);
        flush_pending();
        log_line();
        upload(epoch, runs, into);
        // T3: after this harvest's first uploads are recorded, before the
        // descriptor sync (the next subscriber, on this thread): copies
        // replaced under their key move their slots to the uploaded one now.
        settle();
    }

    fn landed(&self, epoch: HarvestEpoch) {
        let mut u = UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
        let mut gone = Vec::new();
        if let Some(u) = u.as_mut() {
            u.landed = u.landed.max(epoch.0);
            u.ring.landed(epoch.0);
            for s in u.slots.iter_mut().filter(|s| s.epoch != 0 && s.epoch <= epoch.0) {
                gone.append(&mut s.held);
            }
        }
        drop(u);
        // Let go outside the lock (a last holder untracks, which takes the spine's).
        drop(gone);
    }
}

/// The uploads of one harvest's dirty `runs`, into its card work.
fn upload(epoch: HarvestEpoch, runs: &[PageRun], into: &mut CardWork) {
    {
        if crate::memory::card::card().is_none() || runs.is_empty() {
            return;
        }
        let runs: Vec<(u64, u64)> = runs.iter().map(|r| (r.address, u64::from(r.tiles) * TILE)).collect();
        let textures = filled_in(&runs);
        if textures.is_empty() {
            return;
        }
        match record(epoch.0, &runs, &textures) {
            Ok(Some((list, bytes))) => {
                into.host.push(list);
                into.bytes += bytes;
                budget::add(Counter::TextureUploadBytes, bytes);
            }
            Ok(None) => {}
            Err(e) => {
                tracing::error!(error = e, "texture uploads not recorded; their textures go up at the next harvest");
                for t in &textures {
                    if let Some(l) = &t.layout {
                        crate::memory::force_from(crate::memory::instr::Src::TextureLost, t.address, l.bytes_from(t.first.load(Relaxed).max(t.base)));
                    }
                }
            }
        }
    }
}

/// Records harvest `epoch`'s uploads of `textures` for `runs`: the list and
/// the bytes uploaded, or none if nothing was to go.
fn record(epoch: u64, runs: &[(u64, u64)], textures: &[Arc<HostTexture>]) -> Result<Option<(ID3D12GraphicsCommandList, u64)>, String> {
    let mut scratch: Vec<u8> = Vec::new();
    let mut planned: Vec<(Arc<HostTexture>, Vec<Copy>)> = Vec::new();
    let mut bytes = 0u64;
    // Textures whose first upload is recorded in this list, and those that
    // gave up on it: marked after the list is closed.
    let mut firsts: Vec<Arc<HostTexture>> = Vec::new();
    let mut gave_up: Vec<Arc<HostTexture>> = Vec::new();
    let list = uploads(|u| -> Result<Option<ID3D12GraphicsCommandList>, String> {
        for t in textures {
            let Some(layout) = t.layout.as_ref() else { continue };
            // (Not below the level its host copy begins at: C8.)
            let first = t.first.load(Relaxed).max(t.base).min(layout.desc.mips.saturating_sub(1));
            let whole = !t.uploaded.load(Relaxed);
            let spans: Vec<desc::Span> = if whole { t.spans.clone() } else { desc::dirty_spans(&t.spans, t.address, runs) }
                .into_iter()
                .filter(|s| s.mip >= first)
                .collect();
            if spans.is_empty() {
                // Nothing at or above the first shown level, at a first upload.
                if whole {
                    gave_up.push(t.clone());
                }
                continue;
            }
            let mut hard = false;
            // The title memory it shows, read once.
            let len = layout.bytes_from(first) as usize;
            scratch.clear();
            scratch.resize(layout.size as usize, 0);
            crate::memory::read_title(t.address, &mut scratch[..len]);
            let mut copies = Vec::new();
            for s in &spans {
                let Some(&(fp, rows)) = t.footprints.get(s.index as usize) else { continue };
                let pitch = u64::from(fp.Footprint.RowPitch);
                let size = pitch * u64::from(rows) * u64::from(fp.Footprint.Depth.max(1));
                if size > RING_BYTES / 2 {
                    // Never fits: said, not tried again at every harvest.
                    tracing::warn!(size, mip = s.mip, slice = s.slice, "texture subresource larger than the upload ring: not uploaded");
                    hard = true;
                    continue;
                }
                let Some(at) = u.alloc(size) else {
                    // No room now: the rest of this texture goes next time.
                    crate::memory::force_from(crate::memory::instr::Src::TextureNoRoom, t.address + s.start, s.end - s.start);
                    continue;
                };
                let dst = u.bytes(at, size);
                match layout.detile(&scratch, s.mip, s.slice, dst, pitch as usize, (pitch * u64::from(rows)) as usize) {
                    Ok(()) => {
                        copies.push(Copy { index: s.index, at, footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: at, Footprint: fp.Footprint } });
                        bytes += size;
                    }
                    Err(e) => {
                        tracing::warn!(?e, mip = s.mip, slice = s.slice, "texture subresource not detiled");
                        hard = true;
                    }
                }
            }
            if !copies.is_empty() {
                planned.push((t.clone(), copies));
            } else if hard && whole {
                gave_up.push(t.clone());
            }
        }
        u.ring.close(epoch);
        if planned.is_empty() {
            return Ok(None);
        }
        let list = u.slot(epoch, planned.iter().map(|(t, _)| t.clone()).collect())?;
        for (t, copies) in &planned {
            let rest = t.state.load(Relaxed);
            let dst = state::COPY_DEST;
            if rest != dst {
                // SAFETY: a live texture.
                unsafe {
                    list.ResourceBarrier(&[crate::host::transition(&t.texture, D3D12_RESOURCE_STATES(rest as i32), D3D12_RESOURCE_STATES(dst as i32))])
                };
            }
            for c in copies {
                let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                    // SAFETY: a borrowed interface pointer, not released by the location.
                    pResource: unsafe { std::mem::transmute_copy(&t.texture) },
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: c.index },
                };
                copy_texture(&list, &dst_loc, &copy_location_buffer(&u.res, c.footprint));
                let _ = c.at;
            }
            // SAFETY: as above.
            unsafe {
                list.ResourceBarrier(&[crate::host::transition(
                    &t.texture,
                    D3D12_RESOURCE_STATES(dst as i32),
                    D3D12_RESOURCE_STATES(state::SHADER_RESOURCE as i32),
                )])
            };
            t.state.store(state::SHADER_RESOURCE, Relaxed);
            t.uploaded.store(true, Relaxed);
            if !t.ever_uploaded.load(Relaxed) {
                firsts.push(t.clone());
            }
            UPLOADED.fetch_add(copies.len() as u64, Relaxed);
        }
        // SAFETY: recorded above.
        unsafe { list.Close() }.map_err(|e| e.to_string())?;
        Ok(Some(list))
    })??;
    // The lists are closed: the first uploads are recorded (and those that
    // cannot happen are given up). Slots waiting for these textures are made
    // at the diff worker's step of this harvest, which runs after this
    // trigger, so the batch that shows them goes after the upload.
    let mut ready = Vec::new();
    for t in &firsts {
        t.ever_uploaded.store(true, Relaxed);
        ready.push(u64::from(t.serial));
    }
    for t in &gave_up {
        let _ = t.give_up();
        ready.push(u64::from(t.serial));
    }
    if !ready.is_empty() {
        crate::descriptor::textures_ready(&ready);
    }
    Ok(list.map(|l| (l, bytes)))
}

/// Subresource copies recorded since the start (the harness checks that a
/// write uploads only what it touched).
pub static UPLOADED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
