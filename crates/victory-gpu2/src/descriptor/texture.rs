//! Texture views: the host copy from 2.5 (`texture::at` for views placed in
//! memory, `texture::of_resource` for resource objects; asking makes it if
//! there is none, and a filled one is tracked and uploaded by dirty page
//! before the next batch), and the title's view description on it.
//!
//! The slot does **not** keep the host texture alive: `make` hands it back
//! only so the heap can note its serial and a weak reference (`host.rs`
//! `keep`). 2.5's budget policy lets an idle filled texture go, the slots
//! that showed it are written null, and a view asked for again makes it again.
//!
//! A made view is made once per record key and texture serial, in the key
//! cache (`book::Session::texture_view`), from [`resolve`] and [`write`];
//! [`make`] is both in one, in place.

use std::sync::Arc;

use windows::Win32::Graphics::Direct3D12::*;

use super::record::View;
use crate::resource::ResourceRef;
use crate::texture::{Ask, HostTexture, Looked};

/// What `make` hands back (held only until the slot has noted it).
pub(crate) type Kept = Arc<HostTexture>;

/// Texture views not made, since the start: no host copy (refused, past
/// the room, or unknown resource), unordered views of depth textures with no
/// colour twin.
/// (C8) 3: shader views of written textures nothing has named yet (they
/// wait to be named).
pub(crate) static NOT_MADE: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The title format a view names, as the host texture has it: the console's
/// 16-bit depth stands in as 24-bit (`texture::desc::pc_format`), and a
/// texture 2.5 made in a stand-in format (a target format the host refuses)
/// is viewed in that format.
fn view_format(view: u32, t: &HostTexture) -> u32 {
    let view = crate::texture::desc::pc_format(view);
    let title = crate::texture::desc::pc_format(t.title.format);
    if t.host.format != title && (view == title || crate::texture::desc::family(view) == crate::texture::desc::family(title)) {
        return t.host.format;
    }
    view
}

/// Whether texture views are made: on by default since 2026-12-03 (the
/// reference configuration, `docs/BASELINE.md`); `VICTORY_TEXTURE_VIEWS=0`
/// turns them off (see `make::make`).
pub(crate) fn views_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = !std::env::var("VICTORY_TEXTURE_VIEWS").is_ok_and(|v| v.trim() == "0");
        tracing::info!(on, "texture views (VICTORY_TEXTURE_VIEWS=0 turns them off: every texture slot a null view)");
        on
    })
}

/// What making a texture view came to.
pub(crate) enum Got {
    /// Made; the slot notes the texture.
    View(Kept),
    /// Not made: the filled texture with this serial has no first upload
    /// recorded yet, or (C8) the written texture with this wait id
    /// (`texture::wait_id`) is not named yet; the slot waits for it
    /// (`descriptor::textures_ready`).
    Waiting(u64),
    /// Not made (no host copy, or a depth texture with no twin).
    No,
}

/// Makes the texture view `view` at `at` (the caller makes the slot null
/// unless it is [`Got::View`]).
pub(crate) fn make(device: &ID3D12Device, view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Got {
    match resolve(view) {
        Got::View(t) if write(device, view, &t, at) => Got::View(t),
        Got::View(_) => Got::No,
        got => got,
    }
}

/// The view's description words (the title's, in the host's layout: `None`
/// for a view with no description) and whether it is unordered; `None`:
/// not a texture view.
fn parts(view: &View) -> Option<(Option<[u32; 10]>, bool)> {
    match view {
        View::Placed(unordered, _, desc) => Some((Some(desc[..10].try_into().ok()?), *unordered)),
        View::Shader(_, desc) => Some((*desc, false)),
        View::Unordered(_, _, desc) => Some((*desc, true)),
        _ => None,
    }
}

/// The host texture view `view` shows (2.5's host copy, made now if there
/// is none, and touched), if it can be shown now: [`Got::Waiting`] for a
/// filled texture whose first upload is not recorded yet, [`Got::No`] when
/// there is no host copy. Which texture this is depends on the record
/// alone (2.5 holds one host texture per title address and description)
/// and on 2.5's registry, where a texture let go and made again has a new
/// serial: what the key cache keys made views by (`round::TextureMark`).
pub(crate) fn resolve(view: &View) -> Got {
    use std::sync::atomic::Ordering::Relaxed;
    // The first level shown: word 4 of a texture shader view (MostDetailedMip,
    // the union's first field whatever the dimension), word 2 of an unordered
    // one (MipSlice).
    let looked = match view {
        View::Placed(unordered, resource, desc) => {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let ask = if *unordered { Ask::PlacedUnordered } else { Ask::PlacedShader };
            crate::texture::at_by(address, resource, desc[if *unordered { 2 } else { 4 }], ask)
        }
        View::Shader(r, desc) => crate::texture::look(ResourceRef(*r), desc.map_or(0, |d| d[4]), Ask::ShaderView),
        View::Unordered(r, _, desc) => crate::texture::look(ResourceRef(*r), desc.map_or(0, |d| d[2]), Ask::UnorderedView),
        _ => return Got::No,
    };
    let t = match looked {
        Looked::Ready(t) => t,
        // A written texture nothing has named: the slot waits for its naming
        // (C8; never cached).
        Looked::Unnamed(id) => {
            NOT_MADE[3].fetch_add(1, Relaxed);
            return Got::Waiting(id);
        }
        Looked::No => {
            NOT_MADE[0].fetch_add(1, Relaxed);
            return Got::No;
        }
    };
    // A filled texture whose first upload is not recorded yet: the slot stays
    // null until it is (`upload.rs` asks `retexture`), so no batch samples
    // it in its copy state. (A texture whose upload cannot happen has given
    // up: `ever_uploaded` is set then, and its views show it as it is.
    // `ever_uploaded` is never cleared: a view made once stays showable for
    // as long as its texture lives.)
    if t.filled && t.layout.is_some() && !t.ever_uploaded.load(Relaxed) {
        // T3: a copy that replaced one still held (let go to a small copy, or
        // grown): the slot shows the old one meanwhile, and moves with its
        // slots when this one is uploaded (`texture::settle`).
        if let Some(old) = crate::texture::stand_in(&t) {
            return Got::View(old);
        }
        NOT_MADE[2].fetch_add(1, Relaxed);
        return Got::Waiting(u64::from(t.serial));
    }
    Got::View(t)
}

/// Writes the view `view` of host texture `t` (from [`resolve`]) at `at`.
/// Whether a view was made: not for an unordered view of a depth texture
/// with no colour twin (the caller makes the slot null). What it writes
/// depends on the record and on `t` only.
pub(crate) fn write(device: &ID3D12Device, view: &View, t: &HostTexture, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let Some((desc, unordered)) = parts(view) else { return false };
    if unordered {
        // A depth texture shaders write: they write its colour twin.
        let (resource, format) = match &t.twin {
            Some(twin) => {
                // SAFETY: a live resource.
                let f = unsafe { twin.colour.GetDesc() }.Format.0 as u32;
                (&twin.colour, Some(f))
            }
            // shortcut: no twin, no view (2.9 keeps twins alike in lists).
            None if t.host.flags & 0x2 != 0 => {
                NOT_MADE[1].fetch_add(1, Relaxed);
                return false;
            }
            None => (&t.texture, None),
        };
        let desc = desc.map(|mut w| {
            w[0] = format.unwrap_or_else(|| view_format(w[0], t));
            // SAFETY: 40 bytes in the host's layout.
            unsafe { std::ptr::from_ref(&w).cast::<D3D12_UNORDERED_ACCESS_VIEW_DESC>().read_unaligned() }
        });
        // SAFETY: a live resource; a slot of ours.
        unsafe { device.CreateUnorderedAccessView(resource, None::<&ID3D12Resource>, desc.as_ref().map(std::ptr::from_ref), at) };
    } else {
        let desc = desc.map(|mut w| {
            w[0] = view_format(w[0], t);
            // A copy made from a later level (C8): the levels shift.
            crate::texture::desc::shift_levels(&mut w, t.base);
            if w[2] == 0 {
                w[2] = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
            }
            // SAFETY: 40 bytes in the host's layout.
            unsafe { std::ptr::from_ref(&w).cast::<D3D12_SHADER_RESOURCE_VIEW_DESC>().read_unaligned() }
        });
        // SAFETY: a live resource; a slot of ours.
        unsafe { device.CreateShaderResourceView(&t.texture, desc.as_ref().map(std::ptr::from_ref), at) };
    }
    true
}
