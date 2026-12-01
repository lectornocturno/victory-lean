//! C5: the water read back. Textures shaders write that the title's own code
//! then reads on the CPU (forked from the old core's `texback.rs`): on the
//! console what a compute pass stores into a texture is in title memory for
//! the CPU to read; here it stays in the texture's host copy. The title's
//! ocean is one: its wave passes write height and displacement maps its CPU
//! code samples (what boats float on).
//!
//! Textures of the kinds in [`crate::texture::desc::WATER_KINDS`] made with
//! unordered access are the targets. Translation notes one where it declares
//! a draw's writes (the program's unordered table entries: the same look-up a
//! buffer view gets, `bind.rs`); at the end of a piece that wrote one, every
//! subresource is copied into readback staging in the piece's own list
//! (`Card::record_texture_back`), and once the batch has run the landing tiles
//! the texels into the texture's title memory in the console's layout
//! ([`land`]), as the console's GPU would have left them.
//!
//! shortcut: by kind, not by what the title reads (as the old core): textures
//! of those kinds the title never reads are copied back too. The copy shows
//! what the piece's last write left; a title read before the landing sees the
//! earlier contents. A landing is skipped once its resource was released or
//! other memory came over its range ([`released`], [`replaced`]: the old
//! core's tickets), and when the resource no longer holds the same host copy
//! at the same address ([`land`]). A check and the store are not atomic: a
//! release racing the landing itself can still be stored over (as in the old
//! core).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::*;

use crate::texture::HostTexture;

/// A water target's copy plan: made once per host copy (not per draw).
pub(crate) struct Target {
    pub(crate) resource: crate::resource::ResourceRef,
    pub(crate) serial: u32,
    /// Title address and bytes of its memory.
    pub(crate) address: u64,
    pub(crate) size: u64,
    /// Console layout (plane 0) and the host's footprints by subresource
    /// (offsets from a staging base on 512 bytes), with row counts.
    layout: victory_formats::texture::Layout,
    pub(crate) footprints: Vec<(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32)>,
    /// Staging bytes the footprints span.
    pub(crate) total: u64,
    /// Cleared when its resource is released, or other memory comes over its
    /// range (a resource made there, a free, a remap): its landings stop.
    alive: std::sync::atomic::AtomicBool,
}

static TARGETS: Mutex<Option<HashMap<u32, Arc<Target>>>> = Mutex::new(None);
/// Landings skipped because the texture's memory changed hands, and done.
pub(crate) static SKIPPED: AtomicU64 = AtomicU64::new(0);
pub(crate) static LANDED: AtomicU64 = AtomicU64::new(0);

/// The copy plan of `t`, host copy of resource `r` (made at its first ask and
/// kept by serial), or why there is none.
pub(crate) fn target(r: crate::resource::ResourceRef, t: &HostTexture) -> Result<Arc<Target>, &'static str> {
    let mut g = TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(HashMap::new);
    if let Some(x) = map.get(&t.serial) {
        return Ok(x.clone());
    }
    if t.base != 0 {
        return Err("a host copy made smaller for room");
    }
    let console = crate::resource::sizes::texture_layout(&t.title).ok_or("no console layout")?;
    let layout = console.planes[0].layout.clone();
    if !layout.addressable() {
        return Err("a console layout with no addressing here (XOR modes)");
    }
    let mips = t.mips();
    if mips != layout.desc.mips {
        return Err("the host copy has other levels than the console layout");
    }
    // SAFETY: a live texture.
    let d = unsafe { t.texture.GetDesc() };
    let n = t.subresources() as usize;
    let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n];
    let mut rows = vec![0u32; n];
    let mut total = 0u64;
    // SAFETY: room for `n` of each.
    unsafe { crate::host::host().device.GetCopyableFootprints(&d, 0, n as u32, 0, Some(fps.as_mut_ptr()), Some(rows.as_mut_ptr()), None, Some(&mut total)) };
    // (The last footprint's own extent can leave out its row-end padding:
    // the tiler reads whole pitched rows.)
    for (fp, &r) in fps.iter().zip(&rows) {
        let f = fp.Footprint;
        total = total.max(fp.Offset + u64::from(f.RowPitch) * u64::from(r) * u64::from(f.Depth.max(1)));
    }
    let size = layout.size;
    let x = Arc::new(Target { resource: r, serial: t.serial, address: t.address, size, layout, footprints: fps.into_iter().zip(rows).collect(), total, alive: std::sync::atomic::AtomicBool::new(true) });
    map.insert(t.serial, x.clone());
    Ok(x)
}

/// Targets matching `gone` are dead and forgotten (review of C5: the old
/// core's `released`, `replaced` and `remapped` tickets).
fn invalidate(gone: impl Fn(&Target) -> bool) {
    if let Some(map) = TARGETS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        map.retain(|_, t| {
            let dead = gone(t);
            if dead {
                t.alive.store(false, Relaxed);
            }
            !dead
        });
    }
}

/// Resource object `r` was released.
pub(crate) fn released(r: usize) {
    invalidate(|t| t.resource.0 == r);
}

/// Title memory `[at, at + len)` changed hands: a resource was made over it,
/// or it was freed or remapped.
pub(crate) fn replaced(at: u64, len: u64) {
    let end = at.saturating_add(len);
    invalidate(|t| at < t.address + t.size && t.address < end);
}

/// After the batch has run: the texels in `staging` (the footprints' bytes
/// from their base) tiled into the target's title memory; the bytes the
/// subresources do not cover keep what title memory holds. The number of
/// bytes stored (0: skipped).
pub(crate) fn land(t: &Target, staging: &[u8]) -> u64 {
    // The resource must still hold this host copy at this address: its memory
    // may have been given to another one meanwhile.
    if !t.alive.load(Relaxed) {
        SKIPPED.fetch_add(1, Relaxed);
        return 0;
    }
    let same = crate::resource::describe(t.resource).is_some_and(|d| d.address == t.address && d.host == Some(crate::resource::HostResource(t.serial)));
    if !same {
        SKIPPED.fetch_add(1, Relaxed);
        return 0;
    }
    // (No mapping lock: the landing thread holds card locks a remap may
    // wait behind; the guarded reads and stores below take what is there.)
    let mut tiled = vec![0u8; t.size as usize];
    crate::memory::read_title(t.address, &mut tiled);
    let mips = t.layout.desc.mips.max(1);
    for (i, (fp, rows)) in t.footprints.iter().enumerate() {
        let (mip, slice) = (i as u32 % mips, i as u32 / mips);
        let f = fp.Footprint;
        let pitch = f.RowPitch as usize;
        let len = pitch * *rows as usize * f.Depth.max(1) as usize;
        let Some(linear) = staging.get(fp.Offset as usize..fp.Offset as usize + len) else { return 0 };
        if let Err(e) = t.layout.tile(&mut tiled, mip, slice, linear, pitch, pitch * *rows as usize) {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(?e, mip, slice, "water read back: a subresource could not be tiled; the texture is not landed"));
            return 0;
        }
    }
    crate::memory::write_title(t.address, &tiled);
    let n = LANDED.fetch_add(1, Relaxed) + 1;
    if n == 1 || n.is_power_of_two() {
        tracing::info!(landed = n, bytes = t.size, skipped = SKIPPED.load(Relaxed), "water read back landed");
    }
    t.size
}
