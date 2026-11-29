//! A 2560x1440 SDR display for the supported Series X retail image (the title
//! 1.0.2.1): the title presents at 3840x2160 on Series X, its scene drawn at
//! 2560x1440 and scaled up by its own temporal pass. With the Series X
//! profile (a 1920x1080 scene scaled to 1440p) the image's SDR display mode,
//! the scanout reservation, the temporal scene scale and the interface's
//! size code are patched before it is mapped: the title then makes a 1440p
//! output with its interface on a 3840x2160 plane of its own, and no 4K pass
//! runs.
//!
//! From DexNom's fork (DexNom/VIctory, `apps/victory/src/native_1440p.rs`,
//! GPL-3.0-or-later), its native 1440p part only, as carried by
//! trustno1-coder/VIctory-NVIDIA and fxceless/victory-fork (6b3ce6ce); the
//! interface plane is ours. Every field is checked against the stock bytes
//! first: another build is refused, not patched.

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

/// Patches `image` for a 2560x1440 output; the scene is drawn at 1920x1080,
/// and the interface on a plane of its own at 3840x2160 (see
/// [`UI_PLANE_SITES`]), presented over the 2560x1440 scene plane. Returns
/// the scene's size.
pub(super) fn prepare(image: &mut PreparedImage) -> Result<(u32, u32)> {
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
    for site in UI_PLANE_SITES {
        ensure!(field_slice(image, site.rva, site.stock.len())? == site.stock, "unexpected {} code", site.name);
    }

    let mode = field::<16>(image, SDR_MODE)?;
    mode[..4].copy_from_slice(&WIDTH.to_le_bytes());
    mode[4..8].copy_from_slice(&HEIGHT.to_le_bytes());

    // Two 64 KiB-aligned, tiled RGBA8 scanout buffers, and two more at
    // 3840x2160 for the interface plane. The reservation is rounded to 2 MiB,
    // matching the title's allocation check.
    let buffers =
        2 * scanout_buffer_size(WIDTH, HEIGHT)? + 2 * scanout_buffer_size(UI_PLANE_WIDTH, UI_PLANE_HEIGHT)?;
    let pool_size = u32::try_from(buffers.next_multiple_of(2 << 20))?;
    field::<5>(image, SCANOUT_RESERVATION)?[1..].copy_from_slice(&pool_size.to_le_bytes());

    let (render_width, render_height) = (1920, 1080);
    *field::<4>(image, TEMPORAL_SCALE)? = (render_width as f32 / WIDTH as f32).to_le_bytes();

    // A real 3840x2160 interface plane: the Settings viewport load of the
    // second size stays stock, it is the right one.
    for site in UI_PLANE_SITES {
        let new = (site.new)();
        debug_assert_eq!(new.len(), site.stock.len());
        field_slice(image, site.rva, site.stock.len())?.copy_from_slice(&new);
    }
    Ok((render_width, render_height))
}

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
