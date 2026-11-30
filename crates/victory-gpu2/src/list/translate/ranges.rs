//! The title ranges a host list writes on the card (UAV root views, UAV
//! views reached through tables, copy destinations), gathered per piece on
//! the translation worker and deduplicated: the piece's written ranges,
//! handed over when it is sent and read back by the next harvest
//! (`memory::narrow`: a written entry each, or a part of that harvest's
//! compare).
//! Platform-free, tested natively.
//!
//! Only ranges that overlap are merged: each range lies in one region of
//! the directory (a view or copy never spans two), and two that share a
//! byte share its region, so a merged range is still in one region (the
//! readback entry's rule). Ranges that merely touch are kept apart: they may
//! lie in two regions.

/// Written ranges of one piece: (title address, length).
#[derive(Debug, Default, Clone)]
pub struct Ranges(Vec<(u64, u64)>);

impl Ranges {
    pub fn add(&mut self, address: u64, len: u64) {
        if len > 0 {
            self.0.push((address, len));
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The ranges, overlapping ones merged, by address; the set is emptied.
    pub fn take(&mut self) -> Vec<(u64, u64)> {
        let mut r = std::mem::take(&mut self.0);
        r.sort_unstable();
        let mut out: Vec<(u64, u64)> = Vec::with_capacity(r.len());
        for (a, len) in r {
            let end = a.saturating_add(len);
            if let Some(last) = out.last_mut() {
                let last_end = last.0 + last.1;
                if a < last_end {
                    last.1 = last_end.max(end) - last.0;
                    continue;
                }
            }
            out.push((a, end - a));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_ranges_merge_and_touching_ones_do_not() {
        let mut r = Ranges::default();
        r.add(0x2000, 0x10);
        r.add(0x1000, 0x100);
        r.add(0x1080, 0x101);
        r.add(0x1181, 7);
        r.add(0x1000, 0x100);
        r.add(0x3000, 0);
        assert_eq!(r.take(), vec![(0x1000, 0x181), (0x1181, 7), (0x2000, 0x10)]);
        assert!(r.is_empty());
    }

    #[test]
    fn a_range_inside_another_is_absorbed() {
        let mut r = Ranges::default();
        r.add(0x100, 0x1000);
        r.add(0x200, 3);
        assert_eq!(r.take(), vec![(0x100, 0x1000)]);
    }
}
