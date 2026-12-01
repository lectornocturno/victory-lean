//! C5: the placed footprints of copies between a buffer and a texture
//! (`CopyTextureRegion` with one side a buffer), as the recording keeps
//! them, and the host's rules for one placed in the mirror.
//!
//! A footprint's buffer side is title memory: the copy runs on the card
//! straight between the mirror and the host texture, at the title's own
//! offset and pitch (the mirror keeps title addresses modulo 64 KiB, so an
//! address's alignment is its mirror offset's). Nothing is repacked: a
//! footprint the host cannot take as placed is left out, counted.

/// A copy location's placed footprint, from the recording's words (the
/// title's `D3D12_TEXTURE_COPY_LOCATION`: resource, type, then offset,
/// format and width, height and depth, row pitch).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Footprint {
    pub(crate) offset: u64,
    pub(crate) format: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) depth: u32,
    pub(crate) row_pitch: u32,
}

/// D3D12's placement rules without unrestricted copies.
pub(crate) const PLACEMENT: u64 = 512;
pub(crate) const PITCH: u64 = 256;

impl Footprint {
    /// The footprint of the location at word `at` of `w` (6 words a location).
    pub(crate) fn parse(w: &[u64], at: usize) -> Footprint {
        let word = |i: usize| w.get(at + i).copied().unwrap_or(0);
        Footprint {
            offset: word(2),
            format: word(3) as u32,
            width: (word(3) >> 32) as u32,
            height: word(4) as u32,
            depth: (word(4) >> 32) as u32,
            row_pitch: word(5) as u32,
        }
    }

    /// Bytes per element of its format (a block for block compression).
    pub(crate) fn element(&self) -> Option<u64> {
        crate::resource::sizes::element(crate::texture::desc::pc_format(self.format)).map(|(b, _)| b)
    }

    /// The bytes it spans in its buffer from its offset: every row pitched
    /// but the last. None for an empty or unknown footprint, or a pitch
    /// shorter than a row.
    pub(crate) fn span(&self) -> Option<u64> {
        let (element, block) = crate::resource::sizes::element(crate::texture::desc::pc_format(self.format))?;
        if self.width == 0 || self.height == 0 || self.depth == 0 {
            return None;
        }
        let row = u64::from(self.width).div_ceil(block) * element;
        if u64::from(self.row_pitch) < row {
            return None;
        }
        let lines = u64::from(self.height).div_ceil(block) * u64::from(self.depth);
        Some(u64::from(self.row_pitch) * (lines - 1) + row)
    }

    /// Whether the host takes it placed at buffer address `address` (its
    /// offset added): D3D12's 512-byte placement and 256-byte pitch, or,
    /// where the host says it copies with unrestricted pitch
    /// (`UnrestrictedBufferTextureCopyPitchSupported`), both on the
    /// element (Vulkan's `bufferOffset` and `bufferRowLength` rule).
    pub(crate) fn fits(&self, address: u64, unrestricted: bool) -> bool {
        let pitch = u64::from(self.row_pitch);
        if address.is_multiple_of(PLACEMENT) && pitch.is_multiple_of(PITCH) {
            return true;
        }
        let Some(element) = self.element() else { return false };
        // (The offset on the element and on 4 bytes, the stricter of
        // Vulkan's rules for colour and for depth: stricter only leaves out.)
        let place = if element.is_multiple_of(4) { element } else if element.is_multiple_of(2) { element * 2 } else { element * 4 };
        unrestricted && element != 0 && address.is_multiple_of(place) && pitch.is_multiple_of(element)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RGBA32F: u32 = 2;
    const BC1: u32 = 71;

    fn fp(format: u32, width: u32, height: u32, depth: u32, row_pitch: u32) -> Footprint {
        Footprint { offset: 0, format, width, height, depth, row_pitch }
    }

    #[test]
    fn a_footprint_is_read_from_its_location_words() {
        // resource, type, offset, format | width << 32, height | depth << 32, pitch
        let w = [7, 1, 0x1200, u64::from(RGBA32F) | 5 << 32, 1 | 1 << 32, 256];
        assert_eq!(Footprint::parse(&w, 0), Footprint { offset: 0x1200, format: RGBA32F, width: 5, height: 1, depth: 1, row_pitch: 256 });
        // A location further on, and missing words read as 0.
        let mut v = vec![0u64; 8];
        v.extend_from_slice(&w);
        assert_eq!(Footprint::parse(&v, 8).width, 5);
        assert_eq!(Footprint::parse(&w[..3], 0).row_pitch, 0);
    }

    #[test]
    fn the_span_pitches_every_row_but_the_last() {
        // The exposure read-backs' shapes: 5x1 and 1x1 RGBA32F.
        assert_eq!(fp(RGBA32F, 5, 1, 1, 256).span(), Some(80));
        assert_eq!(fp(RGBA32F, 1, 1, 1, 16).span(), Some(16));
        // Rows and slices.
        assert_eq!(fp(RGBA32F, 4, 3, 2, 256).span(), Some(256 * 5 + 64));
        // Blocks: 9x9 of BC1 is 3x3 blocks of 8 bytes.
        assert_eq!(fp(BC1, 9, 9, 1, 256).span(), Some(256 * 2 + 24));
        // Empty, unknown, or a pitch under a row.
        assert_eq!(fp(RGBA32F, 0, 1, 1, 256).span(), None);
        assert_eq!(fp(0, 4, 4, 1, 256).span(), None);
        assert_eq!(fp(RGBA32F, 5, 2, 1, 64).span(), None);
    }

    #[test]
    fn placement_follows_d3d12_or_the_element_when_unrestricted() {
        let f = fp(RGBA32F, 5, 1, 1, 256);
        assert!(f.fits(0x10_0000, false));
        assert!(!f.fits(0x10_0010, false));
        assert!(f.fits(0x10_0010, true));
        // Off its element: never.
        assert!(!f.fits(0x10_0008, true));
        // A pitch off 256 needs unrestricted copies, and the element.
        let g = fp(RGBA32F, 5, 2, 1, 80);
        assert!(!g.fits(0x10_0000, false));
        assert!(g.fits(0x10_0000, true));
        assert!(!fp(RGBA32F, 5, 2, 1, 88).fits(0x10_0000, true));
        // Unknown formats only on D3D12's own rules.
        assert!(fp(0, 1, 1, 1, 256).fits(0, true));
        assert!(!fp(0, 1, 1, 1, 64).fits(0, true));
        // Small elements: the offset on 4 bytes too.
        const R8: u32 = 61;
        const R16: u32 = 56;
        assert!(fp(R8, 3, 2, 1, 3).fits(0x10_0004, true));
        assert!(!fp(R8, 3, 2, 1, 3).fits(0x10_0002, true));
        assert!(!fp(R16, 3, 2, 1, 6).fits(0x10_0002, true));
        assert!(fp(R16, 3, 2, 1, 6).fits(0x10_0008, true));
    }
}
