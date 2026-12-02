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
    choose_by(entries, now, tier(budget, used, idle_ms))
}

/// The card as the old core's room rules count it (C8; `victory-gpu`
/// `resource::room`, `room_cut`, `targets_room_kept`, `host::vram_keep`),
/// all in bytes: the system's budget for the process, our card memory that
/// is not host textures, and the host textures, written and filled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Card {
    pub budget: u64,
    pub others: u64,
    pub written: u64,
    pub filled: u64,
}

/// Card memory kept for written textures (render targets, depth, unordered
/// access) not made yet: counted as used by the filled side's rules, less
/// what written textures hold now. The old core's `TARGETS_ROOM`.
pub const WRITTEN_ROOM: u64 = 1536 << 20;
/// Filled textures are always made up to this (the old core's
/// `texture_floor_bytes`: 2 GiB, at most a quarter of the budget).
pub const FLOOR_MAX: u64 = 2 << 30;
/// Up to this share (percent, room for written textures counted as used) a
/// filled texture is made whole; past it smaller ([`admit`]).
pub const ROOM_PERCENT: u64 = 90;
/// Past this share of the budget really in use nothing filled is made.
pub const TOP_PERCENT: u64 = 99;

impl Card {
    /// What is in use, and what the filled side's rules count as used (with
    /// the room kept for written textures not made yet).
    fn used(&self) -> (u64, u64) {
        let used = self.others + self.written + self.filled;
        (used, used + WRITTEN_ROOM.saturating_sub(self.written))
    }

    /// (share counted with the written room, share really in use), percent.
    pub fn shares(&self) -> (u64, u64) {
        let (raw, counted) = self.used();
        let pct = |b: u64| (u128::from(b) * 100 / u128::from(self.budget.max(1))) as u64;
        (pct(counted), pct(raw))
    }

    /// The filled floor for this budget.
    pub fn floor(&self) -> u64 {
        FLOOR_MAX.min(self.budget / 4)
    }
}

/// What a filled texture asked for now is made as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    /// Whole (from the first level its views show).
    Whole,
    /// Its largest side at most this many texels (fewer levels), if it can
    /// be made smaller; refused if it cannot.
    Side(u64),
    /// Not made (its views stay null until room comes back).
    Refuse,
}

/// The old core's room rule for a filled texture: whole under the floor or
/// under [`ROOM_PERCENT`] of the budget (written room counted); past that
/// smaller, its largest side at most 1,024 under 95 %, 512 under 98 %,
/// else 256; refused only at [`TOP_PERCENT`] of the budget really in use.
pub fn admit(card: &Card) -> Admit {
    if card.filled < card.floor() {
        return Admit::Whole;
    }
    let (share, raw) = card.shares();
    if share < ROOM_PERCENT {
        return Admit::Whole;
    }
    if raw >= TOP_PERCENT {
        return Admit::Refuse;
    }
    Admit::Side(match share {
        0..95 => 1024,
        95..98 => 512,
        _ => 256,
    })
}

/// The first level from which a texture with largest side `side` and
/// `mips` levels has its largest side at most `cap` (at least 1, at most
/// the second smallest: the old core's `room_cut`).
pub fn cut_for(side: u64, mips: u32, cap: u64) -> u32 {
    let mut cut = 1;
    while cut + 1 < mips && side >> cut > cap {
        cut += 1;
    }
    cut
}

/// The old core's idle times (`vram_keep`): with the share counted with the
/// written room under 88 %, only what has been idle `long_ms` goes;
/// to 95 %, what has been idle 5 s, down to 85 %; past it, idle 1.5 s,
/// down to 85 %. (idle floor, bytes to free.)
pub fn keep(card: &Card, long_ms: u64) -> (u64, Option<u64>) {
    const IDLE_MS: u64 = 5_000;
    const SHORT_MS: u64 = 1_500;
    if card.budget == 0 {
        return (long_ms, None);
    }
    let (_, counted) = card.used();
    let share = |p: u64| card.budget / 100 * p;
    if counted < share(88) {
        (long_ms, None)
    } else if counted < share(95) {
        (IDLE_MS.min(long_ms), Some(counted - share(85)))
    } else {
        (SHORT_MS.min(long_ms), Some(counted - share(85)))
    }
}

/// The ids to let go for an idle floor and bytes to free ([`keep`]), least
/// recently used first.
pub fn choose_by(entries: &[Entry], now: u64, (floor, free): (u64, Option<u64>)) -> Vec<u64> {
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

// ---- T3: textures let go to a small copy ----

/// What letting go does to a filled texture the policy may choose (T3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LetGo {
    /// Let go whole: no slot shows it, so nothing goes null.
    Outright,
    /// Replaced by a small copy of its smallest levels: its slots show that
    /// copy from the harvest that uploads it (never null).
    Small,
}

/// Whether a filled texture only the registry holds may be let go, and how
/// (T3): `uploaded`, its first upload is recorded; `shown`, slots that show
/// it; `small`, it is a small copy itself; `shrinks`, a small copy of it
/// would free most of its bytes. Not before its first upload (slots wait on
/// it). Shown by no slot: whole. Shown: to a small copy when one can be
/// made; a small copy, or a texture that has none, is kept while a slot
/// shows it (`None`): a texture's slots are never written null for room.
pub fn let_go(uploaded: bool, shown: u32, small: bool, shrinks: bool) -> Option<LetGo> {
    if !uploaded {
        None
    } else if shown == 0 {
        Some(LetGo::Outright)
    } else if shrinks && !small {
        Some(LetGo::Small)
    } else {
        None
    }
}

/// Whether a small copy of `small_bytes` frees enough of a texture's
/// `bytes` to be worth making: at least three quarters.
pub fn shrinks(bytes: u64, small_bytes: u64) -> bool {
    small_bytes.saturating_mul(4) <= bytes
}

/// What becomes of a host copy replaced under its key (let go to a small
/// copy, or made larger, C8) and held until its slots move (T3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Swap {
    /// The copy now under the key has no first upload yet: its slots keep
    /// showing the old one.
    Wait,
    /// The copy now under the key is uploaded: the old one's slots are made
    /// again (they find it), in the same harvest, before its batch.
    Replace,
    /// Nothing is under the key any more: the old one's slots go null and
    /// are made again when asked (counted as null from eviction).
    Gone,
}

/// `current`: the copy now under the old one's key, as whether its first
/// upload is recorded.
pub fn swap(current: Option<bool>) -> Swap {
    match current {
        None => Swap::Gone,
        Some(true) => Swap::Replace,
        Some(false) => Swap::Wait,
    }
}

/// Whether an ask for levels from `first` makes a filled copy that begins
/// at `base` larger (C8's growth; the room's rules then decide how large).
/// `forced`: the core's own remake of a slot it made before (a slot moved to
/// a small copy, one whose texture was uploaded or grew): only the title's
/// asks grow a copy (T3), or a small copy would be made large again at the
/// remake that shows it.
pub fn grows(filled: bool, first: u32, base: u32, forced: bool) -> bool {
    filled && first < base && !forced
}

/// What an ask for a written texture's host copy does (C8, part b).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrittenAsk {
    /// Its host copy is there (or another ask made it, under its key): use it.
    Use,
    /// Make it now (a list, a present, an unordered view, the bench).
    Make,
    /// A shader view of one nothing has named: its slot waits as null.
    Wait,
}

/// `made`: the resource has its host copy; `known`: a host copy with its
/// key is in the registry (a view placed in its memory made it); `makes`:
/// the asker may make it (`texture::Ask::makes_written`).
pub fn written_ask(made: bool, known: bool, makes: bool) -> WrittenAsk {
    if made {
        WrittenAsk::Use
    } else if makes || known {
        // (Known: the resource takes the one there is; making finds it.)
        WrittenAsk::Make
    } else {
        WrittenAsk::Wait
    }
}

/// Slots null while they wait, by what they wait for: a filled texture's
/// first upload (its serial, below 2^32) or a written texture's naming
/// (`texture::wait_id`, top bit set). A host heap keeps one under a lock.
#[derive(Debug, Default)]
pub struct Waits {
    by: std::collections::HashMap<u64, Vec<u32>>,
}

impl Waits {
    /// Slot `slot` waits for `id`.
    pub fn put(&mut self, id: u64, slot: u32) {
        let v = self.by.entry(id).or_default();
        if !v.contains(&slot) {
            v.push(slot);
        }
    }

    /// The slots that waited for any of `ready` (taken: made at this sync).
    pub fn take(&mut self, ready: &[u64]) -> Vec<u32> {
        if self.by.is_empty() {
            return Vec::new();
        }
        ready.iter().filter_map(|id| self.by.remove(id)).flatten().collect()
    }

    /// The slots that waited for the first upload of textures let go
    /// (`gone`, serials): taken.
    pub fn take_serials(&mut self, gone: &std::collections::HashSet<u32>) -> Vec<u32> {
        gone.iter().filter_map(|s| self.by.remove(&u64::from(*s))).flatten().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.by.is_empty()
    }
}

/// What a [`Book`] entry tells its texture (T3): one more slot shows it, one
/// fewer does. The host heap's entries count on the texture
/// (`HostTexture::shown`), so the sweep can tell a texture no slot shows.
pub trait Shows {
    fn up(&self) {}
    fn down(&self) {}
}

impl Shows for u8 {}
impl Shows for (bool, u32) {}

/// Which texture each slot shows (by serial, with what the caller needs to
/// write the slot null), and what an eviction does to slots. Pure: the host
/// heap keeps one per lock shard. Every entry is counted on its texture
/// while it is in the book ([`Shows`]).
#[derive(Debug)]
pub struct Book<T: Shows> {
    shown: std::collections::HashMap<u32, (u32, T)>,
}

impl<T: Shows> Default for Book<T> {
    fn default() -> Self {
        Book { shown: std::collections::HashMap::new() }
    }
}

/// A book that goes (its host heap released) tells every texture it counted
/// (review of T3: else they would count slots that no longer exist).
impl<T: Shows> Drop for Book<T> {
    fn drop(&mut self) {
        for (_, (_, was)) in self.shown.drain() {
            was.down();
        }
    }
}

impl<T: Shows> Book<T> {
    /// Slot `slot` now shows texture `serial` (counted on it; the one it
    /// showed before, if any, is told one fewer).
    pub fn show(&mut self, slot: u32, serial: u32, payload: T) {
        payload.up();
        if let Some((_, was)) = self.shown.insert(slot, (serial, payload)) {
            was.down();
        }
    }

    /// Slot `slot` shows no texture (any more).
    pub fn clear(&mut self, slot: u32) {
        if let Some((_, was)) = self.shown.remove(&slot) {
            was.down();
        }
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
        if !self.shown.get(&slot).is_some_and(|s| gone.contains(&s.0)) {
            return None;
        }
        let (_, was) = self.shown.remove(&slot)?;
        was.down();
        Some(was)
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
    // ---- C8: the old core's room rules ----

    fn card(budget: u64, others: u64, written: u64, filled: u64) -> Card {
        Card { budget: budget * MB, others: others * MB, written: written * MB, filled: filled * MB }
    }

    #[test]
    fn under_the_floor_a_filled_texture_is_made_whole_however_full() {
        // Floor: a quarter of 10,000 MB = 2,500 -> capped at 2 GiB.
        let c = card(10_000, 9_500, 0, 2_047);
        assert_eq!(c.floor(), 2 << 30);
        assert_eq!(admit(&c), Admit::Whole);
        // A small budget: a quarter of it.
        assert_eq!(card(4_000, 0, 0, 0).floor(), 1_000 * MB);
    }

    #[test]
    fn the_written_room_counts_as_used_until_written_textures_take_it() {
        // 10,000 MB budget, 6,000 others, 1,000 written, 2,100 filled: in use
        // 9,100 (91 %); counted with the 536 MB still kept: 9,636 (96 %).
        let c = card(10_000, 6_000, 1_000, 2_100);
        assert_eq!(c.shares(), (96, 91));
        assert_eq!(admit(&c), Admit::Side(512));
        // Written textures past the kept room: nothing more is counted.
        let c = card(10_000, 6_000, 2_000, 2_100);
        assert_eq!(c.shares(), (101, 101));
        assert_eq!(admit(&c), Admit::Refuse);
    }

    #[test]
    fn smaller_as_the_room_fills_refused_only_at_the_top() {
        // 10,000 budget, written 1,536 (no room kept), filled past the floor.
        let at = |others: u64| admit(&card(10_000, others, 1_536, 2_100));
        assert_eq!(at(5_000), Admit::Whole); // 86 %
        assert_eq!(at(5_400), Admit::Side(1024)); // 90 %
        assert_eq!(at(5_800), Admit::Side(1024)); // 94.4 %
        assert_eq!(at(5_900), Admit::Side(512)); // 95 %
        assert_eq!(at(6_200), Admit::Side(256)); // 98 %
        assert_eq!(at(6_263), Admit::Side(256)); // 98.99 %
        assert_eq!(at(6_264), Admit::Refuse); // 99 %
    }

    #[test]
    fn the_cut_keeps_the_largest_side_under_the_cap_and_a_level() {
        assert_eq!(cut_for(4096, 13, 1024), 2);
        assert_eq!(cut_for(4096, 13, 256), 4);
        assert_eq!(cut_for(1024, 11, 1024), 1, "at least one level less");
        // Never past the second smallest level.
        assert_eq!(cut_for(4096, 3, 256), 2);
        assert_eq!(cut_for(4096, 2, 256), 1);
    }

    #[test]
    fn the_old_cores_idle_times() {
        let long = 600_000;
        // 8,700 of 10,000 counted (written room taken): long idle only.
        assert_eq!(keep(&card(10_000, 5_000, 1_536, 2_164), long), (long, None));
        // 90 %: 5 s, down to 85 %.
        assert_eq!(keep(&card(10_000, 5_000, 1_536, 2_464), long), (5_000, Some(500 * MB)));
        // 96 %: 1.5 s.
        assert_eq!(keep(&card(10_000, 5_000, 1_536, 3_064), long), (1_500, Some(1_100 * MB)));
        // The room kept for written textures counts: 8,000 in use + 1,036 kept.
        assert_eq!(keep(&card(10_000, 6_000, 500, 1_500), long).0, 5_000);
        // A shorter setting is never lengthened.
        assert_eq!(keep(&card(10_000, 5_000, 1_536, 3_064), 1_000).0, 1_000);
    }

    #[test]
    fn choose_by_frees_least_recently_used_first() {
        let entries = [e(1, 300, 100), e(2, 300, 50), e(3, 300, 9_900)];
        assert_eq!(choose_by(&entries, 10_000, (1_500, Some(400 * MB))), vec![2, 1]);
        assert_eq!(choose_by(&entries, 10_000, (1_500, None)), vec![2, 1]);
        assert!(choose_by(&entries, 10_000, (600_000, None)).is_empty());
    }
    // ---- C8 part b: slots of written textures wait to be named ----

    #[test]
    fn a_shader_view_of_an_unnamed_written_texture_waits() {
        assert_eq!(written_ask(false, false, false), WrittenAsk::Wait);
        // Named since (made), or made by a view placed in its memory: used.
        assert_eq!(written_ask(true, true, false), WrittenAsk::Use);
        assert_eq!(written_ask(false, true, false), WrittenAsk::Make);
        // A list, a present or an unordered view makes it.
        assert_eq!(written_ask(false, false, true), WrittenAsk::Make);
        assert_eq!(written_ask(true, false, true), WrittenAsk::Use);
    }

    #[test]
    fn waiting_slots_are_made_at_the_first_naming() {
        let mut w = Waits::default();
        let named = 1u64 << 63 | 0xabc;
        // Two shader-view slots of one unnamed texture, one of another,
        // one waiting for an upload (serial 7).
        w.put(named, 10);
        w.put(named, 11);
        w.put(named, 10);
        w.put(1 << 63 | 0xdef, 12);
        w.put(7, 13);
        // Nothing named yet: nothing made.
        assert!(w.take(&[]).is_empty());
        // The first naming: its slots, once each.
        let mut got = w.take(&[named]);
        got.sort();
        assert_eq!(got, vec![10, 11]);
        assert!(w.take(&[named]).is_empty(), "taken once");
        // A serial and a naming id never stand for each other.
        assert!(w.take(&[0xdef]).is_empty());
        assert_eq!(w.take(&[7]), vec![13]);
        // The other naming.
        assert_eq!(w.take(&[1 << 63 | 0xdef]), vec![12]);
        assert!(w.is_empty());
    }

    #[test]
    fn a_texture_let_go_takes_only_its_upload_waits() {
        let mut w = Waits::default();
        w.put(5, 1);
        w.put(1 << 63 | 5, 2);
        let gone: HashSet<u32> = [5].into();
        assert_eq!(w.take_serials(&gone), vec![1]);
        assert_eq!(w.take(&[1 << 63 | 5]), vec![2]);
    }
    // ---- T3: let go to a small copy ----

    #[test]
    fn a_shown_texture_is_let_go_only_to_a_small_copy() {
        // (uploaded, shown, small, shrinks)
        assert_eq!(let_go(true, 0, false, false), Some(LetGo::Outright), "shown by no slot: whole");
        assert_eq!(let_go(true, 0, true, false), Some(LetGo::Outright), "a small copy no slot shows goes too");
        assert_eq!(let_go(true, 3, false, true), Some(LetGo::Small));
        assert_eq!(let_go(true, 1, false, false), None, "shown with no small copy: kept whole");
        assert_eq!(let_go(true, 1, true, true), None, "a small copy that is shown: kept");
        assert_eq!(let_go(false, 0, false, true), None, "not before its first upload");
        assert_eq!(let_go(false, 2, false, true), None);
    }

    #[test]
    fn a_small_copy_is_made_only_when_it_frees_most_of_the_texture() {
        assert!(shrinks(4 * MB, MB));
        assert!(!shrinks(4 * MB - 1, MB));
        assert!(shrinks(1 << 20, 64 << 10));
        assert!(!shrinks(128 << 10, 64 << 10));
    }

    #[test]
    fn a_replaced_copy_moves_its_slots_when_the_new_one_is_uploaded() {
        assert_eq!(swap(Some(false)), Swap::Wait);
        assert_eq!(swap(Some(true)), Swap::Replace);
        assert_eq!(swap(None), Swap::Gone);
    }

    #[test]
    fn only_the_titles_asks_grow_a_copy() {
        // (filled, first, base, forced)
        assert!(grows(true, 0, 4, false), "a view of levels the copy lacks");
        assert!(!grows(true, 0, 4, true), "the core's own remake of a slot");
        assert!(!grows(true, 4, 4, false) && !grows(true, 6, 4, false), "levels the copy has");
        assert!(!grows(false, 0, 4, false), "written textures never shrink or grow");
    }

    /// A payload that counts on a shared tally, as `HostTexture::shown`.
    #[derive(Debug)]
    struct Tally(std::rc::Rc<std::cell::Cell<i64>>);
    impl Shows for Tally {
        fn up(&self) {
            self.0.set(self.0.get() + 1);
        }
        fn down(&self) {
            self.0.set(self.0.get() - 1);
        }
    }

    #[test]
    fn every_texture_counts_the_slots_that_show_it() {
        use std::cell::Cell;
        use std::rc::Rc;
        // Four textures (serials 1-4), 64 slots, a long run of shows, clears
        // and evictions in a fixed pseudo-random order: each texture's count
        // is always the slots the book has on it.
        let counts: Vec<Rc<Cell<i64>>> = (0..5).map(|_| Rc::new(Cell::new(0))).collect();
        let mut book: Book<Tally> = Book::default();
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for step in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let slot = (x % 64) as u32;
            let serial = 1 + ((x >> 8) % 4) as u32;
            match (x >> 16) % 5 {
                0..=2 => book.show(slot, serial, Tally(counts[serial as usize].clone())),
                3 => book.clear(slot),
                _ => {
                    let gone: HashSet<u32> = [serial].into();
                    for s in book.candidates(&gone) {
                        book.evict(s, &gone);
                    }
                }
            }
            for s in 1..5u32 {
                let on = (0..64).filter(|&i| book.serial_of(i) == Some(s)).count() as i64;
                assert_eq!(counts[s as usize].get(), on, "texture {s} at step {step}");
            }
        }
        // A slot shown again on the same texture is one slot.
        let c = Rc::new(Cell::new(0));
        let mut book: Book<Tally> = Book::default();
        book.show(9, 7, Tally(c.clone()));
        book.show(9, 7, Tally(c.clone()));
        assert_eq!(c.get(), 1);
        book.clear(9);
        book.clear(9);
        assert_eq!(c.get(), 0, "cleared once");
        // A book that goes (its heap released) tells what it counted.
        book.show(1, 7, Tally(c.clone()));
        book.show(2, 7, Tally(c.clone()));
        assert_eq!(c.get(), 2);
        drop(book);
        assert_eq!(c.get(), 0, "a released heap's slots no longer count");
    }

    #[test]
    fn refusal_counts_only_what_is_really_in_use() {
        // 10,000 budget; in use 9,850 (98.5 %) with 0 written: counted with the
        // 1,536 kept, 113 % -- still made smaller, not refused.
        let c = card(10_000, 7_600, 0, 2_250);
        assert_eq!(c.shares(), (113, 98));
        assert_eq!(admit(&c), Admit::Side(256));
    }

    #[test]
    fn the_idle_tiers_turn_at_88_and_95_percent() {
        let long = 600_000;
        // 8,799 / 8,800 / 9,499 / 9,500 counted (written room taken).
        assert_eq!(keep(&card(10_000, 5_000, 1_536, 2_263), long).0, long);
        assert_eq!(keep(&card(10_000, 5_000, 1_536, 2_264), long).0, 5_000);
        assert_eq!(keep(&card(10_000, 5_000, 1_536, 2_963), long).0, 5_000);
        assert_eq!(keep(&card(10_000, 5_000, 1_536, 2_964), long).0, 1_500);
    }
}
