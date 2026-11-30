//! Texture views: the host copy from 2.5 (`texture::at` for views placed in
//! memory, `texture::of_resource` for resource objects; asking makes it if
//! there is none, and a filled one is tracked and uploaded by dirty page
//! before the next batch), and the title's view description on it.
//!
//! The slot does **not** keep the host texture alive: `make` hands it back
//! only so the heap can note its serial and a weak reference (`host.rs`
//! `keep`). 2.5's budget policy lets an idle filled texture go, the slots
//! that showed it are written null, and a view asked for again makes it again.

use std::sync::Arc;

use windows::Win32::Graphics::Direct3D12::*;

use super::record::View;
use crate::resource::ResourceRef;
use crate::texture::HostTexture;

/// What `make` hands back (held only until the slot has noted it).
pub(crate) type Kept = Arc<HostTexture>;

/// Texture views not made, since the start: no host copy (refused, past
/// the room, or unknown resource), unordered views of depth textures with no
/// colour twin.
pub(crate) static NOT_MADE: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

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

/// Whether texture views are made (`VICTORY_TEXTURE_VIEWS=1`; off by default:
/// see `make::make`).
pub(crate) fn views_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_TEXTURE_VIEWS").is_ok_and(|v| v == "1"))
}

/// What making a texture view came to.
pub(crate) enum Got {
    /// Made; the slot notes the texture.
    View(Kept),
    /// Not made: the filled texture with this serial has no first upload
    /// recorded yet; the slot waits for it (`descriptor::textures_ready`).
    Waiting(u32),
    /// Not made (no host copy, or a depth texture with no twin).
    No,
}

/// Makes the texture view `view` at `at` (the caller makes the slot null
/// unless it is [`Got::View`]).
pub(crate) fn make(device: &ID3D12Device, view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Got {
    make_view(device, view, at).map_or(Got::No, |r| match r {
        Ok(k) => Got::View(k),
        Err(serial) => Got::Waiting(serial),
    })
}

fn make_view(device: &ID3D12Device, view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<Result<Kept, u32>> {
    use std::sync::atomic::Ordering::Relaxed;
    // The first level shown: word 4 of a texture shader view (MostDetailedMip,
    // the union's first field whatever the dimension), word 2 of an unordered
    // one (MipSlice).
    let (t, desc, unordered) = match view {
        View::Placed(unordered, resource, desc) => {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let first = desc[if *unordered { 2 } else { 4 }];
            let words: [u32; 10] = desc[..10].try_into().ok()?;
            (crate::texture::at(address, resource, first), Some(words), *unordered)
        }
        View::Shader(r, desc) => (crate::texture::of_resource(ResourceRef(*r), desc.map_or(0, |d| d[4])), *desc, false),
        View::Unordered(r, _, desc) => (crate::texture::of_resource(ResourceRef(*r), desc.map_or(0, |d| d[2])), *desc, true),
        _ => return None,
    };
    let Some(t) = t else {
        NOT_MADE[0].fetch_add(1, Relaxed);
        return None;
    };
    // A filled texture whose first upload is not recorded yet: the slot stays
    // null until it is (`upload.rs` asks `retexture`), so no batch samples
    // it in its copy state. (A texture whose upload cannot happen has given
    // up: `ever_uploaded` is set then, and its views show it as it is.)
    if t.filled && t.layout.is_some() && !t.ever_uploaded.load(Relaxed) {
        NOT_MADE[2].fetch_add(1, Relaxed);
        return Some(Err(t.serial));
    }
    if unordered {
        // A depth texture shaders write: they write its colour twin.
        let (resource, format) = match &t.twin {
            Some(twin) => {
                // SAFETY: a live resource.
                let f = unsafe { twin.colour.GetDesc() }.Format.0 as u32;
                (&twin.colour, Some(f))
            }
            // shortcut: no twin, no view (2.8 keeps twins alike in lists).
            None if t.host.flags & 0x2 != 0 => {
                NOT_MADE[1].fetch_add(1, Relaxed);
                return None;
            }
            None => (&t.texture, None),
        };
        let desc = desc.map(|mut w| {
            w[0] = format.unwrap_or_else(|| view_format(w[0], &t));
            // SAFETY: 40 bytes in the host's layout.
            unsafe { std::ptr::from_ref(&w).cast::<D3D12_UNORDERED_ACCESS_VIEW_DESC>().read_unaligned() }
        });
        // SAFETY: a live resource; a slot of ours.
        unsafe { device.CreateUnorderedAccessView(resource, None::<&ID3D12Resource>, desc.as_ref().map(std::ptr::from_ref), at) };
    } else {
        let desc = desc.map(|mut w| {
            w[0] = view_format(w[0], &t);
            if w[2] == 0 {
                w[2] = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
            }
            // SAFETY: 40 bytes in the host's layout.
            unsafe { std::ptr::from_ref(&w).cast::<D3D12_SHADER_RESOURCE_VIEW_DESC>().read_unaligned() }
        });
        // SAFETY: a live resource; a slot of ours.
        unsafe { device.CreateShaderResourceView(&t.texture, desc.as_ref().map(std::ptr::from_ref), at) };
    }
    Some(Ok(t))
}
