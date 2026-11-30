//! Presented frames as PNG files, to see what reaches the screen (as the old
//! core's `capture.rs`): with `VICTORY_CAPTURE=<folder>`, frames whose number
//! is a power of two and frames listed in `VICTORY_CAPTURE_FRAMES`
//! (comma-separated) are saved as `frame-<n>.png` at half size. Through the
//! player's present hook (`bench::take_presents`), so **every present then
//! waits for the card**: for picture runs only, never for speed runs. Only in
//! builds with diagnostics.

use std::path::PathBuf;
use std::sync::OnceLock;

fn folder() -> Option<&'static PathBuf> {
    static FOLDER: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOLDER.get_or_init(|| std::env::var_os("VICTORY_CAPTURE").map(PathBuf::from)).as_ref()
}

fn listed(n: u64) -> bool {
    static LIST: OnceLock<Vec<u64>> = OnceLock::new();
    LIST.get_or_init(|| {
        std::env::var("VICTORY_CAPTURE_FRAMES").unwrap_or_default().split(',').filter_map(|f| f.trim().parse().ok()).collect()
    })
    .contains(&n)
}

/// Installs the hook when a capture folder is set (diagnostics builds; at
/// host device creation). A player that sets its own hook first keeps it.
pub(crate) fn init() {
    if cfg!(feature = "diagnostics") && folder().is_some() {
        tracing::warn!("frame capture on (VICTORY_CAPTURE): every present waits for the card; not a speed run");
        crate::bench::take_presents(save_present);
    }
}

/// The hook: saves the frames wanted (8-bit RGBA or BGRA rows).
fn save_present(n: u64, width: u32, height: u32, format: u32, pitch: usize, rows: &[u8]) {
    if !(n.is_power_of_two() || listed(n)) {
        return;
    }
    let Some(folder) = folder() else { return };
    // DXGI B8G8R8A8 (87, 91) is BGRA; the swap chain's R8G8B8A8 (28) RGBA.
    let bgra = matches!(format, 87 | 91);
    let path = folder.join(format!("frame-{n}.png"));
    match std::fs::write(&path, png_half(width, height, pitch, bgra, rows)) {
        Ok(()) => tracing::info!(path = %path.display(), "frame saved"),
        Err(e) => tracing::warn!(error = %e, path = %path.display(), "frame not saved"),
    }
}

/// A PNG of the rows at half size, RGB, in stored (uncompressed) blocks.
pub(crate) fn png_half(width: u32, height: u32, pitch: usize, bgra: bool, rows: &[u8]) -> Vec<u8> {
    let (w, h) = ((width / 2).max(1), (height / 2).max(1));
    let mut raw = Vec::with_capacity((w as usize * 3 + 1) * h as usize);
    for y in 0..h as usize {
        raw.push(0);
        let row = (2 * y).min(height.saturating_sub(1) as usize) * pitch;
        for x in 0..w as usize {
            let at = row + (2 * x).min(width.saturating_sub(1) as usize) * 4;
            let p = rows.get(at..at + 3).unwrap_or(&[0, 0, 0]);
            if bgra {
                raw.extend([p[2], p[1], p[0]]);
            } else {
                raw.extend_from_slice(p);
            }
        }
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend(w.to_be_bytes());
    header.extend(h.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &header);
    chunk(&mut png, b"IDAT", &zlib_stored(&raw));
    chunk(&mut png, b"IEND", &[]);
    png
}

/// A zlib stream of stored deflate blocks.
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut blocks = data.chunks(65535).peekable();
    if blocks.peek().is_none() {
        out.extend([1, 0, 0, 0xff, 0xff]);
    }
    while let Some(b) = blocks.next() {
        out.push(u8::from(blocks.peek().is_none()));
        let len = b.len() as u16;
        out.extend(len.to_le_bytes());
        out.extend((!len).to_le_bytes());
        out.extend_from_slice(b);
    }
    let (mut a, mut s) = (1u32, 0u32);
    for &x in data {
        a = (a + u32::from(x)) % 65521;
        s = (s + a) % 65521;
    }
    out.extend(((s << 16) | a).to_be_bytes());
    out
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend((data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend(kind);
    png.extend(data);
    let mut crc = !0u32;
    for &b in &png[start..] {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    png.extend((!crc).to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Odd sizes; a stored stream decodes back to its data (checked by hand:
    /// block headers, lengths, Adler-32 of "abc" = 0x024d0127).
    #[test]
    fn a_stored_zlib_stream_is_well_formed() {
        let z = zlib_stored(b"abc");
        assert_eq!(z, vec![0x78, 0x01, 1, 3, 0, 0xfc, 0xff, b'a', b'b', b'c', 0x02, 0x4d, 0x01, 0x27]);
        let big = vec![7u8; 70_001];
        let z = zlib_stored(&big);
        assert_eq!(z.len(), 2 + 5 + 65535 + 5 + (70_001 - 65535) + 4);
        assert_eq!(z[2], 0, "first block not final");
        assert_eq!(z[2 + 5 + 65535], 1, "second block final");
    }

    #[test]
    fn half_size_png_has_its_header() {
        let rows = vec![200u8; 7 * 4 * 5];
        let png = png_half(7, 5, 7 * 4, false, &rows);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[16..24], &[0, 0, 0, 3, 0, 0, 0, 2]);
    }
}
