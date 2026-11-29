//! Just enough PNG for the bench: decode 8-bit, non-interlaced grey, grey +
//! alpha, RGB and RGBA images (every filter type) to RGB; encode RGB (for
//! tests and tools). The workspace has no image crate; zlib-rs does the
//! deflate.

use anyhow::{Context, Result, bail, ensure};

/// An image of `w * h` pixels of 8-bit RGB, rows top to bottom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rgb {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

impl Rgb {
    /// A `w * h` image filled with one colour.
    pub fn filled(w: u32, h: u32, rgb: [u8; 3]) -> Self {
        let data = rgb.repeat(w as usize * h as usize);
        Self { w, h, data }
    }

    pub fn pixel_mut(&mut self, x: u32, y: u32) -> &mut [u8] {
        let i = (y as usize * self.w as usize + x as usize) * 3;
        &mut self.data[i..i + 3]
    }
}

const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Reads a PNG file into RGB (alpha dropped).
pub fn read(path: &std::path::Path) -> Result<Rgb> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    decode(&bytes).with_context(|| format!("decoding {}", path.display()))
}

pub fn decode(bytes: &[u8]) -> Result<Rgb> {
    ensure!(bytes.len() > 8 && &bytes[..8] == SIGNATURE, "not a PNG");
    let mut at = 8;
    let mut header = None;
    let mut idat = Vec::new();
    while at + 8 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[at..at + 4].try_into()?) as usize;
        let kind = &bytes[at + 4..at + 8];
        let data = bytes.get(at + 8..at + 8 + len).context("truncated chunk")?;
        match kind {
            b"IHDR" => header = Some(data.to_vec()),
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
        at += 12 + len;
    }
    let header = header.context("no IHDR")?;
    ensure!(header.len() == 13, "bad IHDR");
    let w = u32::from_be_bytes(header[0..4].try_into()?);
    let h = u32::from_be_bytes(header[4..8].try_into()?);
    let (depth, colour, interlace) = (header[8], header[9], header[12]);
    ensure!(depth == 8, "bit depth {depth} not supported (8 only)");
    ensure!(interlace == 0, "interlaced PNG not supported");
    let bpp = match colour {
        0 => 1,
        2 => 3,
        4 => 2,
        6 => 4,
        _ => bail!("colour type {colour} not supported"),
    };
    let stride = w as usize * bpp;
    let size = (stride + 1) * h as usize;
    let mut raw = vec![0u8; size];
    let (out, rc) = zlib_rs::decompress_slice(&mut raw, &idat, zlib_rs::InflateConfig::default());
    ensure!(rc == zlib_rs::ReturnCode::Ok, "inflate failed: {rc:?}");
    ensure!(out.len() == size, "image data is {} bytes, want {size}", out.len());

    let mut pixels = vec![0u8; stride * h as usize];
    for y in 0..h as usize {
        let filter = raw[y * (stride + 1)];
        let line = &raw[y * (stride + 1) + 1..(y + 1) * (stride + 1)];
        let (done, rest) = pixels.split_at_mut(y * stride);
        let prev = if y == 0 { None } else { Some(&done[(y - 1) * stride..]) };
        let cur = &mut rest[..stride];
        for i in 0..stride {
            let a = if i >= bpp { cur[i - bpp] } else { 0 };
            let b = prev.map_or(0, |p| p[i]);
            let c = if i >= bpp { prev.map_or(0, |p| p[i - bpp]) } else { 0 };
            let predicted = match filter {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                4 => paeth(a, b, c),
                _ => bail!("bad filter type {filter} in row {y}"),
            };
            cur[i] = line[i].wrapping_add(predicted);
        }
    }

    let data = match colour {
        2 => pixels,
        6 => pixels.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect(),
        0 => pixels.iter().flat_map(|&g| [g, g, g]).collect(),
        _ => pixels.chunks_exact(2).flat_map(|p| [p[0], p[0], p[0]]).collect(),
    };
    Ok(Rgb { w, h, data })
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let (pa, pb, pc) = ((p - i16::from(a)).abs(), (p - i16::from(b)).abs(), (p - i16::from(c)).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// A PNG of the image (8-bit RGB, filter 0 on every row).
pub fn encode(image: &Rgb) -> Vec<u8> {
    let row = image.w as usize * 3;
    let mut raw = Vec::with_capacity((row + 1) * image.h as usize);
    for line in image.data.chunks_exact(row.max(1)) {
        raw.push(0);
        raw.extend_from_slice(line);
    }
    let mut png = SIGNATURE.to_vec();
    let mut header = Vec::new();
    header.extend(image.w.to_be_bytes());
    header.extend(image.h.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &header);
    let mut compressed = vec![0u8; zlib_rs::compress_bound(raw.len())];
    let (idat, _) = zlib_rs::compress_slice(&mut compressed, &raw, zlib_rs::DeflateConfig::new(3));
    chunk(&mut png, b"IDAT", idat);
    chunk(&mut png, b"IEND", &[]);
    png
}

pub fn write(path: &std::path::Path, image: &Rgb) -> Result<()> {
    std::fs::write(path, encode(image)).with_context(|| format!("writing {}", path.display()))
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
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    png.extend((!crc).to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(w: u32, h: u32) -> Rgb {
        let mut img = Rgb::filled(w, h, [0, 0, 0]);
        for y in 0..h {
            for x in 0..w {
                img.pixel_mut(x, y).copy_from_slice(&[x as u8, y as u8, (x * y) as u8]);
            }
        }
        img
    }

    #[test]
    fn round_trip() {
        let img = gradient(37, 11);
        assert_eq!(decode(&encode(&img)).unwrap(), img);
    }

    /// Rows with filters 1-4 and RGBA, built by hand.
    #[test]
    fn every_filter_and_alpha() {
        let img = gradient(9, 5);
        let (w, h, bpp) = (9usize, 5usize, 4usize);
        let rgba: Vec<u8> = img.data.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 200]).collect();
        let stride = w * bpp;
        let mut raw = Vec::new();
        for y in 0..h {
            let filter = (y % 5) as u8;
            raw.push(filter);
            for i in 0..stride {
                let x = rgba[y * stride + i];
                let a = if i >= bpp { rgba[y * stride + i - bpp] } else { 0 };
                let b = if y > 0 { rgba[(y - 1) * stride + i] } else { 0 };
                let c = if y > 0 && i >= bpp { rgba[(y - 1) * stride + i - bpp] } else { 0 };
                let p = match filter {
                    0 => 0,
                    1 => a,
                    2 => b,
                    3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                    _ => paeth(a, b, c),
                };
                raw.push(x.wrapping_sub(p));
            }
        }
        let mut png = SIGNATURE.to_vec();
        let mut header = Vec::new();
        header.extend((w as u32).to_be_bytes());
        header.extend((h as u32).to_be_bytes());
        header.extend([8, 6, 0, 0, 0]);
        chunk(&mut png, b"IHDR", &header);
        let mut compressed = vec![0u8; zlib_rs::compress_bound(raw.len())];
        let (idat, _) = zlib_rs::compress_slice(&mut compressed, &raw, zlib_rs::DeflateConfig::new(6));
        chunk(&mut png, b"IDAT", idat);
        chunk(&mut png, b"IEND", &[]);
        assert_eq!(decode(&png).unwrap(), img);
    }
}
