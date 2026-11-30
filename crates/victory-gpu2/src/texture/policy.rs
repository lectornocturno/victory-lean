//! The texture budget policy (pure): which idle filled textures go, given the
//! card bytes textures take, the budget, and when each was last asked for.
//!
//! The budget counts **all** host textures (those the card writes too, which
//! this policy never evicts: they hold card-written state), so filled
//! textures may use `budget - written`. Tiers follow the old core's
//! `vram_keep` (`victory-gpu` `host.rs`): with room nothing but the long
//! idle goes; near the line idle textures go, least recently used first,
//! down to 85 % of it. A floor (5 s over the budget, longer nearer) keeps what a list or view just asked
//! for.

/// A host texture the policy may let go (its caller has checked that nothing
/// but the registry holds it, and that the title fills it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: u64,
    pub bytes: u64,
    /// Milliseconds (any clock, the same as `now`) when last asked for.
    pub last_used: u64,
}

/// Idle floors by tier, milliseconds.
const NEAR_MS: u64 = 15_000;
const HIGH_MS: u64 = 10_000;
const OVER_MS: u64 = 5_000;

/// (idle a texture must have been for to go, bytes to free: `None` = every
/// texture that idle) for `used` bytes against `budget` (0: no budget).
pub fn tier(budget: u64, used: u64, idle_ms: u64) -> (u64, Option<u64>) {
    if budget == 0 {
        return (idle_ms, None);
    }
    let pct = u128::from(used) * 100 / u128::from(budget);
    let down = used.saturating_sub(budget / 100 * 85);
    match pct {
        0..=87 => (idle_ms, None),
        88..=94 => (idle_ms.min(NEAR_MS), Some(down)),
        95..=99 => (idle_ms.min(HIGH_MS), Some(down)),
        _ => (idle_ms.min(OVER_MS), Some(down)),
    }
}

/// The ids to let go, least recently used first.
pub fn choose(entries: &[Entry], used: u64, now: u64, budget: u64, idle_ms: u64) -> Vec<u64> {
    let (floor, free) = tier(budget, used, idle_ms);
    let mut idle: Vec<&Entry> = entries.iter().filter(|e| now.saturating_sub(e.last_used) >= floor).collect();
    idle.sort_by_key(|e| (e.last_used, e.id));
    let mut out = Vec::new();
    let mut freed = 0u64;
    for e in idle {
        if free.is_some_and(|f| freed >= f) {
            break;
        }
        freed += e.bytes;
        out.push(e.id);
    }
    out
}

/// Which texture each slot shows (by serial, with what the caller needs to
/// write the slot null), and what an eviction does to slots. Pure: the host
/// heap keeps one per lock shard.
#[derive(Debug)]
pub struct Book<T> {
    shown: std::collections::HashMap<u32, (u32, T)>,
}

impl<T> Default for Book<T> {
    fn default() -> Self {
        Book { shown: std::collections::HashMap::new() }
    }
}

impl<T> Book<T> {
    /// Slot `slot` now shows texture `serial`.
    pub fn show(&mut self, slot: u32, serial: u32, payload: T) {
        self.shown.insert(slot, (serial, payload));
    }

    /// Slot `slot` shows no texture (any more).
    pub fn clear(&mut self, slot: u32) {
        self.shown.remove(&slot);
    }

    pub fn serial_of(&self, slot: u32) -> Option<u32> {
        self.shown.get(&slot).map(|s| s.0)
    }

    pub fn payload(&self, slot: u32) -> Option<&T> {
        self.shown.get(&slot).map(|s| &s.1)
    }

    /// Slots showing a texture in `gone`.
    pub fn candidates(&self, gone: &std::collections::HashSet<u32>) -> Vec<u32> {
        self.shown.iter().filter(|(_, s)| gone.contains(&s.0)).map(|(i, _)| *i).collect()
    }

    /// Takes `slot` off its texture if it still shows one in `gone` (it may
    /// have been made again since it was listed): what to write it null with.
    pub fn evict(&mut self, slot: u32, gone: &std::collections::HashSet<u32>) -> Option<T> {
        if self.shown.get(&slot).is_some_and(|s| gone.contains(&s.0)) { self.shown.remove(&slot).map(|s| s.1) } else { None }
    }

    pub fn len(&self) -> usize {
        self.shown.len()
    }
}

/// Whether a slot asked for (its view created again) is made: its record
/// changed, or it is forced, or it was written null by eviction (a texture
/// is made again when asked for).
pub fn needs_make(same_record: bool, force: bool, evicted: bool) -> bool {
    force || !same_record || evicted
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const MB: u64 = 1 << 20;

    fn e(id: u64, mb: u64, last_used: u64) -> Entry {
        Entry { id, bytes: mb * MB, last_used }
    }

    #[test]
    fn under_the_line_only_the_long_idle_go() {
        // 3,000 of 5,000 MB: 60 %.
        let entries = [e(1, 7, 0), e(2, 13, 10_000), e(3, 5, 119_000)];
        let gone = choose(&entries, 3000 * MB, 120_000, 5000 * MB, 100_000);
        assert_eq!(gone, vec![1, 2]);
        assert_eq!(choose(&entries, 3000 * MB, 120_000, 5000 * MB, 130_000), Vec::<u64>::new());
    }

    #[test]
    fn over_budget_goes_least_recently_used_first_down_to_85_percent() {
        // 5,150 of 5,000 MB; 85 % is 4,250: 900 MB must go.
        let entries = [e(10, 301, 9_000), e(11, 299, 3_000), e(12, 403, 6_000), e(13, 777, 1_000), e(14, 55, 9_990)];
        let gone = choose(&entries, 5150 * MB, 10_000, 5000 * MB, 600_000);
        // 13 (777) then 11 (299): 1,076 >= 900. Not 12, not the fresh 14.
        assert_eq!(gone, vec![13, 11]);
    }

    #[test]
    fn stops_as_soon_as_enough_is_freed() {
        // 4,500 of 5,000: 90 %: 250 MB to free; idle floor 15 s.
        let entries = [e(1, 251, 100), e(2, 999, 200), e(3, 10, 300)];
        assert_eq!(choose(&entries, 4500 * MB, 30_000, 5000 * MB, 600_000), vec![1]);
        // One byte short of enough takes the next one too.
        let entries = [e(1, 249, 100), e(2, 999, 200)];
        assert_eq!(choose(&entries, 4500 * MB, 30_000, 5000 * MB, 600_000), vec![1, 2]);
    }

    #[test]
    fn what_was_just_asked_for_stays_even_over_budget() {
        let entries = [e(1, 500, 9_500), e(2, 500, 9_001)];
        assert!(choose(&entries, 6000 * MB, 10_000, 5000 * MB, 600_000).is_empty());
        // Just past the 5 s floor it can go.
        assert_eq!(choose(&entries, 6000 * MB, 14_100, 5000 * MB, 600_000), vec![2]);
    }

    #[test]
    fn idle_time_shortens_near_the_line_and_never_lengthens() {
        assert_eq!(tier(1000 * MB, 900 * MB, 600_000), (15_000, Some(50 * MB)));
        assert_eq!(tier(1000 * MB, 960 * MB, 2_000), (2_000, Some(960 * MB - 850 * MB)));
        assert_eq!(tier(1000 * MB, 1200 * MB, 700), (700, Some(1200 * MB - 850 * MB)));
        assert_eq!(tier(1000 * MB, 100 * MB, 9_000), (9_000, None));
    }

    #[test]
    fn written_bytes_count_against_the_budget_but_are_never_chosen() {
        // 3,600 MB written (not entries) + 1,500 MB filled entries, budget 5,000:
        // used 5,100: only filled ones are candidates and they free 850 MB first.
        let entries = [e(1, 700, 10), e(2, 800, 20)];
        let gone = choose(&entries, 5100 * MB, 30_000, 5000 * MB, 600_000);
        assert_eq!(gone, vec![1, 2]);
        // Nothing evictable: nothing chosen, however far over.
        assert!(choose(&[], 9000 * MB, 30_000, 5000 * MB, 600_000).is_empty());
    }

    #[test]
    fn ties_in_age_go_by_id() {
        let entries = [e(9, 100, 5), e(3, 100, 5), e(5, 100, 5)];
        assert_eq!(choose(&entries, 6000 * MB, 50_000, 5000 * MB, 600_000)[0], 3);
    }

    #[test]
    fn an_evicted_slot_goes_null_and_comes_back_when_remade() {
        let mut book: Book<(bool, u32)> = Book::default();
        let mut evicted: HashSet<u32> = HashSet::new();
        // Slots 7, 1_000_003 and 12 show serials 5, 5 and 6.
        book.show(7, 5, (false, 3));
        book.show(1_000_003, 5, (true, 4));
        book.show(12, 6, (false, 3));
        let gone: HashSet<u32> = [5].into();
        let mut list = book.candidates(&gone);
        list.sort();
        assert_eq!(list, vec![7, 1_000_003]);
        for slot in list {
            // Written null with the kind the view had.
            let shape = book.evict(slot, &gone).expect("still showing a gone texture");
            assert_eq!(shape, if slot == 7 { (false, 3) } else { (true, 4) });
            evicted.insert(slot);
        }
        assert_eq!(book.serial_of(12), Some(6), "a slot showing another texture is left");
        assert_eq!(book.len(), 1);
        // Asked again with the same record: made, because it is null.
        assert!(needs_make(true, false, evicted.contains(&7)));
        // A slot never evicted, asked with the same record: not made.
        assert!(!needs_make(true, false, evicted.contains(&12)));
        // Made again: shows the new serial, and no longer evicted.
        book.show(7, 9, (false, 3));
        evicted.remove(&7);
        assert!(!needs_make(true, false, evicted.contains(&7)));
        assert_eq!(book.serial_of(7), Some(9));
        // A second eviction of the old serial does not touch it.
        assert_eq!(book.evict(7, &gone), None);
    }

    #[test]
    fn a_slot_made_again_before_its_turn_is_not_nulled() {
        let mut book: Book<u8> = Book::default();
        book.show(3, 5, 1);
        let gone: HashSet<u32> = [5].into();
        let listed = book.candidates(&gone);
        book.show(3, 8, 1); // remade onto a new texture meanwhile
        assert_eq!(listed, vec![3]);
        assert_eq!(book.evict(3, &gone), None);
        assert_eq!(book.serial_of(3), Some(8));
    }

    #[test]
    fn nothing_asked_for_in_the_last_seconds_goes_even_at_the_line() {
        // 97 %: floor 10 s. A texture shown only by a persistent descriptor,
        // asked 7 s ago, stays; one asked 11 s ago goes.
        let entries = [e(1, 400, 3_000), e(2, 400, 10_000)];
        assert_eq!(choose(&entries, 4850 * MB, 17_000, 5000 * MB, 600_000), vec![1]);
    }
}
