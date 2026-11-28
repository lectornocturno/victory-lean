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
pub(super) fn prepare(image: &mut PreparedImage, render_1080p: bool) -> Result<(u32, u32)> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "1440p output is only known for the retail build {RETAIL_BUILD}"
    );

    let mode = field::<16>(image, SDR_MODE)?;
    ensure!(*mode == STOCK_SDR_MODE, "unexpected Series X SDR mode");
    mode[..4].copy_from_slice(&WIDTH.to_le_bytes());
    mode[4..8].copy_from_slice(&HEIGHT.to_le_bytes());

    // Two 64 KiB-aligned, tiled RGBA8 scanout buffers. The reservation is
    // rounded to 2 MiB, matching the title's allocation check.
    let texture = Texture::new(&TextureDesc {
        dimension: Dimension::Tex2d,
        width: WIDTH,
        height: HEIGHT,
        depth_or_array: 1,
        mips: 1,
        format: 28,
        samples: 1,
        swizzle: Swizzle::SW_64KB_D_X,
    })
    .map_err(|error| anyhow::anyhow!("1440p scanout layout: {error:?}"))?;
    let pool_size =
        u32::try_from((texture.size.next_multiple_of(64 * 1024) * 2).next_multiple_of(2 << 20))?;
    let reservation = field::<5>(image, SCANOUT_RESERVATION)?;
    ensure!(*reservation == [0xb9, 0, 0, 0, 4], "unexpected Series X scanout reservation");
    reservation[1..].copy_from_slice(&pool_size.to_le_bytes());

    let scale = field::<4>(image, TEMPORAL_SCALE)?;
    ensure!(*scale == (2.0f32 / 3.0).to_le_bytes(), "unexpected Series X temporal scene scale");
    let (render_width, render_height) = if render_1080p { (1920, 1080) } else { (WIDTH, HEIGHT) };
    *scale = (render_width as f32 / WIDTH as f32).to_le_bytes();

    // Settings lays out its preview panels with a viewport setter of its
    // own that loads the legacy UI size (3840x2160) even when a 1440p UI
    // surface was made: it reads the selected SDR mode instead.
    let viewport = field::<8>(image, UI_VIEWPORT_LOAD)?;
    ensure!(
        *viewport == [0xc5, 0xfb, 0x10, 0x0d, 0x10, 0xf0, 0x13, 0x05],
        "unexpected Settings viewport size load"
    );
    let displacement = (SDR_MODE as i32) - (UI_VIEWPORT_LOAD as i32 + 8);
    viewport[4..].copy_from_slice(&displacement.to_le_bytes());
    Ok((render_width, render_height))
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
            assert_eq!(prepare(&mut image, render_1080p).unwrap(), scene);
            let mode = *field::<16>(&mut image, SDR_MODE).unwrap();
            assert_eq!(mode[..4], WIDTH.to_le_bytes());
            assert_eq!(mode[4..8], HEIGHT.to_le_bytes());
            let scale = f32::from_le_bytes(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap());
            assert_eq!((WIDTH as f32 * scale) as u32, scene.0);
            let load = *field::<8>(&mut image, UI_VIEWPORT_LOAD).unwrap();
            let disp = i32::from_le_bytes(load[4..].try_into().unwrap());
            assert_eq!(UI_VIEWPORT_LOAD.wrapping_add(8).wrapping_add_signed(disp), SDR_MODE);
            // Patched once, the image is no longer the stock one: refused.
            assert!(prepare(&mut image, render_1080p).is_err());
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
        prepare(&mut image, true).unwrap();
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
}
