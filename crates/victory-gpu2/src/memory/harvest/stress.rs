//! The stress test (2.8h): the harvest, the landing and the title at once,
//! on real threads, with the card lock's settings off and on. Native.
//!
//! - **Title memory** is the test's own, behind a lock a tile: a store
//!   checks the protection and writes under it (a guard cannot go in between),
//!   and marks the page written after the bytes. That lock is never held
//!   while calling into the spine.
//! - **Threads:** a harvest worker (labels, the readback list, the harvest,
//!   the sync list on the card, then the card's own writes); a landing thread
//!   that keeps two or more batches in flight, so harvests run between a
//!   readback and its landing; one or two title threads (stores that fault
//!   on sealed tiles and fetch them through the spine's own fault decision,
//!   `Spine::on_fault`; reads of card-only tiles; same-value rewrites; the
//!   hand-over of a card dword; resends, forgets and forces of title-only
//!   tiles; forces of any tile).
//! - **The oracle checks races as they happen:** a sync list never moves a
//!   card-owned mirror byte away from the card's latest value; a landing
//!   stores card-owned bytes only; a dword the title takes over (after it saw
//!   the card's value land) keeps the title's value. After a drain that
//!   fetches every sealed tile: title memory, the mirror and the expected
//!   bytes agree everywhere, and "last sent" equals the mirror on card tiles.
//! - Random yields at every take of a watched lock; a watchdog prints the
//!   lock states if nothing moves for 30 s, and reads the gauges beside the
//!   run (2.8i).
//! - **Shards** (2.8i, S): N in {1, 4, 64} with a shard a tile, so the 18
//!   tiles spread over the shards and every walk changes shard at every
//!   tile; and N = 4 with groups of 4 tiles (as production's groups of 16,
//!   a walk keeps its shard across tiles, and the 18 tiles share 4 shards:
//!   contended). The title threads also declare card writes and ask
//!   `card_written` (translation's takes), over ranges that cross shards.
//!   A thread that takes a second shard fails the run (the always-on check's
//!   debug assert).
//!
//! - **P** (2.8k): two more card-only tiles are view pages (the physical
//!   map), each also shown at an alias address beyond them that a title
//!   thread binds (or forces) mid-run, so step 4 meets an address showing a
//!   page sealed for another tile, with P's one-take snapshot off and on. A
//!   read of the alias while sealed trips the no-access read assert.
//!
//! - **Results before signals** (C10): every batch is followed by a signal
//!   (its "done") that goes through the landing's hold (`line::landing::Hold`,
//!   `narrow::Results`, as `VICTORY_RESULTS_FIRST` sets it). A title thread
//!   takes a card dword over **on the signal** of the last batch that could
//!   have written it (not on seeing its value land): it stores a value of its
//!   own at once, which must be the last. With results first off, the late
//!   landing of that batch's result puts the card's value back
//!   (`the_stress_finds_signals_told_before_results`).
//!
//! Not covered (the fallback the plan allows for, said here): view memory
//! beyond P's aliases (guards, the physical lock's write faults), DMA writes that do
//! not fault, frees and remaps of live tiles, and the readback list recorded
//! on a helper (the readbacks here run on the worker, as with one thread).

use super::super::held::STRESS_YIELDS;
use super::tests::{Back, FakeCard};
use super::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Mutex, mpsc};

const BASE: u64 = 0x100_0000;
/// Tiles 0..SHARED: card dwords and title bytes; ..CARD_ONLY: the card's
/// alone (the title only reads them: sealed, then fetched); ..TILES: the
/// title's alone.
const SHARED: u64 = 6;
const CARD_ONLY: u64 = 14;
const TILES: u64 = 18;
/// P (2.8k): tiles TILES..ALIASES are card-only view pages; ALIASES..ALL
/// show the same pages again (alias k shows view tile k - 2), unbound at
/// first.
const ALIASES: u64 = TILES + 2;
const ALL: u64 = ALIASES + 2;

fn tile_kind(k: u64) -> u8 {
    if k < SHARED {
        0
    } else if k < CARD_ONLY {
        1
    } else if k < TILES {
        2
    } else if k < ALIASES {
        1
    } else {
        3
    }
}

/// Whether title address `a` is in a card-owned dword (card-only tiles: the
/// first half of every 64 bytes; the title writes the other half now and
/// then, so seals race with its stores).
fn card_owned(a: u64) -> bool {
    let k = (a - BASE) / TILE;
    match tile_kind(k) {
        0 => a % PAGE < 64,
        1 => a % 64 < 32,
        _ => false,
    }
}

/// Sets its flag when dropped (also when unwinding).
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Release);
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
}

#[derive(Default)]
struct TileMem {
    bytes: Vec<u8>,
    dirty: u16,
    noaccess: bool,
    /// Opened by a fetch that has not stored the card's bytes yet: title
    /// accesses wait (the known shortcut: a title store in that window is
    /// overwritten by the fetch, ledger: labels; not what this test is for).
    opening: bool,
}

/// Title memory: a lock a tile.
struct Title {
    tiles: Vec<Mutex<TileMem>>,
}

impl Title {
    fn new() -> Title {
        Title { tiles: (0..ALIASES).map(|_| Mutex::new(TileMem { bytes: vec![0; TILE as usize], ..Default::default() })).collect() }
    }

    /// (An alias address is its view tile's memory.)
    fn tile(&self, at: u64) -> std::sync::MutexGuard<'_, TileMem> {
        let k = (at - BASE) / TILE;
        let k = if k >= ALIASES { k - 2 } else { k };
        self.tiles[k as usize].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A store that does not fault (the spine's own stores: a landing, a
    /// fetch): the tile must be open.
    fn store(&self, at: u64, bytes: &[u8], who: &str) {
        let mut t = self.tile(at);
        assert!(!t.noaccess, "{who} stored into a no-access tile at {at:#x}");
        let off = (at % TILE) as usize;
        t.bytes[off..off + bytes.len()].copy_from_slice(bytes);
        for p in off / PAGE as usize..=(off + bytes.len() - 1) / PAGE as usize {
            t.dirty |= 1 << p;
        }
    }

    fn snapshot(&self, k: u64) -> Vec<u8> {
        self.tiles[k as usize].lock().unwrap().bytes.clone()
    }
}

/// The platform for the spine, over [`Title`] (one per calling thread).
struct Os<'a>(&'a Title);

impl Protect for Os<'_> {
    fn noaccess(&mut self, at: usize, _len: usize) -> bool {
        self.0.tile(at as u64).noaccess = true;
        true
    }
    fn protect(&mut self, at: usize, len: usize, _readonly: bool) -> bool {
        // (A range of tiles, as the guard runs ask.)
        for at in (at..at + len.max(TILE as usize)).step_by(TILE as usize) {
            self.0.tile(at as u64).noaccess = false;
        }
        true
    }
}

impl super::Os for Os<'_> {
    fn write_watch(&mut self, at: usize, len: usize, out: &mut Vec<usize>) -> bool {
        let (a, b) = (at as u64, (at + len) as u64);
        let mut t = a.max(BASE) / TILE * TILE;
        while t < b.min(BASE + TILES * TILE) {
            let mut m = self.0.tile(t);
            for p in 0..PARTS {
                let page = t + p * PAGE;
                if m.dirty & (1 << p) != 0 && (a..b).contains(&page) {
                    m.dirty &= !(1 << p);
                    out.push(page as usize);
                }
            }
            t += TILE;
        }
        true
    }
    fn read(&mut self, at: usize, dst: &mut [u8], checked: bool) -> bool {
        SharedRead::read(self, at, dst, checked)
    }
    fn seal_private(&mut self, at: usize, _len: usize) -> PrivateSeal {
        let mut m = self.0.tile(at as u64);
        if m.dirty != 0 {
            return PrivateSeal::Dirty;
        }
        m.noaccess = true;
        PrivateSeal::Sealed
    }
    fn unseal_private(&mut self, at: usize, _len: usize) -> bool {
        let mut t = self.0.tile(at as u64);
        t.noaccess = false;
        t.opening = true;
        true
    }
    fn shared_read(&self) -> Option<&dyn SharedRead> {
        Some(self)
    }
}

impl SharedRead for Os<'_> {
    fn read(&self, at: usize, dst: &mut [u8], _checked: bool) -> bool {
        let mut a = at as u64;
        let mut done = 0;
        while done < dst.len() {
            let m = self.0.tile(a);
            assert!(!m.noaccess, "a read of ours from a no-access (sealed) tile at {a:#x}");
            let off = (a % TILE) as usize;
            let n = (TILE as usize - off).min(dst.len() - done);
            dst[done..done + n].copy_from_slice(&m.bytes[off..off + n]);
            done += n;
            a += n as u64;
        }
        true
    }
}

/// The card's side: the mirror and `R`, the card's own dwords and the
/// newest harvest whose sync list it ran.
struct Card {
    fake: FakeCard,
    /// Card-owned dword (title address) → the card's latest value.
    latest: HashMap<u64, u32>,
    /// Dwords the title took over (the card writes them no more).
    handed: HashSet<u64>,
    sent_through: u64,
    writes: bool,
    /// The last batch whose writes the card made (C10: a signal hand-over
    /// waits for its "done"), and the shared-tile dwords it wrote.
    batches: u64,
    last: Vec<u64>,
}

impl Card {
    fn dword(&self, s: &Spine, a: u64) -> u32 {
        let m = s.dir.mirror_of(a).unwrap() as usize;
        u32::from_le_bytes(self.fake.mirror[m..m + 4].try_into().unwrap())
    }

    /// The sync list of harvest `epoch`, checked: no card-owned byte moves
    /// away from the card's latest value.
    fn sync(&mut self, s: &Spine, mem: &[u8], plan: &Plan, epoch: u64) {
        self.fake.apply(mem, plan);
        for (&a, &v) in &self.latest {
            if !self.handed.contains(&a) {
                assert_eq!(self.dword(s, a), v, "harvest {epoch}'s sync list moved card dword {a:#x} away from the card's value");
            }
        }
        self.sent_through = epoch;
    }

    /// The batch's own writes: read-modify-write counters on card dwords.
    fn write(&mut self, s: &Spine, rng: &mut Rng) {
        self.last.clear();
        if !self.writes {
            return;
        }
        for _ in 0..rng.next(12) {
            // (Most on the shared tiles: they land; card-only ones are often
            // sealed; now and then a view tile, P.)
            let k = match rng.next(16) {
                0 => TILES + rng.next(2),
                1..=3 => rng.next(CARD_ONLY),
                _ => rng.next(SHARED),
            };
            let off = if tile_kind(k) == 0 { rng.next(PARTS) * PAGE + rng.next(16) * 4 } else { rng.next(TILE / 64) * 64 };
            let a = BASE + k * TILE + off;
            if self.handed.contains(&a) {
                continue;
            }
            let v = self.dword(s, a).wrapping_add(1 + rng.next(3) as u32);
            let m = s.dir.mirror_of(a).unwrap() as usize;
            self.fake.mirror[m..m + 4].copy_from_slice(&v.to_le_bytes());
            self.latest.insert(a, v);
            if tile_kind(k) == 0 {
                self.last.push(a);
            }
        }
    }
}

struct World<'a> {
    s: &'a Spine,
    title: &'a Title,
    card: &'a Mutex<Card>,
    /// One fetch at a time (as `memory::fetch_keeping`'s `ONE`).
    one: &'a Mutex<()>,
    moved: &'a AtomicU64,
    seen: &'a Seen,
}

/// What a run did (summed over runs: each kind must happen).
#[derive(Default)]
struct Seen {
    fetches: AtomicU64,
    faults: AtomicU64,
    landed: AtomicU64,
    handovers: AtomicU64,
    epochs: AtomicU64,
    /// C10: hand-overs on a signal, and signals the hold kept.
    signal_handovers: AtomicU64,
    held: AtomicU64,
}

impl World<'_> {
    fn card(&self) -> std::sync::MutexGuard<'_, Card> {
        self.card.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `memory::fetch`, with the test's card: the mirror tile behind every
    /// sync list sent (the card's lock stands for `SEND`), `R`'s slot too.
    fn fetch(&self, tile: u64) -> bool {
        let _one = self.one.lock().unwrap_or_else(|e| e.into_inner());
        if self.s.sealed_at(tile).is_none() {
            return true;
        }
        let (bytes, v) = {
            let mut c = self.card();
            let Some((m, slot)) = self.s.sealed_place(tile) else { return self.s.sealed_at(tile).is_none() };
            let (m, t) = (m as usize, TILE as usize);
            let bytes = c.fake.mirror[m..m + t].to_vec();
            if let Some(slot) = slot {
                let r = slot as usize * t;
                c.fake.twin[r..r + t].copy_from_slice(&bytes);
                c.fake.clear_marks(slot);
            }
            (bytes, c.sent_through)
        };
        let f = self.s.fetch_apply(tile, &bytes, v, &mut Os(self.title), |a, b| self.title.store(a, b, "a fetch"));
        self.title.tile(tile).opening = false;
        self.seen.fetches.fetch_add(u64::from(f.done), Relaxed);
        self.s.sealed_at(tile).is_none()
    }

    /// A title store: a no-access tile faults, and the fault goes through
    /// the spine's decision.
    fn title_write(&self, at: u64, bytes: &[u8]) {
        let mut tries = 0;
        loop {
            {
                let mut t = self.title.tile(at);
                if !t.noaccess && !t.opening {
                    let off = (at % TILE) as usize;
                    t.bytes[off..off + bytes.len()].copy_from_slice(bytes);
                    for p in off / PAGE as usize..=(off + bytes.len() - 1) / PAGE as usize {
                        t.dirty |= 1 << p;
                    }
                    return;
                }
            }
            self.fault(at, &mut tries);
        }
    }

    /// A title read (a no-access tile faults the same way).
    fn title_read(&self, at: u64, len: usize) -> Vec<u8> {
        let mut tries = 0;
        loop {
            {
                let t = self.title.tile(at);
                if !t.noaccess && !t.opening {
                    let off = (at % TILE) as usize;
                    return t.bytes[off..off + len].to_vec();
                }
            }
            self.fault(at, &mut tries);
        }
    }

    fn fault(&self, at: u64, tries: &mut u32) {
        *tries += 1;
        self.seen.faults.fetch_add(1, Relaxed);
        assert!(*tries < 10_000_000, "a title access at {at:#x} faults for ever");
        if self.title.tile(at).opening {
            // (A fetch is storing: wait for it.)
            std::thread::yield_now();
            return;
        }
        let r = self.s.on_fault(at, false, |tile| self.fetch(tile), || !self.title.tile(at).noaccess);
        match r {
            OnFault::Fetched | OnFault::Again => {}
            OnFault::NotSealed => {
                // A missed bit: the label still says sealed (its debug check
                // fires in `sealed_at`), or the tile is still closed.
                let _ = self.s.sealed_at(at);
                let t = self.title.tile(at);
                assert!(!t.noaccess || t.opening, "a fault at {at:#x} on a no-access tile the spine does not know as sealed");
            }
            OnFault::Pass => panic!("a fetch failed at {at:#x}"),
            OnFault::RefusedOurs => panic!("a title access taken for ours"),
        }
    }
}

/// One stress run. Returns nothing; panics on any check.
#[allow(clippy::too_many_arguments)]
fn run(seed: u64, small: bool, threads: usize, compare: bool, seal: bool, p_once: bool, shards: usize, epochs: u64, seen: &Seen) {
    run_with(seed, small, threads, compare, seal, p_once, shards, epochs, seen, true);
}

/// [`run`], with results first (C10) on or off.
#[allow(clippy::too_many_arguments)]
fn run_with(seed: u64, small: bool, threads: usize, compare: bool, seal: bool, p_once: bool, shards: usize, epochs: u64, seen: &Seen, first: bool) {
    run_full(seed, small, threads, compare, seal, p_once, shards, epochs, seen, first, false);
}

/// [`run_with`], in merge mode or not (`merge`: with the compare; card tiles with a slot are base tiles,
/// `harvest::merge`).
#[allow(clippy::too_many_arguments)]
fn run_full(seed: u64, small: bool, threads: usize, compare: bool, seal: bool, p_once: bool, shards: usize, epochs: u64, seen: &Seen, first: bool, merge: bool) {
    let s = Spine::new(64 * TILE);
    s.set_card_lock(if small { card_lock::SMALL } else { 0 } | if p_once { card_lock::SEALED_ONCE } else { 0 });
    // (`104`: 4 shards of groups of 4 tiles; any other N > 1: a shard a tile.)
    let (shards, shift) = match shards {
        104 => (4, 2),
        1 => (1, super::cards::GROUP_SHIFT),
        n => (n, 0),
    };
    s.set_card_shards(shards, shift);
    s.set_threads(threads);
    s.set_scatter(seed % 2 == 0);
    if compare {
        // (Merge mode, some seeds: fewer slots than card tiles, so some keep today's path.)
        s.set_compare(if merge && seed % 5 == 0 { 9 } else { 64 } * TILE, compare::CAP_MAX);
        s.set_merge(merge);
    }
    s.dir.add(BASE, TILES * TILE, RegionKind::Watched).unwrap();
    s.dir.bind_mark(0, TILES);
    s.card_writes(BASE, CARD_ONLY * TILE);
    // P: the view tiles (bound, card-only) and their aliases (not bound).
    let vbase = BASE + TILES * TILE;
    s.dir.add(vbase, (ALL - TILES) * TILE, RegionKind::Pool).unwrap();
    s.dir.bind_mark(s.dir.mirror_of(vbase).unwrap() / TILE, ALIASES - TILES);
    for v in 0..ALIASES - TILES {
        s.physical().view((vbase + v * TILE) as usize, TILE as usize, 7, v * TILE);
        s.physical().view((BASE + (ALIASES + v) * TILE) as usize, TILE as usize, 7, v * TILE);
    }
    s.card_writes(vbase, (ALIASES - TILES) * TILE);
    let title = Title::new();
    let card = Mutex::new(Card { fake: FakeCard::new(), latest: HashMap::new(), handed: HashSet::new(), sent_through: 0, writes: true, batches: 0, last: Vec::new() });
    let (one, moved) = (Mutex::new(()), AtomicU64::new(0));
    let w = World { s: &s, title: &title, card: &card, one: &one, moved: &moved, seen };
    let ring = Mutex::new(Ring::new(32 * TILE));
    let mut mem = vec![0u8; 32 * TILE as usize];
    // Harvest 1: everything whole.
    {
        let p = s.harvest(1, &mut Os(&title), &ring, &mut mem, || false);
        w.card().sync(&s, &mem, &p, 1);
        ring.lock().unwrap().landed(1);
        // (Its batch landed: its undo entries go, and new card tiles can be
        // sealed at the first labels.)
        s.landed(1);
    }
    let stop_title = AtomicBool::new(false);
    let titles = if seed % 3 == 0 { 1 } else { 2 };
    // Each title thread's expected bytes (title-owned, and dwords it took over).
    let expected: Vec<Mutex<BTreeMap<u64, u8>>> = (0..titles).map(|_| Mutex::new(BTreeMap::new())).collect();
    let (tx, rx) = mpsc::channel::<(Vec<Back>, u64, crate::line::Landing, u64)>();
    let wr = &w;
    // C10: the batches whose results have landed, and the last batch whose
    // signal the title was told.
    let results = Mutex::new(super::super::narrow::Results::new());
    let signalled = AtomicU64::new(0);
    let (results, signalled) = (&results, &signalled);
    let mut mem = std::thread::scope(|sc| {
        // (Any thread's panic, or the watchdog's, stops the title threads.)
        let _stop = StopOnDrop(&stop_title);
        // The landing thread: in order, two or more batches behind while
        // the worker runs.
        let landing = sc.spawn(move || {
            let mut queue: std::collections::VecDeque<(Vec<Back>, u64, crate::line::Landing, u64)> = Default::default();
            let mut rng = Rng(seed ^ 0x5555);
            let mut ended = false;
            let mut hold = crate::line::landing::Hold::default();
            let told = |l: &crate::line::Landing| {
                if let crate::line::Landing::Value { value, .. } = *l {
                    signalled.fetch_max(value, Release);
                }
            };
            loop {
                match rx.recv_timeout(std::time::Duration::from_millis(1)) {
                    Ok(item) => queue.push_back(item),
                    Err(mpsc::RecvTimeoutError::Disconnected) => ended = true,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let keep = if ended { 0 } else { 2 + rng.next(2) as usize };
                if queue.len() <= keep {
                    if ended && queue.is_empty() {
                        break;
                    }
                    continue;
                }
                let (backs, after, done, needs) = queue.pop_front().unwrap();
                land(wr, &backs, after);
                wr.s.landed(after);
                // (`Harvested`: the batch that took harvest `after + 1` landed its readbacks.)
                let upto = {
                    let mut r = results.lock().unwrap();
                    r.landed(after + 1);
                    r.upto()
                };
                for h in hold.take(upto) {
                    told(&h.landing);
                }
                match hold.offer(after + 1, needs, done, 0, upto) {
                    Some(l) => told(&l),
                    None => {
                        wr.seen.held.fetch_add(1, Relaxed);
                    }
                }
                wr.moved.fetch_add(1, Relaxed);
            }
        });
        // The title threads.
        let mut tts = Vec::new();
        for t in 0..titles {
            let (stop, exp) = (&stop_title, &expected[t]);
            tts.push(sc.spawn(move || {
                let mut rng = Rng(seed ^ (0x1234 + t as u64 * 0x9876));
                let own: Vec<u64> = (0..TILES).filter(|&k| tile_kind(k) != 1 && k as usize % titles == t).collect();
                while !stop.load(Acquire) {
                    let k = own[rng.next(own.len() as u64) as usize];
                    let tile = BASE + k * TILE;
                    match rng.next(100) {
                        0..=59 => {
                            // A run of the title's own bytes (past a page's card dwords).
                            let page = rng.next(PARTS) * PAGE;
                            let from = 64 + rng.next(PAGE - 64 - 1);
                            let len = (1 + if rng.next(4) == 0 { rng.next(600) } else { rng.next(12) }).min(PAGE - from);
                            let at = tile + page + from;
                            let bytes: Vec<u8> = (0..len).map(|_| rng.next(256) as u8).collect();
                            wr.title_write(at, &bytes);
                            let mut e = exp.lock().unwrap();
                            for (i, &b) in bytes.iter().enumerate() {
                                e.insert(at + i as u64, b);
                            }
                        }
                        60..=69 => {
                            // A same-value rewrite.
                            let at = tile + rng.next(PARTS) * PAGE + 64 + rng.next(PAGE - 64 - 16);
                            let now = wr.title_read(at, 16);
                            wr.title_write(at, &now);
                        }
                        70..=71 => {
                            // A touch of a card-only tile (sealed: a fetch),
                            // now and then of a view tile or its alias (P).
                            let k = match rng.next(8) {
                                0 => TILES + rng.next(ALL - TILES),
                                _ => SHARED + rng.next(CARD_ONLY - SHARED),
                            };
                            let _ = wr.title_read(BASE + k * TILE + rng.next(TILE - 4), 4);
                        }
                        77 if rng.next(8) == 0 => {
                            // P: the title binds an alias of a view page (the
                            // bind hook forces it), or only forces it.
                            let a = BASE + (ALIASES + rng.next(2)) * TILE;
                            if rng.next(2) == 0 {
                                wr.s.dir.bind_mark(wr.s.dir.mirror_of(a).unwrap() / TILE, 1);
                                wr.s.force(a, TILE, Src::BindNew);
                            } else {
                                wr.s.force(a, TILE, Src::Force);
                            }
                        }
                        72 => {
                            // A store into a card-only tile this thread owns
                            // the title bytes of (races with its seal).
                            let k = SHARED + rng.next(CARD_ONLY - SHARED);
                            if k as usize % titles == t {
                                let at = BASE + k * TILE + rng.next(TILE / 64) * 64 + 32 + rng.next(28);
                                let bytes: Vec<u8> = (0..1 + rng.next(4)).map(|_| rng.next(256) as u8).collect();
                                wr.title_write(at, &bytes);
                                let mut e = exp.lock().unwrap();
                                for (i, &b) in bytes.iter().enumerate() {
                                    e.insert(at + i as u64, b);
                                }
                            }
                        }
                        80..=83 if tile_kind(k) == 2 => {
                            if rng.next(2) == 0 {
                                wr.s.resend(tile, TILE, Src::Other);
                            } else {
                                wr.s.forget_sent(tile, TILE, Src::Other);
                            }
                        }
                        84..=87 => {
                            let k = rng.next(TILES);
                            wr.s.force(BASE + k * TILE, TILE, Src::Force);
                        }
                        73..=76 => {
                            // Translation's takes (2.8i): a declared card
                            // write over card tiles (they are card tiles
                            // already: nothing changes), a look over any range.
                            let k = rng.next(CARD_ONLY);
                            let n = 1 + rng.next(CARD_ONLY - k);
                            wr.s.card_writes(BASE + k * TILE + rng.next(TILE), (n - 1) * TILE + 1);
                            let k = rng.next(TILES);
                            let any = wr.s.card_written(BASE + k * TILE, (1 + rng.next(TILES - k)) * TILE);
                            assert!(any || k >= CARD_ONLY, "card_written missed a card tile from {k}");
                        }
                        88..=89 if tile_kind(k) == 0 => {
                            // The hand-over of a card dword: the card stops,
                            // the title waits to see its value land, then
                            // writes the value before it.
                            let a = tile + rng.next(PARTS) * PAGE + rng.next(16) * 4;
                            let target = {
                                let mut c = wr.card();
                                if c.handed.contains(&a) {
                                    continue;
                                }
                                c.handed.insert(a);
                                c.latest.get(&a).copied().unwrap_or(0)
                            };
                            let started = std::time::Instant::now();
                            loop {
                                let v = u32::from_le_bytes(wr.title_read(a, 4).try_into().unwrap());
                                if v == target {
                                    break;
                                }
                                assert!(started.elapsed().as_secs() < 20, "card dword {a:#x} never landed ({v} != {target})");
                                if stop.load(Acquire) {
                                    break;
                                }
                                std::thread::yield_now();
                            }
                            if stop.load(Acquire) {
                                // (Not taken over: the card's value stays the truth.)
                                wr.card().handed.remove(&a);
                                continue;
                            }
                            let old = target.wrapping_sub(1).to_le_bytes();
                            wr.title_write(a, &old);
                            wr.seen.handovers.fetch_add(1, Relaxed);
                            let mut e = exp.lock().unwrap();
                            for (i, &b) in old.iter().enumerate() {
                                e.insert(a + i as u64, b);
                            }
                        }
                        90..=93 => {
                            // C10, the hand-over on a signal: the card stops
                            // writing a dword the last batch wrote (on a tile
                            // of this thread's); the title waits for that
                            // batch's "done", then stores at once (no look at
                            // the value).
                            let (want, mine, a) = {
                                let mut c = wr.card();
                                let Some(&a) = c.last.iter().find(|&&a| ((a - BASE) / TILE) as usize % titles == t && !c.handed.contains(&a)) else {
                                    continue;
                                };
                                c.handed.insert(a);
                                let v = c.latest.get(&a).copied().unwrap_or(0);
                                (c.batches, v.wrapping_sub(1 + rng.next(2) as u32), a)
                            };
                            let started = std::time::Instant::now();
                            while signalled.load(Acquire) < want && !stop.load(Acquire) {
                                assert!(started.elapsed().as_secs() < 20, "the done of batch {want} never came");
                                std::thread::yield_now();
                            }
                            if stop.load(Acquire) {
                                wr.card().handed.remove(&a);
                                continue;
                            }
                            let bytes = mine.to_le_bytes();
                            wr.title_write(a, &bytes);
                            wr.seen.signal_handovers.fetch_add(1, Relaxed);
                            let mut e = exp.lock().unwrap();
                            for (i, &b) in bytes.iter().enumerate() {
                                e.insert(a + i as u64, b);
                            }
                        }
                        _ => std::thread::sleep(std::time::Duration::from_micros(50)),
                    }
                }
            }));
        }
        // The worker (this scope's own thread runs the watchdog).
        let (ring, mut mem) = (&ring, std::mem::take(&mut mem));
        let stop = &stop_title;
        let worker = sc.spawn(move || {
            let _stop = StopOnDrop(stop);
            let mut rng = Rng(seed ^ 0xABCD);
            let mut os = Os(wr.title);
            super::super::held::worker_is_me();
            let mut taken_upto = 0u64;
            for e in 2..epochs {
                // C10: harvest `e` takes the batches handed over since the last one.
                {
                    let mut r = results.lock().unwrap();
                    let issued = r.issued();
                    r.taken(e, taken_upto + 1..=issued);
                    taken_upto = issued;
                }
                let keep = if seal { wr.s.label(&[(BASE, ALIASES * TILE)], &mut os, &|_| false) } else { vec![(BASE, ALIASES * TILE)] };
                let backs: Vec<Back> = {
                    let mut c = wr.card();
                    keep.iter().map(|&(a, n)| c.fake.read_back(wr.s, e, a, n)).collect()
                };
                // (As the memory worker: a tile forced where a page sealed
                // for another tile shows is fetched first.)
                for t in wr.s.sealed_behind_forced() {
                    let _ = wr.fetch(t);
                }
                let p = wr.s.harvest(e, &mut os, &ring, &mut mem, || false);
                // Batch `e`: the card's writes; its ranges handed over (a ticket),
                // its "done" put behind it.
                let needs = {
                    let mut c = wr.card();
                    c.sync(wr.s, &mem, &p, e);
                    c.write(wr.s, &mut rng);
                    c.batches = e;
                    let mut r = results.lock().unwrap();
                    r.handed(1);
                    if first { r.issued() } else { 0 }
                };
                ring.lock().unwrap().landed(e);
                let done = crate::line::Landing::Value { address: 0x8, value: e, wide: false };
                tx.send((backs, e - 1, done, needs)).unwrap();
                wr.moved.fetch_add(1, Relaxed);
                wr.seen.epochs.fetch_add(1, Relaxed);
            }
            mem
        });
        // Watchdog: the title threads stop once the worker is done.
        let mut last = (0, std::time::Instant::now());
        while !worker.is_finished() {
            std::thread::sleep(std::time::Duration::from_millis(20));
            // The watch's gauges beside the run (they never wait).
            let _ = (s.card_tiles_now(), s.both_now(), s.card_windows(), s.locks_shown(), s.held_over(60_000));
            let m = moved.load(Relaxed);
            if m != last.0 {
                last = (m, std::time::Instant::now());
            } else if last.1.elapsed().as_secs() > 30 {
                let st = s.locks_shown();
                panic!("stress: nothing moved for 30 s (seed {seed}, shards {shards}, shift {shift}): {} | {}", st[0], st[1]);
            }
        }
        let m = worker.join().expect("the worker");
        landing.join().expect("the landing thread");
        stop_title.store(true, Release);
        for t in tts {
            t.join().expect("a title thread");
        }
        m
    });
    // The drain: no more card writes; every sealed tile fetched; quiet
    // harvests whose readbacks land at once.
    w.card().writes = false;
    for t in s.sealed_in(BASE, ALIASES * TILE) {
        assert!(w.fetch(t), "the drain's fetch of {t:#x}");
    }
    for e in epochs..epochs + 4 {
        let backs: Vec<Back> = {
            let mut c = w.card();
            vec![c.fake.read_back(&s, e, BASE, ALIASES * TILE)]
        };
        let p = s.harvest(e, &mut Os(&title), &ring, &mut mem, || false);
        w.card().sync(&s, &mem, &p, e);
        ring.lock().unwrap().landed(e);
        land(&w, &backs, e - 1);
    }
    // The final check.
    let c = w.card();
    let mut want: BTreeMap<u64, u8> = BTreeMap::new();
    for (&a, &v) in &c.latest {
        for (i, b) in v.to_le_bytes().iter().enumerate() {
            want.insert(a + i as u64, *b);
        }
    }
    for e in &expected {
        for (&a, &b) in e.lock().unwrap().iter() {
            want.insert(a, b);
        }
    }
    let tag = format!("seed {seed}, small {small}, threads {threads}, compare {compare}, merge {merge}, seal {seal}, P {p_once}, shards {shards} of {} tiles", 1u64 << shift);
    // (Aliases: their title bytes are their view tile's; their mirror tile,
    // once bound, is not checked: landings store at the view address.)
    for k in 0..ALIASES {
        let t = BASE + k * TILE;
        let mine = title.snapshot(k);
        let m = s.dir.mirror_of(t).unwrap() as usize;
        let mirror = &c.fake.mirror[m..m + TILE as usize];
        for i in 0..TILE as usize {
            let a = t + i as u64;
            let e = want.get(&a).copied().unwrap_or(0);
            assert!(
                mine[i] == e && mirror[i] == e,
                "{tag}: tile {k} byte {i:#x}: title {} mirror {} expected {e} (card-owned {})",
                mine[i],
                mirror[i],
                card_owned(a)
            );
        }
        if tile_kind(k) != 2 {
            if s.card.lock(t, At::Test).get(&t).is_some_and(|ct| ct.base) {
                // Merge mode: no "last sent"; the base holds the mirror's bytes.
                assert!(s.last_sent(t).is_none() && c.fake.settled(&s, t), "{tag}: the base of card tile {k}");
            } else {
                assert!(s.last_sent(t).as_deref() == Some(mirror), "{tag}: last sent of card tile {k}");
            }
        }
    }
}

/// A batch's readbacks landed (`readback::land`), checked: only card-owned
/// bytes are stored.
fn land(w: &World<'_>, backs: &[Back], after: u64) {
    let s = w.s;
    let store = |a: u64, b: &[u8]| {
        for i in 0..b.len() as u64 {
            assert!(card_owned(a + i), "a landing stored title-owned byte {:#x}", a + i);
        }
        w.title.store(a, b, "a landing");
        w.seen.landed.fetch_add(b.len() as u64, Relaxed);
    };
    /// The compare's landing: its stores, and (merge mode) its reads of title memory.
    struct Lands<'a, F: FnMut(u64, &[u8])>(&'a Title, F);
    impl<F: FnMut(u64, &[u8])> Store for Lands<'_, F> {
        fn run(&mut self, at: u64, bytes: &[u8], _whole: bool) {
            (self.1)(at, bytes)
        }
        fn read(&mut self, at: u64, dst: &mut [u8]) -> bool {
            // (As `safe::read`: no fault; the tile is not sealed, the landing holds its shard.)
            let t = self.0.tile(at);
            assert!(!t.noaccess, "a landing read a no-access (sealed) tile at {at:#x}");
            let off = (at % TILE) as usize;
            dst.copy_from_slice(&t.bytes[off..off + dst.len()]);
            true
        }
    }
    for back in backs {
        for (a, bytes) in &back.whole {
            s.land(*a, bytes, after, |a, b| store(a, b));
        }
        if let Some((set, out)) = &back.set {
            s.land_compared_with(set, out, after, Lands(w.title, |a: u64, b: &[u8]| store(a, b))).expect("a sound out buffer");
        }
    }
}

/// The stress in merge mode (`harvest::merge`): the compare on, card tiles with a slot keep no "last sent".
/// The same runs as the main test's compare half. `VICTORY_STRESS_KEEP_GOING=1`: failures are counted by
/// kind and printed, not raised (to compare the rate and kind with the main test's).
#[test]
fn the_stress_in_merge_mode_ends_exact() {
    stress_rounds(true);
}

/// As the main test with the compare on and merge mode off, counted the same way (the reference for
/// [`the_stress_in_merge_mode_ends_exact`]; runs only with `VICTORY_STRESS_KEEP_GOING=1`).
#[test]
fn the_stress_with_the_compare_counted() {
    if std::env::var("VICTORY_STRESS_KEEP_GOING").is_ok_and(|v| v == "1") {
        stress_rounds(false);
    }
}

fn stress_rounds(merge: bool) {
    STRESS_YIELDS.fetch_add(1, Relaxed);
    let rounds: u64 = std::env::var("VICTORY_STRESS_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let keep_going = std::env::var("VICTORY_STRESS_KEEP_GOING").is_ok_and(|v| v == "1");
    let list: Vec<usize> = std::env::var("VICTORY_STRESS_SHARDS")
        .ok()
        .map(|v| v.split(',').filter_map(|x| x.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![1, 4, 64, 104]);
    let mut n = 0u64;
    let seen = Seen::default();
    let mut kinds: BTreeMap<String, (u64, String)> = BTreeMap::new();
    for round in 0..rounds {
        for &shards in &list {
            for small in [false, true] {
                for threads in [1, 2, 4] {
                    for (seal, p_once) in [(false, false), (true, false), (true, true)] {
                        n += 1;
                        let seed = 0x0123_4567_89AB_CDEF ^ (n * 0x9E37_79B9) ^ (round << 40) ^ 0x4D45_5247;
                        if !keep_going {
                            run_full(seed, small, threads, true, seal, p_once, shards, 40, &seen, true, merge);
                            continue;
                        }
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_full(seed, small, threads, true, seal, p_once, shards, 40, &seen, true, merge)));
                        if let Err(e) = r {
                            let said = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
                            // The kind: the message with its numbers taken out.
                            let kind: String = said.chars().map(|c| if c.is_ascii_digit() { '#' } else { c }).collect::<String>().split('#').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("#");
                            let k = kinds.entry(kind).or_insert((0, said));
                            k.0 += 1;
                        }
                    }
                }
            }
        }
    }
    STRESS_YIELDS.fetch_sub(1, Relaxed);
    let got = |a: &AtomicU64| a.load(Relaxed);
    let failed: u64 = kinds.values().map(|k| k.0).sum();
    eprintln!(
        "stress (merge {merge}): {n} runs, {failed} failed: {} harvests, {} fetches, {} faults, {} bytes landed, {} hand-overs, {} on a signal",
        got(&seen.epochs),
        got(&seen.fetches),
        got(&seen.faults),
        got(&seen.landed),
        got(&seen.handovers),
        got(&seen.signal_handovers)
    );
    for (kind, (count, first)) in &kinds {
        eprintln!("stress (merge {merge}) kind x{count}: {kind}\n    first: {first}");
    }
    assert!(got(&seen.landed) > 0 && got(&seen.handovers) > 0, "the runs did too little");
    assert!(keep_going || failed == 0);
}

/// Seeded runs over the settings (off and on), P (with the labels), harvest threads 1, 2 and 4,
/// the compare and the labels on and off, card shards 1, 4 and 64 a tile
/// each, and 4 of groups of 4 tiles (`104`) (2.8i).
#[test]
fn the_harvest_the_landing_and_the_title_at_once_end_exact() {
    STRESS_YIELDS.fetch_add(1, Relaxed);
    let rounds: u64 = std::env::var("VICTORY_STRESS_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    // (`VICTORY_STRESS_SHARDS=4,64`: only those, for a mutation check of the shards' paths.)
    let list: Vec<usize> = std::env::var("VICTORY_STRESS_SHARDS")
        .ok()
        .map(|v| v.split(',').filter_map(|x| x.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![1, 4, 64, 104]);
    let mut n = 0u64;
    let seen = Seen::default();
    for round in 0..rounds {
        for &shards in &list {
            for small in [false, true] {
                for threads in [1, 2, 4] {
                    for compare in [false, true] {
                        for (seal, p_once) in [(false, false), (true, false), (true, true)] {
                            n += 1;
                            let seed = 0x0123_4567_89AB_CDEF ^ (n * 0x9E37_79B9) ^ (round << 40);
                            run(seed, small, threads, compare, seal, p_once, shards, 40, &seen);
                        }
                    }
                }
            }
        }
    }
    STRESS_YIELDS.fetch_sub(1, Relaxed);
    let got = |a: &AtomicU64| a.load(Relaxed);
    let said = format!(
        "{n} runs: {} harvests, {} fetches, {} faults, {} bytes landed, {} hand-overs",
        got(&seen.epochs),
        got(&seen.fetches),
        got(&seen.faults),
        got(&seen.landed),
        got(&seen.handovers)
    );
    let said = format!("{said}, {} hand-overs on a signal ({} signals held)", got(&seen.signal_handovers), got(&seen.held));
    eprintln!("stress: {said}");
    assert!(got(&seen.fetches) >= n / 2 && got(&seen.faults) > 0 && got(&seen.landed) > 0 && got(&seen.handovers) > 0, "the runs did too little: {said}");
    assert!(got(&seen.signal_handovers) > 0 && got(&seen.held) > 0, "no hand-over on a signal: {said}");
}

/// C10: with results first off (the old path: "done" lands with its batch),
/// the stress's hand-overs on a signal lose the title's store: the stress
/// sees the defect it is there to catch.
#[test]
fn the_stress_finds_signals_told_before_results() {
    STRESS_YIELDS.fetch_add(1, Relaxed);
    let seen = Seen::default();
    let mut failed = 0;
    let mut tried = 0;
    for n in 0..64u64 {
        let seed = 0x0C10_0000_0000_0001 ^ (n * 0x9E37_79B9);
        tried += 1;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_with(seed, n % 2 == 0, 1 + (n as usize % 2), n % 3 == 0, false, false, 4, 40, &seen, false)
        }));
        if r.is_err() {
            failed += 1;
            if failed >= 1 {
                break;
            }
        }
    }
    STRESS_YIELDS.fetch_sub(1, Relaxed);
    assert!(failed > 0, "{tried} runs with results first off ended exact ({} hand-overs on a signal)", seen.signal_handovers.load(Relaxed));
}
