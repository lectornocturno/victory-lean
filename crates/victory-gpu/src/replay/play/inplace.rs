//! Buffers over title memory in place, placed again by their title address.
//!
//! The host layer opens heaps on title memory and places buffers in them;
//! buffers over the same title memory then share bytes. The recorder knows
//! a heap opened from memory by its object's address, and such heaps die
//! and others take the same address: captures made before the recorder
//! followed their end name one heap for buffers of unrelated title memory
//! (in a city capture, 7,436 of 13,168 such buffers were in heaps that also
//! held buffers of other memory at the same offsets), and in the replay
//! what the CPU wrote to one landed in the others. The buffers' names say
//! which title memory each is over (`title memory <start>+<len> in place`,
//! the buffer's first byte at `start`): buffers over overlapping memory go
//! into one heap of the replay's, at their offsets in it.

use super::*;

/// A stretch of title memory that buffers in place overlap.
pub(super) struct Stretch {
    pub(super) start: u64,
    pub(super) end: u64,
    /// A heap one of its buffers was recorded in (for its properties).
    pub(super) heap: u32,
}

#[derive(Default)]
pub(super) struct InPlace {
    pub(super) stretches: Vec<Stretch>,
    /// Buffer by id: its stretch and offset in it.
    pub(super) at: HashMap<u32, (usize, u64)>,
    /// Recorded heaps that only held buffers placed again.
    emptied: HashSet<u32>,
    pub(super) recorded_heaps: usize,
}

/// The title memory a buffer in place is over, by its name.
pub(super) fn title_memory(name: &str) -> Option<(u64, u64)> {
    let rest = name.strip_prefix("title memory 0x")?.strip_suffix(" in place")?;
    let (start, len) = rest.split_once("+0x")?;
    Some((u64::from_str_radix(start, 16).ok()?, u64::from_str_radix(len, 16).ok()?))
}

impl InPlace {
    /// Heap ids of the replay's own heaps (no recorded heap has one).
    pub(super) fn heap_id(stretch: usize) -> u32 {
        u32::MAX - 1 - stretch as u32
    }

    pub(super) fn of(frame: &wire::Frame) -> InPlace {
        if std::env::var("VICTORY_REPLAY_INPLACE").is_ok_and(|v| v == "recorded") {
            return InPlace::default();
        }
        let mut spans: Vec<(u64, u64, u32, u32)> = Vec::new();
        let mut kept = HashSet::new();
        let mut placed = HashSet::new();
        for r in &frame.resources {
            let Place::Placed { heap, .. } = r.place else {
                continue;
            };
            match title_memory(&r.name) {
                Some((start, len))
                    if r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0
                        && start % (64 << 10) == 0
                        && len == r.desc.width =>
                {
                    spans.push((start, start + len, r.id, heap));
                    placed.insert(heap);
                }
                _ => _ = kept.insert(heap),
            }
        }
        spans.sort_unstable();
        let mut out = InPlace {
            recorded_heaps: placed.len(),
            ..Default::default()
        };
        for (start, end, id, heap) in spans {
            let end = end.next_multiple_of(64 << 10);
            match out.stretches.last_mut() {
                Some(s) if start < s.end => s.end = s.end.max(end),
                _ => out.stretches.push(Stretch { start, end, heap }),
            }
            let i = out.stretches.len() - 1;
            out.at.insert(id, (i, start - out.stretches[i].start));
        }
        out.emptied = placed.difference(&kept).copied().collect();
        out
    }

    /// Whether a recorded heap is of no use: everything in it is placed
    /// again.
    pub(super) fn empties(&self, heap: u32) -> bool {
        self.emptied.contains(&heap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_say_the_memory() {
        assert_eq!(
            title_memory("title memory 0xd9f800000+0x400000 in place"),
            Some((0xd9f800000, 0x400000))
        );
        assert_eq!(title_memory("title memory 0xd9f800000+0x400000"), None);
        assert_eq!(title_memory("list scratch"), None);
    }
}
