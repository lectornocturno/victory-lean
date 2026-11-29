//! LEAN-SWEEP: what is left of the notes of the indirect executions a list
//! ran, kept for device-removed reports with breadcrumbs (no longer made):
//! the kind other partitions still pass and the slot finder they still call.

/// The kind of a direct mesh dispatch.
pub(crate) const DIRECT: u32 = u32::MAX;

/// The heap slots the user data may name, for the report to describe: the
/// words that are slots as they are, and the slots from where a word is a
/// table's byte offset (32 bytes a descriptor), `table` of them.
#[allow(dead_code)] // LEAN-SWEEP: its one caller in another partition is dead too.
pub(crate) fn slots(words: &[u32], count: u32, table: u32) -> Vec<(usize, u32)> {
    let mut out = Vec::new();
    for (i, &word) in words.iter().enumerate() {
        if word > 0 && word < count && word % 32 != 0 {
            out.push((i, word));
        }
        if word % 32 == 0 && word / 32 > 16 && word / 32 < count {
            out.extend((0..table).map(|k| (i, word / 32 + k)).filter(|s| s.1 < count));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A table's byte offset names the slots from it on; a small word that
    /// is no multiple of a descriptor's bytes names its own slot.
    #[test]
    fn user_data_names_slots() {
        let words = [0, 0x2549f40, 0x20, 0x11, 0x26f1, 0xffff_ffff];
        let slots = slots(&words, 1_245_184, 2);
        assert_eq!(slots, [(1, 0x2549f40 / 32), (1, 0x2549f40 / 32 + 1), (3, 0x11), (4, 0x26f1)]);
    }
}
