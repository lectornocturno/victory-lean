//! A 2560x1440 SDR display for the supported Series X retail image (the title
//! 1.0.2.1): the title presents at 3840x2160 on Series X, its scene drawn at
//! 2560x1440 and scaled up by its own temporal pass. With 1440p asked for
//! (`VICTORY_NATIVE_1440P=1`, or `VICTORY_RENDER_1080P=1` for a 1920x1080
//! scene scaled to 1440p), the image's SDR display mode, the scanout
//! reservation, the temporal scene scale and the Settings viewport load are
//! patched before it is mapped: the title then makes a 1440p output, and no
//! 4K pass runs.
//!
//! From DexNom's fork (DexNom/VIctory, `apps/victory/src/native_1440p.rs`,
//! GPL-3.0-or-later), its native 1440p part only, as carried by
//! trustno1-coder/VIctory-NVIDIA and fxceless/victory-fork (6b3ce6ce). Every field is checked
//! against the stock bytes first: another build is refused, not patched.

use anyhow::{Context, Result, ensure};
use victory_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};
use victory_loader::PreparedImage;

const RETAIL_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
pub(super) const WIDTH: u32 = 2560;
pub(super) const HEIGHT: u32 = 1440;
const SDR_MODE: u32 = 0x0615_c100;
const STOCK_SDR_MODE: [u8; 16] = [0, 15, 0, 0, 112, 8, 0, 0, 60, 0, 0, 0, 1, 0, 0, 0];
const SCANOUT_RESERVATION: u32 = 0x0247_ad4a;
const TEMPORAL_SCALE: u32 = 0x028f_1e7e;
const UI_VIEWPORT_LOAD: u32 = 0x0580_48d4;

/// Patches `image` for a 2560x1440 output; the scene is drawn at 2560x1440,
/// or at 1920x1080 with `render_1080p`. Returns the scene's size.
///
/// With `ui_plane` the title also draws its interface on a plane of its own
/// at 3840x2160 (see [`UI_PLANE_SITES`]), presented over the 2560x1440
/// scene plane; the Settings viewport load is then left stock. Without it
/// the image is patched exactly as before.
pub(super) fn prepare(image: &mut PreparedImage, render_1080p: bool, ui_plane: bool) -> Result<(u32, u32)> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "1440p output is only known for the retail build {RETAIL_BUILD}"
    );
    // Every field checked before any is written (an unknown image is
    // refused untouched).
    ensure!(*field::<16>(image, SDR_MODE)? == STOCK_SDR_MODE, "unexpected Series X SDR mode");
    ensure!(
        *field::<5>(image, SCANOUT_RESERVATION)? == [0xb9, 0, 0, 0, 4],
        "unexpected Series X scanout reservation"
    );
    ensure!(
        *field::<4>(image, TEMPORAL_SCALE)? == (2.0f32 / 3.0).to_le_bytes(),
        "unexpected Series X temporal scene scale"
    );
    ensure!(*field::<8>(image, UI_VIEWPORT_LOAD)? == STOCK_UI_VIEWPORT_LOAD, "unexpected Settings viewport size load");
    if ui_plane {
        for site in UI_PLANE_SITES {
            ensure!(field_slice(image, site.rva, site.stock.len())? == site.stock, "unexpected {} code", site.name);
        }
    }

    let mode = field::<16>(image, SDR_MODE)?;
    mode[..4].copy_from_slice(&WIDTH.to_le_bytes());
    mode[4..8].copy_from_slice(&HEIGHT.to_le_bytes());

    // Two 64 KiB-aligned, tiled RGBA8 scanout buffers (two more at 3840x2160
    // for the interface plane). The reservation is rounded to 2 MiB,
    // matching the title's allocation check.
    let mut buffers = 2 * scanout_buffer_size(WIDTH, HEIGHT)?;
    if ui_plane {
        buffers += 2 * scanout_buffer_size(UI_PLANE_WIDTH, UI_PLANE_HEIGHT)?;
    }
    let pool_size = u32::try_from(buffers.next_multiple_of(2 << 20))?;
    field::<5>(image, SCANOUT_RESERVATION)?[1..].copy_from_slice(&pool_size.to_le_bytes());

    let (render_width, render_height) = if render_1080p { (1920, 1080) } else { (WIDTH, HEIGHT) };
    *field::<4>(image, TEMPORAL_SCALE)? = (render_width as f32 / WIDTH as f32).to_le_bytes();

    if ui_plane {
        // A real 3840x2160 interface plane: the stock load of the second
        // size is the right one, the viewport load stays as it is.
        for site in UI_PLANE_SITES {
            let new = (site.new)();
            debug_assert_eq!(new.len(), site.stock.len());
            field_slice(image, site.rva, site.stock.len())?.copy_from_slice(&new);
        }
    } else {
        // Settings lays out its preview panels with a viewport setter of its
        // own that loads the legacy UI size (3840x2160) even when a 1440p UI
        // surface was made: it reads the selected SDR mode instead.
        let displacement = (SDR_MODE as i32) - (UI_VIEWPORT_LOAD as i32 + 8);
        field::<8>(image, UI_VIEWPORT_LOAD)?[4..].copy_from_slice(&displacement.to_le_bytes());
    }
    Ok((render_width, render_height))
}

const STOCK_UI_VIEWPORT_LOAD: [u8; 8] = [0xc5, 0xfb, 0x10, 0x0d, 0x10, 0xf0, 0x13, 0x05];

/// One 64 KiB-aligned, tiled RGBA8 scanout buffer of `width` x `height`,
/// rounded up to 64 KiB.
fn scanout_buffer_size(width: u32, height: u32) -> Result<u64> {
    let texture = Texture::new(&TextureDesc {
        dimension: Dimension::Tex2d,
        width,
        height,
        depth_or_array: 1,
        mips: 1,
        format: 28,
        samples: 1,
        swizzle: Swizzle::SW_64KB_D_X,
    })
    .map_err(|error| anyhow::anyhow!("{width}x{height} scanout layout: {error:?}"))?;
    Ok(texture.size.next_multiple_of(64 * 1024))
}

/// The interface plane's size: the title's 4K-class interface, drawn at its
/// own size and presented over the scene.
const UI_PLANE_WIDTH: u32 = 3840;
const UI_PLANE_HEIGHT: u32 = 2160;

/// One code range replaced for the interface plane: checked against `stock`
/// first, then replaced by `new()`, the same number of bytes.
struct CodeSite {
    name: &'static str,
    rva: u32,
    stock: &'static [u8],
    new: fn() -> Vec<u8>,
}

/// The title has two sizes: the output's and a second one for its
/// interface. When a settings flag is set (Series S), the interface is drawn
/// at the second size on surfaces of its own and presented as a second
/// display plane, which our present path composes over the scene. In the
/// 1440p mode the flag is clear, so the 4K-class interface is drawn straight
/// onto the 2560x1440 output and comes out 1.5 times too large. These three
/// sites make the title take its two-plane path with a 3840x2160 interface:
///
/// - the shared size routine: the second size is always 3840x2160, instead
///   of "settings flag ? settings second size : output size";
/// - the display parameter builder: the two-plane flag copied into the
///   display block is always 1, instead of the settings byte;
/// - the second set-up routine (a registered callback): second size
///   3840x2160 and flag 1, the same as the builder.
///
/// Each replacement keeps the instructions that the rest of the range still
/// needs and pads with nops.
const UI_PLANE_SITES: [CodeSite; 3] = [
    CodeSite {
        name: "shared interface size",
        rva: 0x007b_4ec1,
        stock: &[
            0x80, 0xbb, 0xe8, 0x01, 0x00, 0x00, 0x00, 0x48, 0x8d, 0x83, 0xec, 0x01, 0x00, 0x00, 0x48, 0x8d,
            0x8b, 0xf0, 0x01, 0x00, 0x00, 0x48, 0x0f, 0x45, 0xf8, 0x48, 0x0f, 0x45, 0xf1, 0x48, 0x8b, 0x8c,
            0x24, 0xc0, 0x00, 0x00, 0x00, 0x8b, 0x07, 0x89, 0x45, 0x00, 0x8b, 0x06, 0x89, 0x01,
        ],
        new: shared_size_code,
    },
    CodeSite {
        name: "display parameter flag",
        rva: 0x01e0_fb69,
        stock: &[0x8a, 0x87, 0xe8, 0x01, 0x00, 0x00],
        new: display_flag_code,
    },
    CodeSite {
        name: "second interface set-up",
        rva: 0x0261_92d2,
        stock: &[
            0x44, 0x8a, 0x80, 0xe8, 0x01, 0x00, 0x00, 0x45, 0x84, 0xc0, 0x0f, 0x45, 0x88, 0xec, 0x01, 0x00,
            0x00, 0x89, 0x8e, 0x34, 0x01, 0x00, 0x00, 0x48, 0x89, 0xf1, 0x0f, 0x45, 0x90, 0xf0, 0x01, 0x00,
            0x00, 0x89, 0x96, 0x38, 0x01, 0x00, 0x00, 0x44, 0x88, 0x86, 0x3c, 0x01, 0x00, 0x00,
        ],
        new: second_setup_code,
    },
];

/// `pieces` in order, padded with nops (0x90) to `len` bytes.
fn code(pieces: &[&[u8]], len: usize) -> Vec<u8> {
    let mut out: Vec<u8> = pieces.concat();
    assert!(out.len() <= len, "replacement code longer than its site");
    out.resize(len, 0x90);
    out
}

/// mov rcx,[rsp+0xc0]; mov dword [rbp+0],3840; mov dword [rcx],2160; nops.
fn shared_size_code() -> Vec<u8> {
    let width = UI_PLANE_WIDTH.to_le_bytes();
    let height = UI_PLANE_HEIGHT.to_le_bytes();
    code(
        &[
            &[0x48, 0x8b, 0x8c, 0x24, 0xc0, 0x00, 0x00, 0x00], // mov rcx,[rsp+0xc0]
            &[0xc7, 0x45, 0x00],                               // mov dword [rbp+0], imm32
            &width,
            &[0xc7, 0x01], // mov dword [rcx], imm32
            &height,
        ],
        46,
    )
}

/// mov al,1; 4-byte nop.
fn display_flag_code() -> Vec<u8> {
    code(&[&[0xb0, 0x01], &[0x0f, 0x1f, 0x40, 0x00]], 6)
}

/// mov dword [rsi+0x134],3840; mov dword [rsi+0x138],2160;
/// mov byte [rsi+0x13c],1; mov rcx,rsi; nops.
fn second_setup_code() -> Vec<u8> {
    let width = UI_PLANE_WIDTH.to_le_bytes();
    let height = UI_PLANE_HEIGHT.to_le_bytes();
    code(
        &[
            &[0xc7, 0x86, 0x34, 0x01, 0x00, 0x00], // mov dword [rsi+0x134], imm32
            &width,
            &[0xc7, 0x86, 0x38, 0x01, 0x00, 0x00], // mov dword [rsi+0x138], imm32
            &height,
            &[0xc6, 0x86, 0x3c, 0x01, 0x00, 0x00, 0x01], // mov byte [rsi+0x13c], 1
            &[0x48, 0x89, 0xf1],                         // mov rcx, rsi
        ],
        46,
    )
}

/// DEAD CANDIDATE, keep off: run ui-fix1 applied `canvas` and the frames did
/// not change at all; the object it scales was already right (2/3 of its 4K
/// value) without it.
///
/// The interface's own scale in the title, candidates (`VICTORY_UI_FIX`, off
/// by default; with the 1440p output only). The title lays its interface out
/// for a 3840x2160 output and scales it by the height of its canvas over
/// 2160 (`canvas`: the interface scene's scale, recomputed when the canvas
/// size or the interface size settings change), and in one layout by the
/// smaller of width over 3840 and height over 2160 (`anchor`). With the
/// 1440p output the interface comes out 1.5 times too large: each candidate
/// makes its reference size 1.5 times larger (2160 to 3240, 3840 to 5760),
/// so that the scale is the output's over 4K, as on the stock image at 4K.
/// The new constant goes into unreachable padding after the function (int3
/// bytes, checked), and the load is pointed at it; the load and the
/// constant it read are checked against the stock bytes first.
const CANVAS_SCALE_LOAD: u32 = 0x058e_9c17;
const CANVAS_SCALE_STOCK: [u8; 8] = [0xc5, 0xfa, 0x59, 0x35, 0xe5, 0x09, 0x87, 0x00];
const CANVAS_SCALE_CAVE: u32 = 0x058e_9cc8;
const ANCHOR_WIDTH_LOAD: u32 = 0x005c_624d;
const ANCHOR_WIDTH_STOCK: [u8; 8] = [0xc5, 0xba, 0x59, 0x05, 0xab, 0x43, 0xb9, 0x05];
const ANCHOR_HEIGHT_LOAD: u32 = 0x005c_6255;
const ANCHOR_HEIGHT_STOCK: [u8; 8] = [0xc5, 0xb2, 0x59, 0x0d, 0xa7, 0x43, 0xb9, 0x05];
const ANCHOR_CAVE: u32 = 0x005c_63c8;

/// Applies the interface scale candidates `parts` names (`canvas`,
/// `anchor`, comma separated) to an image `prepare` has patched; returns
/// the names applied. Nothing is written if a field differs from stock.
pub(super) fn prepare_interface(image: &mut PreparedImage, parts: &str) -> Result<Vec<&'static str>> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the interface scale is only known for the retail build {RETAIL_BUILD}"
    );
    let parts: Vec<&str> = parts.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
    for part in &parts {
        ensure!(matches!(*part, "canvas" | "anchor"), "unknown interface scale part {part} (canvas, anchor)");
    }
    let factor = 3840.0f32 / WIDTH as f32;
    let mut loads: Vec<(u32, [u8; 8], f32, u32)> = Vec::new();
    let mut applied = Vec::new();
    if parts.contains(&"canvas") {
        loads.push((CANVAS_SCALE_LOAD, CANVAS_SCALE_STOCK, 1.0 / 2160.0, CANVAS_SCALE_CAVE));
        applied.push("canvas");
    }
    if parts.contains(&"anchor") {
        loads.push((ANCHOR_WIDTH_LOAD, ANCHOR_WIDTH_STOCK, 1.0 / 3840.0, ANCHOR_CAVE));
        loads.push((ANCHOR_HEIGHT_LOAD, ANCHOR_HEIGHT_STOCK, 1.0 / 2160.0, ANCHOR_CAVE + 4));
        applied.push("anchor");
    }
    // Every field checked before any is written.
    for &(load, stock, value, cave) in &loads {
        ensure!(*field::<8>(image, load)? == stock, "unexpected interface scale load");
        let disp = i32::from_le_bytes(stock[4..].try_into()?);
        let target = load.wrapping_add(8).wrapping_add_signed(disp);
        ensure!(*field::<4>(image, target)? == value.to_le_bytes(), "unexpected interface scale constant");
        ensure!(*field::<4>(image, cave)? == [0xcc; 4], "interface scale padding is not free");
    }
    for &(load, _, value, cave) in &loads {
        *field::<4>(image, cave)? = (value / factor).to_le_bytes();
        let disp = (cave as i32) - (load as i32 + 8);
        field::<8>(image, load)?[4..].copy_from_slice(&disp.to_le_bytes());
    }
    Ok(applied)
}

/// The stock 3840x2160 output with the scene drawn at `scale` of it (stock:
/// 2/3, a 2560x1440 scene): only the temporal scene scale is changed, the
/// title's own temporal pass still scales the scene up to the output and the
/// interface keeps its stock layout. Returns the scene's size.
pub(super) fn prepare_scene_scale(image: &mut PreparedImage, scale: f32) -> Result<(u32, u32)> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the scene scale is only known for the retail build {RETAIL_BUILD}"
    );
    ensure!((0.25..=1.0).contains(&scale), "scene scale {scale} outside 0.25..=1");
    let field = field::<4>(image, TEMPORAL_SCALE)?;
    ensure!(*field == (2.0f32 / 3.0).to_le_bytes(), "unexpected Series X temporal scene scale");
    *field = scale.to_le_bytes();
    Ok(((3840.0 * scale) as u32, (2160.0 * scale) as u32))
}

fn field<const N: usize>(image: &mut PreparedImage, rva: u32) -> Result<&mut [u8; N]> {
    let offset = image.info.rva_to_file_offset(rva).context("display profile field missing")? as usize;
    image
        .bytes
        .get_mut(offset..offset + N)
        .context("incomplete display profile field")?
        .try_into()
        .context("invalid display profile field length")
}

fn field_slice(image: &mut PreparedImage, rva: u32, len: usize) -> Result<&mut [u8]> {
    let offset = image.info.rva_to_file_offset(rva).context("display profile field missing")? as usize;
    image.bytes.get_mut(offset..offset + len).context("incomplete display profile field")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With the retail executable named by `VICTORY_DISPLAY_PROFILE_TEST_IMAGE`
    /// (not part of the repository): the four fields hold what a 1440p
    /// output needs, for both scene sizes; without it, nothing is checked.
    #[test]
    fn patches_the_retail_image_for_1440p() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        for (render_1080p, scene) in [(false, (2560, 1440)), (true, (1920, 1080))] {
            let mut image = victory_loader::prepare(&bytes).unwrap();
            assert_eq!(prepare(&mut image, render_1080p, false).unwrap(), scene);
            let mode = *field::<16>(&mut image, SDR_MODE).unwrap();
            assert_eq!(mode[..4], WIDTH.to_le_bytes());
            assert_eq!(mode[4..8], HEIGHT.to_le_bytes());
            let scale = f32::from_le_bytes(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap());
            assert_eq!((WIDTH as f32 * scale) as u32, scene.0);
            let load = *field::<8>(&mut image, UI_VIEWPORT_LOAD).unwrap();
            let disp = i32::from_le_bytes(load[4..].try_into().unwrap());
            assert_eq!(UI_VIEWPORT_LOAD.wrapping_add(8).wrapping_add_signed(disp), SDR_MODE);
            // Patched once, the image is no longer the stock one: refused.
            assert!(prepare(&mut image, render_1080p, false).is_err());
        }
    }

    /// With the retail executable (as above): each interface load reads a
    /// constant 1.5 times smaller than stock, from padding that was int3;
    /// a second application is refused; an unknown part writes nothing.
    #[test]
    fn interface_scale_loads_read_the_output_reference() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let mut image = victory_loader::prepare(&bytes).unwrap();
        prepare(&mut image, true, false).unwrap();
        let before = image.bytes.clone();
        assert!(prepare_interface(&mut image, "canvas,bogus").is_err());
        assert!(image.bytes == before);
        assert_eq!(prepare_interface(&mut image, "canvas, anchor").unwrap(), ["canvas", "anchor"]);
        let read = |image: &mut PreparedImage, load: u32| {
            let at = *field::<8>(image, load).unwrap();
            let disp = i32::from_le_bytes(at[4..].try_into().unwrap());
            f32::from_le_bytes(*field::<4>(image, load.wrapping_add(8).wrapping_add_signed(disp)).unwrap())
        };
        assert_eq!(read(&mut image, CANVAS_SCALE_LOAD), 1.0 / 2160.0 / 1.5);
        assert_eq!(read(&mut image, ANCHOR_WIDTH_LOAD), 1.0 / 3840.0 / 1.5);
        assert_eq!(read(&mut image, ANCHOR_HEIGHT_LOAD), 1.0 / 2160.0 / 1.5);
        // Only the load's address operand changed, the instruction is kept.
        assert_eq!(field::<8>(&mut image, CANVAS_SCALE_LOAD).unwrap()[..4], CANVAS_SCALE_STOCK[..4]);
        assert!(prepare_interface(&mut image, "canvas").is_err());
    }

    /// With the retail executable (as above): with the interface plane the
    /// three code sites hold their replacements, the Settings viewport load
    /// is still stock, the SDR mode is 2560x1440, the reservation covers two
    /// 1440p and two 4K buffers, and a second application is refused;
    /// without it the three sites are still stock.
    #[test]
    fn interface_plane_sites_take_the_two_plane_path() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let mut image = victory_loader::prepare(&bytes).unwrap();
        assert_eq!(prepare(&mut image, false, true).unwrap(), (WIDTH, HEIGHT));
        for site in UI_PLANE_SITES {
            let new = (site.new)();
            assert_eq!(new.len(), site.stock.len(), "{}", site.name);
            assert_eq!(field_slice(&mut image, site.rva, site.stock.len()).unwrap(), &new[..], "{}", site.name);
        }
        assert_eq!(*field::<8>(&mut image, UI_VIEWPORT_LOAD).unwrap(), STOCK_UI_VIEWPORT_LOAD);
        let mode = *field::<16>(&mut image, SDR_MODE).unwrap();
        assert_eq!(mode[..4], WIDTH.to_le_bytes());
        assert_eq!(mode[4..8], HEIGHT.to_le_bytes());
        let expected = (2 * scanout_buffer_size(WIDTH, HEIGHT).unwrap()
            + 2 * scanout_buffer_size(UI_PLANE_WIDTH, UI_PLANE_HEIGHT).unwrap())
        .next_multiple_of(2 << 20);
        let reservation = *field::<5>(&mut image, SCANOUT_RESERVATION).unwrap();
        assert_eq!(reservation[0], 0xb9);
        assert_eq!(u32::from_le_bytes(reservation[1..].try_into().unwrap()) as u64, expected);
        assert!(prepare(&mut image, false, true).is_err());

        let mut image = victory_loader::prepare(&bytes).unwrap();
        prepare(&mut image, false, false).unwrap();
        for site in UI_PLANE_SITES {
            assert_eq!(field_slice(&mut image, site.rva, site.stock.len()).unwrap(), site.stock, "{}", site.name);
        }
    }
}
