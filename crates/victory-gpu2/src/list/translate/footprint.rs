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

    /// Bytes per element of its format and the element's width in texels
    /// (4 for block compression): the title's own format, by which its
    /// buffer is laid out (the console's 3-byte depth formats, which the host
    /// holds as 4, then differ from any host texture and are left out).
    pub(crate) fn element_block(&self) -> Option<(u64, u64)> {
        crate::resource::sizes::element(self.format)
    }

    /// Bytes per element of its format (a block for block compression).
    pub(crate) fn element(&self) -> Option<u64> {
        self.element_block().map(|(b, _)| b)
    }

    /// The bytes it spans in its buffer from its offset: every row pitched
    /// but the last. None for an empty or unknown footprint, or a pitch
    /// shorter than a row.
    pub(crate) fn span(&self) -> Option<u64> {
        let (element, block) = self.element_block()?;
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

    /// Rows of blocks it has (every slice's).
    fn lines(&self) -> Option<u64> {
        let (_, block) = self.element_block()?;
        Some(u64::from(self.height).div_ceil(block) * u64::from(self.depth))
    }

    /// The row pitch the host is given: the title's, but for a footprint of
    /// one row, where the pitch places nothing, the next multiple of 256
    /// (the exposure's read-backs are one row each).
    pub(crate) fn host_pitch(&self) -> u32 {
        match self.lines() {
            Some(1) => self.row_pitch.max(1).next_multiple_of(PITCH as u32),
            _ => self.row_pitch,
        }
    }

    /// Whether the host takes it placed at buffer address `address` (its
    /// offset added): D3D12's 512-byte placement and 256-byte pitch, or,
    /// where the host says it copies with unrestricted pitch
    /// (`UnrestrictedBufferTextureCopyPitchSupported`), both on the
    /// element (Vulkan's `bufferOffset` and `bufferRowLength` rule). Either
    /// way the pitch is a whole number of elements (the host divides it by
    /// the element), and the element a power of two: the mirror keeps an
    /// address modulo 64 KiB only, so only a power of two's alignment is the
    /// same at the title address and at its mirror offset (12-byte elements
    /// are left out; review of C5).
    pub(crate) fn fits(&self, address: u64, unrestricted: bool) -> bool {
        let pitch = u64::from(self.host_pitch());
        let Some(element) = self.element().filter(|e| e.is_power_of_two()) else { return false };
        if !pitch.is_multiple_of(element) {
            return false;
        }
        if address.is_multiple_of(PLACEMENT) && pitch.is_multiple_of(PITCH) {
            return true;
        }
        // (The offset on the element and on 4 bytes, the stricter of
        // Vulkan's rules for colour and for depth: stricter only leaves out.)
        unrestricted && address.is_multiple_of(element.max(4))
    }
}

impl Footprint {
    /// The bytes a copy writes into it, when they are one run: the copy's
    /// region (`size`: width, height, depth in texels) placed at `corner`.
    /// (offset from the footprint's start, length), or None when the region
    /// is empty, leaves the footprint, or writes rows with gaps between them
    /// (a landing that stores one run would store the gaps too).
    pub(crate) fn written(&self, corner: (u32, u32, u32), size: (u32, u32, u32)) -> Option<(u64, u64)> {
        let (element, block) = self.element_block()?;
        let ((x, y, z), (w, h, d)) = (corner, size);
        if w == 0 || h == 0 || d == 0 || x.checked_add(w)? > self.width || y.checked_add(h)? > self.height || z.checked_add(d)? > self.depth {
            return None;
        }
        if u64::from(x) % block != 0 || u64::from(y) % block != 0 {
            return None;
        }
        let pitch = u64::from(self.row_pitch);
        let rows_per_slice = u64::from(self.height).div_ceil(block);
        let (row, rows) = (u64::from(w).div_ceil(block) * element, u64::from(h).div_ceil(block));
        let start = u64::from(z) * rows_per_slice * pitch + u64::from(y) / block * pitch + u64::from(x) / block * element;
        let one_run = d == 1 && (rows == 1 || row == pitch);
        one_run.then_some((start, pitch * (rows - 1) + row))
    }
}

/// C5: where in a staging piece `[a, a + whole)` (16-aligned) a run of
/// `own` bytes (a multiple of 16) goes so that the footprint holding it, which
/// begins `before` bytes earlier, starts on `align`: the first place on 16
/// bytes with room for the run, not before the buffer's start. None when
/// there is none.
pub(crate) fn staged_place(a: u64, whole: u64, own: u64, before: u64, align: u64) -> Option<u64> {
    if align == 0 || !a.is_multiple_of(16) || own > whole {
        return None;
    }
    (a..=a + (whole - own)).step_by(16).find(|&p| p >= before && (p - before).is_multiple_of(align))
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
        // Placement is 512 bytes, not 256, without unrestricted copies.
        assert!(!f.fits(0x10_0100, false));
        assert!(f.fits(0x10_0100, true));
        assert!(f.fits(0x10_0010, true));
        // Off its element: never.
        assert!(!f.fits(0x10_0008, true));
        // A pitch off 256 needs unrestricted copies, and the element.
        let g = fp(RGBA32F, 5, 2, 1, 80);
        assert!(!g.fits(0x10_0000, false));
        assert!(g.fits(0x10_0000, true));
        assert!(!fp(RGBA32F, 5, 2, 1, 88).fits(0x10_0000, true));
        // Unknown formats: never.
        assert!(!fp(0, 1, 1, 1, 256).fits(0, true));
        // 12-byte elements: never (their alignment is not the mirror's).
        const RGB32F: u32 = 6;
        assert!(!fp(RGB32F, 4, 2, 1, 768).fits(0x10_0000, true));
        // The console's 3-byte depth: laid out at 3 bytes, never placed.
        assert_eq!(fp(118, 4, 2, 1, 12).span(), Some(24));
        assert!(!fp(118, 4, 2, 1, 12).fits(0x10_0000, true));
        // Small elements: the offset on 4 bytes too.
        const R8: u32 = 61;
        const R16: u32 = 56;
        assert!(fp(R8, 3, 2, 1, 3).fits(0x10_0004, true));
        assert!(!fp(R8, 3, 2, 1, 3).fits(0x10_0002, true));
        assert!(!fp(R16, 3, 2, 1, 6).fits(0x10_0002, true));
        assert!(fp(R16, 3, 2, 1, 6).fits(0x10_0008, true));
    }

    #[test]
    fn written_bytes_are_one_run_or_none() {
        // The exposure's: one row, all of it.
        assert_eq!(fp(RGBA32F, 5, 1, 1, 256).written((0, 0, 0), (5, 1, 1)), Some((0, 80)));
        // Part of a row at a corner.
        assert_eq!(fp(RGBA32F, 8, 4, 1, 256).written((2, 3, 0), (3, 1, 1)), Some((3 * 256 + 32, 48)));
        // Whole rows packed tight: one run.
        assert_eq!(fp(RGBA32F, 4, 3, 1, 64).written((0, 1, 0), (4, 2, 1)), Some((64, 128)));
        // Rows with gaps, or two slices: none.
        assert_eq!(fp(RGBA32F, 4, 3, 1, 256).written((0, 0, 0), (4, 2, 1)), None);
        assert_eq!(fp(RGBA32F, 2, 1, 2, 32).written((0, 0, 0), (2, 1, 2)), None);
        // A slice further in.
        assert_eq!(fp(RGBA32F, 2, 3, 2, 32).written((0, 0, 1), (2, 1, 1)), Some((96, 32)));
        // Blocks: two blocks of BC1 in the second block row.
        assert_eq!(fp(BC1, 16, 8, 1, 256).written((4, 4, 0), (8, 4, 1)), Some((256 + 8, 16)));
        // Off a block, empty, or past the footprint: none.
        assert_eq!(fp(BC1, 16, 8, 1, 256).written((2, 0, 0), (4, 4, 1)), None);
        assert_eq!(fp(RGBA32F, 5, 1, 1, 256).written((0, 0, 0), (0, 1, 1)), None);
        assert_eq!(fp(RGBA32F, 5, 1, 1, 256).written((3, 0, 0), (3, 1, 1)), None);
    }

    #[test]
    fn a_staged_run_puts_its_footprint_on_the_hosts_placement() {
        // The exposure's: the run is the footprint's start.
        assert_eq!(staged_place(0x1000, 96, 80, 0, 16), Some(0x1000));
        // 512 without unrestricted copies: the piece slides.
        assert_eq!(staged_place(0x1010, 512 + 80, 80, 0, 512), Some(0x1200));
        // The run 48 bytes into its footprint, on 16-byte elements.
        assert_eq!(staged_place(0x1000, 96, 48, 48, 16), Some(0x1000));
        assert_eq!(staged_place(0x1000, 528, 48, 48, 512), Some(0x1030));
        // Not before the buffer's start.
        assert_eq!(staged_place(0, 96, 48, 48, 16), Some(48));
        assert_eq!(staged_place(0, 48, 48, 48, 16), None);
        // A run off 16 inside its footprint cannot sit on a 16-byte piece at a 16-byte placement.
        assert_eq!(staged_place(0x1000, 64, 16, 4, 16), None);
        // ... but can at a 4-byte one.
        assert_eq!(staged_place(0x1000, 64, 16, 4, 4), Some(0x1000));
        // No room past the run.
        assert_eq!(staged_place(0x1010, 80, 80, 0, 512), None);
    }

    #[test]
    fn one_row_takes_any_pitch() {
        // One row: the pitch places nothing; the host is given 256.
        let f = fp(RGBA32F, 5, 1, 1, 80);
        assert_eq!(f.host_pitch(), 256);
        assert!(f.fits(0x10_0000, false));
        assert_eq!(f.span(), Some(80));
        // One row of blocks (BC1, 4 texels high).
        assert_eq!(fp(BC1, 8, 4, 1, 16).host_pitch(), 256);
        // Two rows, or two slices: the title's pitch.
        assert_eq!(fp(RGBA32F, 5, 2, 1, 80).host_pitch(), 80);
        assert_eq!(fp(RGBA32F, 5, 1, 2, 80).host_pitch(), 80);
        // A pitch past 256 on one row: its own next multiple.
        assert_eq!(fp(RGBA32F, 20, 1, 1, 320).host_pitch(), 512);
    }
}
