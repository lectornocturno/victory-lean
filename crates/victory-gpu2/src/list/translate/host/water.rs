//! C5: the water read back (`crate::texback`): water-kind textures a piece's
//! shaders write, noted where the piece's writes are declared, copied into
//! readback staging at the piece's end.

use super::*;

impl Recorder {
    /// The unordered view in slot `handle` (a program's declared unordered
    /// table entry, `bind.rs`): if it shows a water-kind texture, the piece
    /// copies that texture back at its end.
    pub(super) fn note_water(&mut self, handle: u64) {
        let Some(r) = crate::descriptor::unordered_resource(handle) else { return };
        if self.water.contains(&r) || self.not_water.contains(&r) {
            return;
        }
        let Some(d) = crate::resource::describe(crate::resource::ResourceRef(r)) else { return };
        if crate::texture::desc::is_water(d.width, d.height, d.format, d.flags) {
            self.water.push(r);
        } else {
            // (Looked at once a recording: review of C5.)
            self.not_water.insert(r);
        }
    }

    /// At the piece's end (its list still open): every water texture it
    /// wrote, copied into staging; the copy entries land with the batch.
    pub(super) fn water_back(&mut self) {
        use crate::texture::state::host::COPY_SOURCE;
        let water = std::mem::take(&mut self.water);
        if water.is_empty() {
            return;
        }
        let (Some(card), Some(l)) = (self.card, self.open.as_ref().map(|o| o.list.clone())) else {
            count(C::WaterOff, water.len() as u64);
            return;
        };
        for r in water {
            let Some(t) = self.texture(r as u64, Ask::UnorderedView) else {
                count(C::WaterOff, 1);
                continue;
            };
            let target = match crate::texback::target(crate::resource::ResourceRef(r), &t) {
                Ok(x) => x,
                Err(e) => {
                    count(C::WaterOff, 1);
                    once!(e, "translate: a water texture cannot be read back (counted)");
                    continue;
                }
            };
            self.need(&l, &t, ALL, COPY_SOURCE);
            match card.record_texture_back(&l, &t.texture, &target) {
                Ok(index) => {
                    count(C::WaterBack, 1);
                    self.piece.push(index);
                    self.entries.push(index);
                }
                Err(e) => {
                    count(C::WaterOff, 1);
                    once!(%e, "translate: a water texture's read back could not be recorded (counted)");
                }
            }
        }
    }
}
