//! The harvest: what the title wrote since the last one, read into the
//! upload ring as copies for the sync list. Platform-free (the kernel's
//! write watching, protection and reads come through [`Os`]), so it is
//! tested natively; `super::win` gives the real one.
//!
//! One harvest, in order:
//! 1. Write-watched regions: the kernel's dirty 4 KiB pages of their
//!    **bound** tiles, asked and reset in one call per bound run.
//! 2. View memory: dirty physical pages are guarded again, then handed out
//!    with every bound address that shows them (`super::physical`).
//! 3. Tiles forced dirty (bound just now, remapped, written by the kernel or
//!    a DMA, our own landings): whole.
//!
//! Steps 1-3 also look at **tracked** tiles ([`Spine::track`]: texture
//! memory, whose card copy is a host texture, not the mirror): their dirty
//! tiles are handed to the subscribers in [`Plan::runs`] and never copied.
//! 4. Each tile's dirty 4 KiB parts are read into the ring as copies to its
//!    mirror place. A tile the card writes ([`Spine::card_writes`]) keeps the
//!    bytes last sent to the mirror ("last sent"): only the byte runs that
//!    differ from them go up, so the title's writes to one part of a page do
//!    not undo what the card wrote to another (the mixed page).
//!
//! Every reset and guard comes before the read, so a write during the harvest
//! is seen by the next one. Copies to one tile never overlap within a
//! harvest, so the sync list can run them in any order.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, RwLock};

use super::directory::{Directory, RegionKind};
use super::physical::{Physical, Protect};
use super::{PAGE, PageRun, TILE};

/// 4 KiB parts of a tile.
const PARTS: u64 = TILE / PAGE;
const WHOLE: u16 = u16::MAX;

/// What the harvest needs of the platform.
pub(crate) trait Os: Protect {
    /// The 4 KiB pages of `[at, at + len)` written since the last call,
    /// resetting them (`GetWriteWatch` with reset). False: the range is not
    /// write-watched (then it is taken whole).
    fn write_watch(&mut self, at: usize, len: usize, out: &mut Vec<usize>) -> bool;
    /// Reads title memory `[at, at + dst.len())`. `checked`: the range may
    /// hold memory that is not there (what cannot be read reads as zeros);
    /// else it is known present (pages found written). Whether all could.
    fn read(&mut self, at: usize, dst: &mut [u8], checked: bool) -> bool;
}

/// One copy of the sync list: ring bytes to mirror bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SyncCopy {
    pub ring: u64,
    pub mirror: u64,
    pub len: u64,
}

/// A finished harvest's plan.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    pub copies: Vec<SyncCopy>,
    pub runs: Vec<PageRun>,
    pub bytes: u64,
    /// Tiles looked at; of them diffed against "last sent".
    pub tiles: u64,
    pub diffed: u64,
    /// Title tiles with copies in this plan (to put back if it is not sent).
    pub touched: Vec<u64>,
}

/// The upload ring's space: a byte range handed out in order and given back
/// when the batch that read it has landed.
pub(crate) struct Ring {
    size: u64,
    /// Next free byte (mod size) and bytes in use.
    head: u64,
    used: u64,
    /// Per harvest: its epoch and the bytes it took (in order).
    taken: std::collections::VecDeque<(u64, u64)>,
    current: u64,
}

impl Ring {
    pub fn new(size: u64) -> Ring {
        Ring { size, head: 0, used: 0, taken: Default::default(), current: 0 }
    }

    /// `len` bytes (16-aligned): the offset. None: no room now. A piece
    /// never wraps; the end left over before a wrap counts as taken.
    pub fn alloc(&mut self, len: u64) -> Option<u64> {
        let len = len.next_multiple_of(16);
        let mut skip = 0;
        if self.head + len > self.size {
            skip = self.size - self.head;
        }
        if self.used + skip + len > self.size {
            return None;
        }
        let at = (self.head + skip) % self.size;
        self.head = (at + len) % self.size;
        self.used += skip + len;
        self.current += skip + len;
        Some(at)
    }

    /// The harvest of `epoch` is over: what it took is given back at [`landed`](Self::landed).
    pub fn close(&mut self, epoch: u64) {
        self.taken.push_back((epoch, std::mem::take(&mut self.current)));
    }

    /// Batches up to harvest `epoch` have landed: their bytes are free.
    pub fn landed(&mut self, epoch: u64) {
        while let Some(&(e, n)) = self.taken.front() {
            if e > epoch {
                break;
            }
            self.used -= n;
            self.taken.pop_front();
        }
    }

    pub fn used(&self) -> u64 {
        self.used
    }

    /// Whether earlier harvests' bytes are still out (waiting can free room).
    pub fn in_flight(&self) -> bool {
        !self.taken.is_empty()
    }
}

/// Readback staging's space: pieces handed out and given back one by one
/// (first fit), as entries come and go in any order.
pub(crate) struct Staging {
    size: u64,
    /// Free pieces: start → length.
    free: BTreeMap<u64, u64>,
}

impl Staging {
    pub fn new(size: u64) -> Staging {
        Staging { size, free: BTreeMap::from([(0, size)]) }
    }

    /// `len` bytes (16-aligned): the offset, or None.
    pub fn alloc(&mut self, len: u64) -> Option<u64> {
        let len = len.max(1).next_multiple_of(16);
        let (&at, &n) = self.free.iter().find(|e| *e.1 >= len)?;
        self.free.remove(&at);
        if n > len {
            self.free.insert(at + len, n - len);
        }
        Some(at)
    }

    /// Gives back a piece from [`alloc`](Self::alloc) of `len` bytes.
    pub fn free(&mut self, at: u64, len: u64) {
        let mut len = len.max(1).next_multiple_of(16);
        let mut at = at;
        debug_assert!(at + len <= self.size);
        if let Some((&next, &n)) = self.free.range(at + len..).next()
            && next == at + len
        {
            self.free.remove(&next);
            len += n;
        }
        if let Some((&prev, &n)) = self.free.range(..at).next_back()
            && prev + n == at
        {
            self.free.remove(&prev);
            at = prev;
            len += n;
        }
        self.free.insert(at, len);
    }

    pub fn free_bytes(&self) -> u64 {
        self.free.values().sum()
    }
}

/// Where harvested bytes go: the ring's memory (mapped upload memory on the
/// card side, a vector in tests).
pub(crate) trait RingMemory {
    fn bytes(&mut self, at: u64, len: u64) -> &mut [u8];
}

impl RingMemory for Vec<u8> {
    fn bytes(&mut self, at: u64, len: u64) -> &mut [u8] {
        &mut self[at as usize..(at + len) as usize]
    }
}

/// The memory spine's state: the directory, physical pages, forced tiles,
/// card-written tiles. One per core (`super::spine`); tests make their own.
pub(crate) struct Spine {
    pub dir: Directory,
    pub physical: Mutex<Physical>,
    /// Title tile addresses forced dirty (whole).
    forced: Mutex<BTreeSet<u64>>,
    /// Title tiles the card writes → the bytes last sent to the mirror
    /// (none yet: taken at the next harvest).
    card: Mutex<HashMap<u64, Option<Box<[u8]>>>>,
    /// Mirror tiles tracked ([`Spine::track`]) → how many ask (each carries
    /// the directory's tracked bit while any does).
    tracked: Mutex<HashMap<u64, u32>>,
    /// Held to read by a harvest's reads of title memory, to write by a free
    /// (`title_memory_freeing`): nothing is freed under a read.
    pub freeing: RwLock<()>,
}

impl Spine {
    pub fn new(capacity: u64) -> Spine {
        Spine {
            dir: Directory::new(capacity),
            physical: Mutex::new(Physical::default()),
            forced: Mutex::new(BTreeSet::new()),
            card: Mutex::new(HashMap::new()),
            tracked: Mutex::new(HashMap::new()),
            freeing: RwLock::new(()),
        }
    }

    pub fn physical(&self) -> std::sync::MutexGuard<'_, Physical> {
        self.physical.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Tiles of `[at, at + len)` dirty whole at the next harvest.
    pub fn force(&self, at: u64, len: u64) {
        if len == 0 {
            return;
        }
        let mut f = self.forced.lock().unwrap_or_else(|e| e.into_inner());
        for tile in at / TILE..at.saturating_add(len).div_ceil(TILE) {
            f.insert(tile * TILE);
        }
    }

    /// Tracks the tiles of `[at, at + len)`: the harvest finds their dirty
    /// pages (write watching, view guards) and hands them to the subscribers
    /// in [`Plan::runs`] like bound tiles, but copies nothing to the mirror
    /// for them unless they are bound too. Counted per **mirror** tile (the
    /// tracked bit lives there): the mirror tiles counted are returned, and
    /// [`untrack`](Self::untrack) takes exactly them back, whatever the
    /// regions became meanwhile. Their pages are dirty at the next harvest
    /// (the subscriber takes what they hold now). Tiles outside any live
    /// region are left out (`None` if none was in one).
    pub fn track(&self, at: u64, len: u64) -> Option<Vec<u64>> {
        if len == 0 {
            return None;
        }
        let mut tiles = Vec::new();
        let mut t = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
        for tile in at / TILE..at.saturating_add(len).div_ceil(TILE) {
            let Some(m) = self.dir.mirror_of(tile * TILE) else { continue };
            let m = m / TILE;
            tiles.push(m);
            let n = t.entry(m).or_insert(0);
            *n += 1;
            if *n == 1 {
                self.dir.set_tracked(m, true);
            }
        }
        drop(t);
        if tiles.is_empty() {
            return None;
        }
        let (a, b) = (at / TILE * TILE, at.saturating_add(len).div_ceil(TILE) * TILE);
        self.force(a, b - a);
        self.physical().all_dirty(a as usize, (b - a) as usize);
        Some(tiles)
    }

    /// Undoes one [`track`](Self::track): the mirror tiles it returned.
    pub fn untrack(&self, mirror_tiles: &[u64]) {
        let mut t = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
        for &m in mirror_tiles {
            let Some(n) = t.get_mut(&m) else { continue };
            *n -= 1;
            if *n == 0 {
                t.remove(&m);
                self.dir.set_tracked(m, false);
            }
        }
    }

    /// Title tiles tracked now.
    pub fn tracked_tiles(&self) -> usize {
        self.tracked.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// The card writes `[at, at + len)` (a UAV, a copy destination, a
    /// storing root view): its tiles keep "last sent" from the next harvest
    /// on. To be told before the first list that writes them runs (at
    /// translation), so that harvest still sees the mirror equal to title
    /// memory where the title did not write.
    pub fn card_writes(&self, at: u64, len: u64) {
        if len == 0 {
            return;
        }
        let mut c = self.card.lock().unwrap_or_else(|e| e.into_inner());
        for tile in at / TILE..at.saturating_add(len).div_ceil(TILE) {
            c.entry(tile * TILE).or_insert(None);
        }
    }

    /// Title memory `[at, at + len)` shows something else, or nothing: the
    /// "last sent" of its tiles goes (taken again at the next harvest, after
    /// the tile goes up whole).
    pub fn forget_sent(&self, at: u64, len: u64) {
        let mut c = self.card.lock().unwrap_or_else(|e| e.into_inner());
        if c.is_empty() {
            return;
        }
        let (first, last) = (at / TILE, at.saturating_add(len).div_ceil(TILE));
        if last - first > c.len() as u64 {
            for (t, s) in c.iter_mut() {
                if (first..last).contains(&(t / TILE)) {
                    *s = None;
                }
            }
            return;
        }
        for tile in first..last {
            if let Some(s) = c.get_mut(&(tile * TILE)) {
                *s = None;
            }
        }
    }

    /// The landing stored `bytes` at title address `at`, bytes the mirror
    /// already holds (a readback): "last sent" takes them, so the harvest
    /// that sees the store sends nothing for it.
    pub fn landed_bytes(&self, at: u64, bytes: &[u8]) {
        let mut c = self.card.lock().unwrap_or_else(|e| e.into_inner());
        let mut a = at;
        let end = at + bytes.len() as u64;
        while a < end {
            let tile = a / TILE * TILE;
            let to = (tile + TILE).min(end);
            if let Some(Some(sent)) = c.get_mut(&tile) {
                sent[(a - tile) as usize..(to - tile) as usize].copy_from_slice(&bytes[(a - at) as usize..(to - at) as usize]);
            }
            a = to;
        }
    }

    /// A plan's card-written tiles lost their copies (the sync list was not
    /// recorded): their "last sent" goes, so they go up whole next time.
    pub fn put_back(&self, plan: &Plan) {
        for &t in &plan.touched {
            self.force(t, TILE);
            self.forget_sent(t, TILE);
        }
    }

    pub fn card_tiles(&self) -> usize {
        self.card.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// The mirror place of title tile `tile` if it is bound.
    fn bound_mirror(&self, tile: u64) -> Option<u64> {
        let m = self.dir.mirror_of(tile)?;
        self.dir.is_bound(m / TILE).then_some(m)
    }

    /// Whether the harvest looks at title tile `tile`: bound or tracked.
    fn watched(&self, tile: u64) -> bool {
        self.dir.mirror_of(tile).is_some_and(|m| self.dir.is_watched(m / TILE))
    }

    /// One harvest into `ring` / `memory`. `room` is called when the ring is
    /// full: it waits for landings and says whether to try again (false: the
    /// rest of the harvest is put back for the next one).
    pub fn harvest(
        &self,
        epoch: u64,
        os: &mut impl Os,
        ring: &Mutex<Ring>,
        memory: &mut impl RingMemory,
        mut room: impl FnMut() -> bool,
    ) -> Plan {
        let _reads = self.freeing.read().unwrap_or_else(|e| e.into_inner());
        // Tile → dirty parts.
        let mut tiles: BTreeMap<u64, u16> = BTreeMap::new();
        // 1. Write-watched regions, their bound (or tracked) runs.
        let mut pages = Vec::new();
        for r in self.dir.live() {
            if r.kind != RegionKind::Watched {
                continue;
            }
            let (m0, m1) = (r.mirror / TILE, r.mirror_of(r.end()) / TILE);
            let mut t = m0;
            while t < m1 {
                if !self.dir.is_watched(t) {
                    t += 1;
                    continue;
                }
                let s = t;
                while t < m1 && self.dir.is_watched(t) {
                    t += 1;
                }
                let at = r.start + (s - m0) * TILE;
                let len = (t - s) * TILE;
                pages.clear();
                if os.write_watch(at as usize, len as usize, &mut pages) {
                    for &p in &pages {
                        let p = p as u64;
                        *tiles.entry(p / TILE * TILE).or_default() |= 1 << ((p % TILE) / PAGE);
                    }
                } else {
                    for k in 0..len / TILE {
                        tiles.insert(at + k * TILE, WHOLE);
                    }
                }
            }
        }
        // 2. View memory (guard, then read below).
        let views = {
            let mut p = self.physical();
            p.take_dirty(os, |a| self.watched(a as u64))
        };
        for (_, addrs) in &views {
            for &a in addrs {
                tiles.insert(a as u64, WHOLE);
            }
        }
        // 3. Forced (read with a look at what is there: a forced tile may
        // hold pages never committed).
        let mut checked: BTreeSet<u64> = BTreeSet::new();
        for t in std::mem::take(&mut *self.forced.lock().unwrap_or_else(|e| e.into_inner())) {
            if self.watched(t) {
                tiles.insert(t, WHOLE);
                checked.insert(t);
            }
        }
        // 4. Read into the ring. Card-written tiles with no "last sent" yet
        // take it now, written or not.
        let mut plan = Plan::default();
        let mut card = self.card.lock().unwrap_or_else(|e| e.into_inner());
        for (&t, sent) in card.iter() {
            if sent.is_none() {
                tiles.entry(t).or_insert(0);
            }
        }
        let mut scratch = vec![0u8; TILE as usize];
        let mut put_back: Vec<(u64, u16)> = Vec::new();
        let mut alloc = |len: u64, plan: &mut Plan, room: &mut dyn FnMut() -> bool| -> Option<u64> {
            loop {
                if let Some(at) = ring.lock().unwrap_or_else(|e| e.into_inner()).alloc(len) {
                    plan.bytes += len;
                    return Some(at);
                }
                if !room() {
                    return None;
                }
            }
        };
        for (&tile, &mask) in &tiles {
            let Some(mirror) = self.bound_mirror(tile) else { continue };
            plan.tiles += 1;
            let copies_before = plan.copies.len();
            match card.get_mut(&tile) {
                Some(Some(sent)) => {
                    plan.diffed += 1;
                    // Only what differs from what the mirror was last sent.
                    for (p0, p1) in part_runs(mask) {
                        let (from, to) = ((p0 * PAGE) as usize, (p1 * PAGE) as usize);
                        os.read(tile as usize + from, &mut scratch[from..to], checked.contains(&tile));
                    }
                    for (a, b) in changed(&scratch, sent, mask) {
                        let len = (b - a) as u64;
                        let Some(at) = alloc(len, &mut plan, &mut room) else {
                            put_back.push((tile, mask));
                            break;
                        };
                        memory.bytes(at, len).copy_from_slice(&scratch[a..b]);
                        sent[a..b].copy_from_slice(&scratch[a..b]);
                        plan.copies.push(SyncCopy { ring: at, mirror: mirror + a as u64, len });
                    }
                }
                Some(slot @ None) => {
                    // First harvest since the card was said to write it (or
                    // since the tile showed something else): the whole tile
                    // goes up from one read, and those same bytes are "last
                    // sent". (Two reads would let a title write between them
                    // into "last sent" without reaching the mirror.)
                    os.read(tile as usize, &mut scratch, true);
                    let Some(at) = alloc(TILE, &mut plan, &mut room) else {
                        put_back.push((tile, WHOLE));
                        continue;
                    };
                    memory.bytes(at, TILE).copy_from_slice(&scratch);
                    plan.copies.push(SyncCopy { ring: at, mirror, len: TILE });
                    *slot = Some(scratch.clone().into_boxed_slice());
                }
                None => {
                    if !self.copy_parts(tile, mirror, mask, checked.contains(&tile), os, memory, &mut plan, &mut alloc, &mut room) {
                        put_back.push((tile, mask));
                    }
                }
            }
            if plan.copies.len() > copies_before {
                plan.touched.push(tile);
            }
        }
        drop(card);
        if !put_back.is_empty() {
            let mut f = self.forced.lock().unwrap_or_else(|e| e.into_inner());
            f.extend(put_back.iter().map(|&(t, _)| t));
        }
        ring.lock().unwrap_or_else(|e| e.into_inner()).close(epoch);
        // Tracked tiles that are not bound were never copied: they are
        // handed out here alone (for the subscribers).
        plan.runs = runs_of(tiles.iter().filter(|&(&t, &m)| m != 0 && self.watched(t)).map(|(&t, _)| t));
        plan
    }

    /// Copies the dirty parts of `tile` whole into the ring; false if the
    /// ring had no room (nothing of the tile copied, the caller puts it back).
    #[allow(clippy::too_many_arguments)]
    fn copy_parts(
        &self,
        tile: u64,
        mirror: u64,
        mask: u16,
        checked: bool,
        os: &mut impl Os,
        memory: &mut impl RingMemory,
        plan: &mut Plan,
        alloc: &mut impl FnMut(u64, &mut Plan, &mut dyn FnMut() -> bool) -> Option<u64>,
        room: &mut dyn FnMut() -> bool,
    ) -> bool {
        // One piece of the ring for the tile, so a tile goes up whole or not at all.
        let runs = part_runs(mask);
        let total: u64 = runs.iter().map(|(p0, p1)| (p1 - p0) * PAGE).sum();
        let Some(mut at) = alloc(total, plan, room) else { return false };
        for (p0, p1) in runs {
            let len = (p1 - p0) * PAGE;
            os.read((tile + p0 * PAGE) as usize, memory.bytes(at, len), checked);
            plan.copies.push(SyncCopy { ring: at, mirror: mirror + p0 * PAGE, len });
            at += len;
        }
        true
    }
}

/// The runs of set bits of a 16-part mask: (first part, past the last).
fn part_runs(mask: u16) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut p = 0;
    while p < PARTS {
        if mask & (1 << p) == 0 {
            p += 1;
            continue;
        }
        let s = p;
        while p < PARTS && mask & (1 << p) != 0 {
            p += 1;
        }
        out.push((s, p));
    }
    out
}

/// Byte runs of the masked parts where `now` differs from `sent`, on 4-byte
/// steps, gaps under 64 bytes joined (fewer, longer copies).
pub(crate) fn changed(now: &[u8], sent: &[u8], mask: u16) -> Vec<(usize, usize)> {
    const STEP: usize = 4;
    const JOIN: usize = 64;
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (p0, p1) in part_runs(mask) {
        let (from, to) = ((p0 * PAGE) as usize, (p1 * PAGE) as usize);
        let mut i = from;
        while i < to {
            // Whole 64-byte lines that match are skipped at once.
            if i % 64 == 0 && i + 64 <= to && now[i..i + 64] == sent[i..i + 64] {
                i += 64;
                continue;
            }
            if now[i..i + STEP] != sent[i..i + STEP] {
                match out.last_mut() {
                    Some((_, b)) if i - *b < JOIN => *b = i + STEP,
                    _ => out.push((i, i + STEP)),
                }
            }
            i += STEP;
        }
    }
    out
}

/// Tile addresses (in order) as runs.
fn runs_of(tiles: impl Iterator<Item = u64>) -> Vec<PageRun> {
    let mut out: Vec<PageRun> = Vec::new();
    for t in tiles {
        match out.last_mut() {
            Some(r) if r.address + u64::from(r.tiles) * TILE == t && r.tiles < u32::MAX => r.tiles += 1,
            _ => out.push(PageRun { address: t, tiles: 1 }),
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Title memory as a map of tiles, with write watching and protection.
    #[derive(Default)]
    pub(crate) struct FakeOs {
        pub mem: HashMap<u64, Vec<u8>>,
        pub watched: HashSet<u64>,
        pub readonly: HashSet<usize>,
    }

    impl FakeOs {
        pub fn write(&mut self, at: u64, bytes: &[u8]) {
            for (i, b) in bytes.iter().enumerate() {
                let a = at + i as u64;
                self.mem.entry(a / TILE * TILE).or_insert_with(|| vec![0; TILE as usize])[(a % TILE) as usize] = *b;
                self.watched.insert(a / PAGE * PAGE);
            }
        }
    }

    impl Protect for FakeOs {
        fn protect(&mut self, at: usize, _len: usize, readonly: bool) -> bool {
            if readonly {
                self.readonly.insert(at);
            } else {
                self.readonly.remove(&at);
            }
            true
        }
    }

    impl Os for FakeOs {
        fn write_watch(&mut self, at: usize, len: usize, out: &mut Vec<usize>) -> bool {
            let (a, b) = (at as u64, (at + len) as u64);
            let hit: Vec<u64> = self.watched.iter().copied().filter(|p| (a..b).contains(p)).collect();
            for p in hit {
                self.watched.remove(&p);
                out.push(p as usize);
            }
            true
        }
        fn read(&mut self, at: usize, dst: &mut [u8], _checked: bool) -> bool {
            for (i, d) in dst.iter_mut().enumerate() {
                let a = at as u64 + i as u64;
                *d = self.mem.get(&(a / TILE * TILE)).map_or(0, |t| t[(a % TILE) as usize]);
            }
            true
        }
    }

    /// The mirror as bytes, with the plan applied as the sync list would.
    pub(crate) fn apply(mirror: &mut [u8], ring: &[u8], plan: &Plan) {
        for c in &plan.copies {
            mirror[c.mirror as usize..(c.mirror + c.len) as usize]
                .copy_from_slice(&ring[c.ring as usize..(c.ring + c.len) as usize]);
        }
    }

    fn setup() -> (Spine, FakeOs, Mutex<Ring>, Vec<u8>) {
        let s = Spine::new(64 * TILE);
        (s, FakeOs::default(), Mutex::new(Ring::new(32 * TILE)), vec![0; 32 * TILE as usize])
    }

    #[test]
    fn only_written_pages_of_bound_tiles_go_up() {
        let (s, mut os, ring, mut mem) = setup();
        s.dir.add(0x100_0000, 4 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 2);
        os.write(0x100_0000 + 5000, &[1, 2, 3]);
        os.write(0x100_0000 + 3 * TILE, &[9]); // unbound tile
        let plan = s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert_eq!(plan.copies, vec![SyncCopy { ring: 0, mirror: PAGE, len: PAGE }]);
        assert_eq!(mem[5000 - PAGE as usize..][..3], [1, 2, 3]);
        assert_eq!(plan.runs, vec![PageRun { address: 0x100_0000, tiles: 1 }]);
        let again = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert!(again.copies.is_empty(), "reset by the first");
    }

    #[test]
    fn tracked_tiles_are_handed_out_and_never_copied() {
        let (s, mut os, ring, mut mem) = setup();
        s.dir.add(0x100_0000, 4 * TILE, RegionKind::Watched).unwrap();
        // Tile 2 tracked (a texture), tile 0 bound, tile 3 neither.
        let first = s.track(0x100_0000 + 2 * TILE, TILE).unwrap();
        s.dir.bind_mark(0, 1);
        // Tracking forces the tiles: the first harvest hands them out whole.
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert!(p.copies.is_empty(), "nothing bound was written: {:?}", p.copies);
        assert_eq!(p.runs, vec![PageRun { address: 0x100_0000 + 2 * TILE, tiles: 1 }]);
        os.write(0x100_0000 + 2 * TILE + 8, &[5]);
        os.write(0x100_0000 + 3 * TILE, &[6]);
        os.write(0x100_0000, &[7]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.copies.len(), 1, "only the bound tile goes up");
        assert_eq!(p.copies[0].mirror, 0);
        assert_eq!(
            p.runs,
            vec![PageRun { address: 0x100_0000, tiles: 1 }, PageRun { address: 0x100_0000 + 2 * TILE, tiles: 1 }]
        );
        // Two asked, one let go: still tracked; both let go: not.
        let second = s.track(0x100_0000 + 2 * TILE, 16).unwrap();
        s.untrack(&first);
        let _ = s.harvest(3, &mut os, &ring, &mut mem, || false);
        os.write(0x100_0000 + 2 * TILE, &[1]);
        assert_eq!(s.harvest(4, &mut os, &ring, &mut mem, || false).runs.len(), 1);
        s.untrack(&second);
        os.write(0x100_0000 + 2 * TILE, &[2]);
        assert!(s.harvest(5, &mut os, &ring, &mut mem, || false).runs.is_empty());
        assert_eq!(s.tracked_tiles(), 0);
        // Outside every region: refused.
        assert!(s.track(0x900_0000, TILE).is_none());
    }

    #[test]
    fn a_mixed_page_keeps_the_cards_bytes() {
        let (s, mut os, ring, mut mem) = setup();
        let mut mirror = vec![0u8; 64 * TILE as usize];
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        os.write(0x100_0000, &[7; 64]);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.bytes, TILE, "the tile once more, as last sent");
        apply(&mut mirror, &mem, &p);
        // The card writes bytes 100..104 (in the mirror only).
        mirror[100..104].copy_from_slice(&[0xAA; 4]);
        // The title writes bytes 0..4 of the same page.
        os.write(0x100_0000, &[1, 1, 1, 1]);
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.diffed, 1);
        apply(&mut mirror, &mem, &p);
        assert_eq!(mirror[0..4], [1, 1, 1, 1]);
        assert_eq!(mirror[100..104], [0xAA; 4], "the card's bytes stay");
        assert_eq!(mirror[4..64], [7; 60]);
    }

    #[test]
    #[ignore = "known open: the \"last sent\" blind spot (digest section 17); fails until the PM decides the fix"]
    fn a_same_value_rewrite_reaches_the_mirror() {
        let (s, mut os, ring, mut mem) = setup();
        let mut mirror = vec![0u8; 64 * TILE as usize];
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        // The card bumps a counter at 0 (mirror only); the title resets it to 0.
        mirror[0..4].copy_from_slice(&[5, 0, 0, 0]);
        os.write(0x100_0000, &[0; 4]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        assert_eq!(mirror[0..4], [0; 4], "the title's reset is the last store");
    }

    #[test]
    fn aliases_take_the_page_at_every_bound_address() {
        let (s, mut os, ring, mut mem) = setup();
        let mut mirror = vec![0u8; 64 * TILE as usize];
        s.dir.add(0x200_0000, 4 * TILE, RegionKind::Pool).unwrap();
        s.dir.bind_mark(0, 4);
        {
            let mut p = s.physical();
            p.view(0x200_0000, TILE as usize, 5, 0);
            p.view(0x200_0000 + 2 * TILE as usize, TILE as usize, 5, 0);
        }
        os.write(0x200_0000, &[3; 8]);
        os.write(0x200_0000 + 2 * TILE, &[3; 8]); // same physical bytes
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        assert_eq!(mirror[0..8], [3; 8]);
        assert_eq!(mirror[2 * TILE as usize..][..8], [3; 8]);
        assert!(os.readonly.contains(&0x200_0000) && os.readonly.contains(&(0x200_0000 + 2 * TILE as usize)));
        // A write through the second alias (the fault is what tells).
        os.write(0x200_0000, &[4; 8]);
        os.write(0x200_0000 + 2 * TILE, &[4; 8]);
        assert!(s.physical().write_fault(0x200_0000 + 2 * TILE as usize, &mut os));
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        apply(&mut mirror, &mem, &p);
        assert_eq!(mirror[0..8], [4; 8], "the other alias's tile too");
        assert_eq!(mirror[2 * TILE as usize..][..8], [4; 8]);
    }

    #[test]
    fn a_full_ring_puts_the_rest_back() {
        let s = Spine::new(64 * TILE);
        let (mut os, ring, mut mem) = (FakeOs::default(), Mutex::new(Ring::new(5 * PAGE)), vec![0; 5 * PAGE as usize]);
        s.dir.add(0x100_0000, 4 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 4);
        for k in 0..4 {
            os.write(0x100_0000 + k * TILE, &[1; 64]);
            os.write(0x100_0000 + k * TILE + TILE - 1, &[1]);
        }
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.bytes, 4 * PAGE, "two tiles of two parts fit, the third does not");
        let (ring, mut mem) = (Mutex::new(Ring::new(4 * TILE)), vec![0; 4 * TILE as usize]);
        let q = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(q.copies.len(), 2, "the two put back go up whole (forced)");
        assert_eq!(q.bytes, 2 * TILE);
    }

    #[test]
    fn forced_tiles_go_up_whole_and_last_sent_is_taken_again_after_a_remap() {
        let (s, mut os, ring, mut mem) = setup();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(0x100_0000, TILE);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        s.force(0x100_0000, 1);
        s.forget_sent(0x100_0000, 1);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.bytes, TILE);
        assert_eq!(p.diffed, 0);
    }

    #[test]
    fn last_sent_is_taken_from_the_bytes_sent() {
        let (s, mut os, ring, mut mem) = setup();
        s.dir.add(0x100_0000, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        s.card_writes(0x100_0000, TILE);
        os.write(0x100_0000 + 8, &[5; 4]);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(p.copies.len(), 1);
        assert_eq!(p.bytes, TILE, "the whole tile, once");
        // Same bytes again: nothing to send.
        os.write(0x100_0000 + 8, &[5; 4]);
        assert!(s.harvest(3, &mut os, &ring, &mut mem, || false).copies.is_empty());
    }

    #[test]
    fn changed_runs_join_close_differences() {
        let sent = vec![0u8; TILE as usize];
        let mut now = sent.clone();
        now[8] = 1;
        now[40] = 1;
        now[4096 + 500] = 1;
        assert_eq!(changed(&now, &sent, WHOLE), vec![(8, 44), (4596, 4600)]);
        assert_eq!(changed(&now, &sent, 0b10), vec![(4596, 4600)]);
    }

    #[test]
    fn staging_pieces_come_back_in_any_order() {
        let mut s = Staging::new(1024);
        let a = s.alloc(100).unwrap();
        let b = s.alloc(200).unwrap();
        let c = s.alloc(300).unwrap();
        assert_eq!((a, b, c), (0, 112, 320));
        s.free(b, 200);
        assert_eq!(s.alloc(150), Some(112), "first fit, in the hole");
        s.free(a, 100);
        s.free(c, 300);
        s.free(112, 150);
        assert_eq!(s.free_bytes(), 1024);
        assert_eq!(s.alloc(1024), Some(0), "merged whole again");
    }

    #[test]
    fn the_ring_gives_back_what_landed() {
        let mut r = Ring::new(100 * 16);
        assert_eq!(r.alloc(60 * 16), Some(0));
        r.close(1);
        assert_eq!(r.alloc(50 * 16), None, "60 of 100 in use");
        r.landed(1);
        // A piece never wraps: the 40 left at the end are skipped (and count as taken).
        assert_eq!(r.alloc(50 * 16), Some(0));
        assert_eq!(r.used(), 90 * 16);
        r.close(2);
        assert_eq!(r.alloc(20 * 16), None);
        r.landed(2);
        assert_eq!(r.used(), 0);
        assert_eq!(r.alloc(20 * 16), Some(50 * 16));
    }
}
