//! Merge mode (on by default wherever the compare runs, `VICTORY_MERGE=0` turns it off; the PM's, 2026-12-02;
//! `docs/MEMORY-BUILD-BRIEF-MERGE.md`, digest 59): card writes are kept by a
//! merge **on the card**, and the CPU keeps no copy of what it sent. Platform-free; tested natively.
//!
//! **The base.** The compare's reference `R` changes meaning for a card tile with a slot (a **base tile**,
//! [`CardTile::base`]): its slot holds the bytes title memory held when we last looked (at the last upload, or
//! the last landed card result). So title memory equals the base except where the title stored since, and the
//! mirror equals the base except where the card wrote and the result has not landed.
//!
//! **The passes** (the shaders are in `compare`'s card side; the native tests' card is [`tests::Card`]):
//! - **Merge**, in the sync list: a base tile's dirty 4 KiB parts go up whole ([`MergeCopy`]), and per byte,
//!   where the uploaded byte differs from the base, it is stored to the mirror and to the base. A byte the
//!   title did not change is not touched, whatever the card wrote there. No "last sent", no diff, no undo log.
//! - **Find** (the compare, in the readback list, where it runs today): a 256-byte block whose mirror bytes
//!   differ from the base's is copied out as a pair, new then old (`compare::Set::pairs`), into the compare's
//!   out buffer, which the list copies to staging. The base is not written. A per-block mark (a hash of the pair) keeps a pair that was copied out from being copied again
//!   while neither side has changed.
//! - **Landing** ([`land`]): for each byte of a found block where new differs from old: where title memory
//!   still holds old, new is stored; where the title stored meanwhile, the title's byte stays and the tile is
//!   forced, so it goes up again. Either way the byte is **acked**.
//! - **Ack** ([`Ack`], [`AckRecord`]), first in the next sync list that visits the tile, ahead of its merges:
//!   `base := new where base == old`, per byte. The visit that takes a tile's acks also uploads the parts
//!   they touch, read after the landing's stores (one take of the tile's shard covers both).
//!
//! **Why the ack compares** (found while walking the sequences; design B's ack stored without a look). A
//! harvest may read a part while it holds a title store Y, the title may then put the old value back, and
//! the landing, seeing the old value, stores the card's C. Y's merge runs first on the card and sets mirror
//! and base to Y. A plain ack would then set the base to C, the upload that follows (title memory holds C)
//! would find nothing to send, and the mirror would keep Y for good. With the compare the ack finds the base
//! moved and leaves it; the upload sees C against Y and sends it.
//!
//! **Why every differing byte is acked, stored or not.** A byte the landing leaves to the title still gets
//! `base := new`: then the base equals the mirror there, the title's byte differs from the base and goes up
//! with the forced tile, and it wins on the card whatever it holds by then (also the old value put back).
//!
//! **The find copies a block whenever its pair is not the one last copied out**, also when the two sides are
//! equal again (found by the audit, run `mg-audit600`: 128 bytes in 68k tile audits). The base lags title
//! memory by the acks on their way, so a card write that puts back the value the base still holds makes
//! mirror and base equal while title memory holds the landed value of the write before: no difference to
//! find, and once the ack arrives a difference nobody looks for. Today's compare does not have this (it sets
//! its reference to the mirror on the card, at once). So the mark of an equal pair is 0, and an equal block
//! whose mark is not 0 (a copy of it is still to land) is copied out; its landing, with the ack to come laid
//! over `old`, stores the value the card put back.
//!
//! **Marks live from a find to its landing's ack** (review: as first built they were never taken back, and a
//! pair that came again, a flag the card sets and the title clears, was hidden for good). The ack clears the
//! mark of every block it has a record for, applied or not, and every found byte is acked, so a pair is
//! copied out again once its landing's acks ran. A whole fill of a slot and a fetch clear the slot's marks
//! too: they set the base without a landing.
//!
//! **Old, as the landing knows it.** A block found again before an earlier landing's acks reached the card
//! comes back with the base as it was. An ack the find did not see (not in a sync list yet, or in one at or
//! after the find's harvest) is laid over `old`, oldest first, **where its premise still held when the find
//! ran**: where the found `old` byte is the one the ack expects. There the ack will apply, the base will hold
//! what the earlier landing stored, and title memory is compared with that. Where the found `old` differs
//! from what the ack expects, a merge moved the base in between (a title store that a harvest read before
//! the earlier landing), the ack will not apply, and the found `old` stands; title memory then counts as
//! untouched by the title if it holds either the found `old` or what the earlier landing stored (review: as
//! first built the ack was laid over unconditionally, and a card write after such a merge was taken for a
//! title store and never landed).
//!
//! shortcut: **a tile with no base slot** (`R` full) keeps today's path whole: "last sent", the CPU diff,
//! records and the whole-range readback (counted `merge_noslot_visits`; ledger).
//!
//! shortcut: **the known gap** (the old core's, same window; ledger): a title store of the value the base
//! holds, made while a card write to that byte is in flight, is not seen, and the landing stores the card's
//! value over it.
//!
//! shortcut (ledger, each named where it is made): a byte left to the title forces its whole tile, not its
//! part; title memory that cannot be read at a landing gives the tile's card results up (a resend); a mark
//! is a 64-bit hash of its pair (a different pair with the same hash stays hidden until the block's mark is
//! next cleared); a card-route title copy has no readback of its own in merge mode (`Card::onto_mirror`);
//! a find's out buffer is sized by what the last two finds of the same written ranges found, or for ranges
//! not seen yet by what the last finds found on its tiles (`Spine::compare_set`), and one that
//! overflows is carried as a compare's is.

use super::slim::nonzero_bytes;
use super::*;

/// A base tile's dirty parts in a plan: `len` bytes (whole 4 KiB parts) from ring byte `ring`, merged into
/// the mirror from byte `mirror` and into `R` from byte `base`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MergeCopy {
    pub ring: u64,
    pub mirror: u64,
    pub base: u64,
    pub len: u64,
    /// The title tile it is for.
    pub title: u64,
}

/// Bytes of a merge entry.
pub(crate) const ENTRY_BYTES: u64 = 16;

/// What the merge's shader reads for one 4 KiB part: the part's byte in the ring, its byte in its mirror
/// window (`dword`: its first dword's index there), its byte in `R`.
pub(crate) fn entry(ring: u64, dword: u32, base: u64) -> [u32; 4] {
    assert!(ring <= u64::from(u32::MAX) && base <= u64::from(u32::MAX) && ring.is_multiple_of(16), "a merge entry outside its fields: ring {ring:#x} base {base:#x}");
    [ring as u32, dword << 2, base as u32, 0]
}

/// Entries as the bytes the shader reads (little-endian dwords).
pub(crate) fn entry_bytes(entries: &[[u32; 4]]) -> &[u8] {
    // SAFETY: arrays of four `u32`s with no padding; any bytes are valid `u8`s.
    unsafe { std::slice::from_raw_parts(entries.as_ptr().cast::<u8>(), std::mem::size_of_val(entries)) }
}

/// The ack records of a plan: `count` records of [`ACK_BYTES`] from ring byte `ring`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AckPiece {
    pub ring: u64,
    pub count: u32,
}

/// Bytes of an ack record.
pub(crate) const ACK_BYTES: u64 = 12;

/// One ack of a dword of `R`: bits 0-27 of `key` its dword index in `R` (the slot in bits 14-27), bits 28-31
/// a byte mask; where a masked byte of `R` equals `old`'s, it takes `new`'s.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AckRecord {
    pub key: u32,
    pub new: u32,
    pub old: u32,
}

impl AckRecord {
    pub fn index(self) -> u32 {
        self.key & 0x0FFF_FFFF
    }

    pub fn mask(self) -> u8 {
        (self.key >> 28) as u8
    }
}

/// Records as the bytes the shader reads (little-endian dwords).
pub(crate) fn ack_bytes(records: &[AckRecord]) -> &[u8] {
    // SAFETY: `AckRecord` is three `u32`s with no padding; any bytes are valid `u8`s.
    unsafe { std::slice::from_raw_parts(records.as_ptr().cast::<u8>(), std::mem::size_of_val(records)) }
}

/// What the ack's shader stores: `base` with the masked bytes that equal `old`'s taken from `new`.
pub(crate) fn ack_apply(base: u32, mask: u8, new: u32, old: u32) -> u32 {
    let mut out = base;
    for k in 0..4 {
        let m = 0xFFu32 << (8 * k);
        if mask >> k & 1 == 1 && base & m == old & m {
            out = out & !m | new & m;
        }
    }
    out
}

/// What the merge's shader does to one dword: where `ring` differs from `base`, the mirror and the base take
/// the ring's byte. Returns (mirror, base).
pub(crate) fn merge_apply(ring: u32, mirror: u32, base: u32) -> (u32, u32) {
    let x = ring ^ base;
    let mut m = 0u32;
    for k in 0..4 {
        if x >> (8 * k) & 0xFF != 0 {
            m |= 0xFF << (8 * k);
        }
    }
    (mirror & !m | ring & m, ring)
}

/// What one landing took from the card on one tile: for every byte where a found block differed from the
/// base, the card's byte (`new`) and the base's as the landing knew it (`old`). Kept as the records the card
/// will read (made on the landing thread; the harvest worker only copies them into the ring).
#[derive(Default)]
pub(super) struct Ack {
    /// The harvest whose sync list carries it (none: the tile's next visit takes it).
    pub epoch: Option<u64>,
    /// One a dword, ascending; the tile's slot is in the keys.
    recs: Vec<AckRecord>,
    /// The 4 KiB parts they touch.
    parts: u16,
}

impl Ack {
    /// Adds the ack of dword `dword` of the tile (after every one added before): its bytes `mask`, in slot
    /// `slot`.
    #[inline]
    fn add(&mut self, slot: u32, dword: u32, mask: u8, new: u32, old: u32) {
        debug_assert!(dword < (TILE / 4) as u32 && (1..=15).contains(&mask) && slot < 1 << 14);
        debug_assert!(self.recs.last().is_none_or(|r| r.index() < slot << 14 | dword), "ack records out of order");
        self.recs.push(AckRecord { key: slot << 14 | dword | u32::from(mask) << 28, new, old });
        self.parts |= 1 << (dword >> 10);
    }

    /// Adds the byte run at tile offset `at` (after every run added before; a run may share a dword with
    /// the one before it). The tests' way in; the landing adds dwords.
    #[cfg(test)]
    pub fn push(&mut self, slot: u32, at: usize, new: &[u8], old: &[u8]) {
        for i in 0..new.len() {
            let (d, k) = (((at + i) / 4) as u32, (at + i) % 4);
            let m = 0xFFu32 << (8 * k);
            match self.recs.last_mut() {
                Some(r) if r.index() == slot << 14 | d => {
                    r.key |= 1 << (28 + k);
                    r.new = r.new & !m | u32::from(new[i]) << (8 * k);
                    r.old = r.old & !m | u32::from(old[i]) << (8 * k);
                }
                _ => self.add(slot, d, 1 << k, u32::from(new[i]) << (8 * k), u32::from(old[i]) << (8 * k)),
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.recs.is_empty()
    }
}

/// The parts the acks of a tile that no sync list carries yet touch (its next visit uploads them).
pub(super) fn unsent_parts(acks: &[Ack]) -> u16 {
    acks.iter().filter(|a| a.epoch.is_none()).fold(0, |m, a| m | a.parts)
}

/// The records of a tile's acks that no sync list carries yet, added to `out`: one a dword (two acks over
/// one byte: the earlier one's `old`, the later one's `new`, as the two in turn would leave it when the
/// first applies). One ack waiting, the usual case, is one copy.
pub(super) fn unsent_records(acks: &[Ack], out: &mut Vec<AckRecord>) {
    let start = out.len();
    for a in acks.iter().filter(|a| a.epoch.is_none()) {
        if out.len() == start {
            out.extend_from_slice(&a.recs);
            continue;
        }
        // A second ack on the tile: merged into the first's records by dword.
        let more = &a.recs;
        let had: Vec<AckRecord> = out.drain(start..).collect();
        let (mut i, mut j) = (0, 0);
        while i < had.len() || j < more.len() {
            match (had.get(i), more.get(j)) {
                (Some(x), Some(y)) if x.index() == y.index() => {
                    let (mx, my) = (x.mask(), y.mask());
                    let (bx, by) = (super::super::scatter::byte_mask(mx), super::super::scatter::byte_mask(my));
                    // A byte both have: the earlier one's `old` where the later one follows it (its `old`
                    // is the earlier one's `new`); else the later one's own (its landing found the base
                    // moved, and the earlier ack cannot apply).
                    let mut chain = 0u32;
                    for k in 0..4 {
                        let m = 0xFFu32 << (8 * k);
                        if bx & by & m != 0 && y.old & m == x.new & m {
                            chain |= m;
                        }
                    }
                    out.push(AckRecord {
                        key: x.index() | u32::from(mx | my) << 28,
                        new: x.new & bx & !by | y.new & by,
                        old: y.old & by & !chain | x.old & (bx & !by | chain),
                    });
                    i += 1;
                    j += 1;
                }
                (Some(x), Some(y)) if x.index() < y.index() => {
                    out.push(*x);
                    i += 1;
                }
                (Some(_), Some(y)) => {
                    out.push(*y);
                    j += 1;
                }
                (Some(x), None) => {
                    out.push(*x);
                    i += 1;
                }
                (None, Some(y)) => {
                    out.push(*y);
                    j += 1;
                }
                (None, None) => unreachable!(),
            }
        }
    }
}

/// What harvest `epoch` did to base tile `ct` is undone (its sync list is never sent): acks it took wait for
/// the next visit again; a first fill it carried never ran, so the tile has no base (it goes up whole again).
pub(super) fn unsend(ct: &mut CardTile, epoch: u64) {
    if !ct.base {
        return;
    }
    ct.moved += 1;
    if ct.place.filled_in(epoch) {
        ct.base = false;
        ct.acks.clear();
        ct.place.forget();
        return;
    }
    for a in ct.acks.iter_mut().filter(|a| a.epoch == Some(epoch)) {
        a.epoch = None;
    }
}

/// Buffers [`land`] reuses from tile to tile.
#[derive(Default)]
pub(super) struct Scratch {
    /// The base's block as the landing knows it (the found `old`, with the acks to come that will apply).
    old: Vec<u8>,
    now: Vec<u8>,
    /// Per byte an ack to come touches: what the latest one stored, what the first one expects of the base.
    alt: Vec<u8>,
    expect: Vec<u8>,
    stores: Vec<Run>,
}

/// What [`land`] did beside its stores.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct BaseLanded {
    /// Bytes the card changed that the title had stored to meanwhile and that differ from the card's: left
    /// as the title's.
    pub kept: u64,
    /// Some byte was left to the title: the tile must go up again (the caller forces it, no shard held).
    pub force: bool,
    /// Title memory of some block could not be read: the tile's card results are unknowable to us (the
    /// caller resends it).
    pub unread: bool,
    /// Blocks that held nothing new once the acks to come were laid over `old` (found again before their ack
    /// reached the card).
    pub refound: u64,
    /// Runs stored, and calls of the store.
    pub runs: u64,
    pub calls: u64,
}

#[inline]
fn word(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().expect("8 bytes"))
}

/// Adds the runs of the set bits of `m` (bit `k`: byte `i + k`) to `runs`, joined to the last run where
/// they touch it.
#[inline]
fn bit_runs(mut m: u32, i: u32, runs: &mut Vec<Run>) {
    while m != 0 {
        let tz = m.trailing_zeros();
        let ones = (m >> tz).trailing_ones();
        let (s, e) = (i + tz, i + tz + ones);
        m &= !(((1u32 << ones) - 1) << tz);
        match runs.last_mut() {
            Some(r) if r.off + r.len == s => r.len = e - r.off,
            _ => runs.push(Run { off: s, len: e - s }),
        }
    }
}

/// The landing of found pairs `blocks` (addresses rising, all in base tile `tile`; each slice the mirror's
/// 256 bytes, then the base's) of a find that ran after every sync list up to `after`, the tile's shard held:
/// see the module notes. `out.stored` counts the bytes stored.
pub(super) fn land(tile: u64, ct: &mut CardTile, blocks: &[(u64, &[u8])], after: u64, store: &mut impl Store, sc: &mut Scratch, out: &mut Landing) -> BaseLanded {
    let b = compare::BLOCK as usize;
    let mut did = BaseLanded::default();
    // Acks the find saw (in a sync list up to `after`) are in its `old` already; landings come in send order,
    // so no later one needs them.
    ct.acks.retain(|a| a.epoch.is_none_or(|e| e > after));
    let mut ack = Ack::default();
    let Some(slot) = ct.place.live() else {
        // (Never: a base tile's slot is filled.)
        did.unread = true;
        return did;
    };
    let first = slot << 14;
    {
        let mut cursors: Vec<_> = ct.acks.iter().map(|a| a.recs.iter().peekable()).collect();
        sc.old.resize(b, 0);
        sc.now.resize(b, 0);
        sc.alt.resize(b, 0);
        sc.expect.resize(b, 0);
        for &(a, pair) in blocks {
            debug_assert!(pair.len() == 2 * b && a / TILE * TILE == tile && a % compare::BLOCK == 0);
            let (new, old) = pair.split_at(b);
            let off = (a - tile) as usize;
            sc.old.copy_from_slice(old);
            // The acks to come over this block, oldest first: per byte, what the first expects of the base
            // and what the latest stored (bit `j` of `pending`: byte `j` has one).
            let mut pending = [0u64; 4];
            let dwords = first + (off / 4) as u32..first + ((off + b) / 4) as u32;
            for c in cursors.iter_mut() {
                while let Some(r) = c.peek() {
                    if r.index() >= dwords.end {
                        break;
                    }
                    if r.index() >= dwords.start {
                        for k in 0..4 {
                            if r.mask() >> k & 1 == 1 {
                                let j = ((r.index() - dwords.start) * 4) as usize + k;
                                if pending[j / 64] >> (j % 64) & 1 == 0 {
                                    pending[j / 64] |= 1 << (j % 64);
                                    sc.expect[j] = (r.old >> (8 * k)) as u8;
                                }
                                sc.alt[j] = (r.new >> (8 * k)) as u8;
                            }
                        }
                    }
                    c.next();
                }
            }
            // Where the base held what the first ack expects when the find ran, the acks will apply: the
            // base as the landing knows it is what the latest one stored. Elsewhere a merge moved the base
            // (bit `j` of `moved`): the found byte stands.
            let mut moved = [0u64; 4];
            for w in 0..4 {
                let mut m = pending[w];
                while m != 0 {
                    let j = w * 64 + m.trailing_zeros() as usize;
                    m &= m - 1;
                    if sc.old[j] == sc.expect[j] {
                        sc.old[j] = sc.alt[j];
                    } else {
                        moved[w] |= 1 << (j % 64);
                    }
                }
            }
            if new == &sc.old[..] {
                did.refound += 1;
                continue;
            }
            if !store.read(a, &mut sc.now) {
                did.unread = true;
                continue;
            }
            sc.stores.clear();
            for i in (0..b).step_by(8) {
                let (n, o) = (word(new, i), word(&sc.old, i));
                let d = nonzero_bytes(n ^ o);
                if d == 0 {
                    continue;
                }
                let t = word(&sc.now, i);
                // Untouched by the title: title memory holds what the base holds; or, where a merge moved
                // the base under an ack to come, what the landing before stored.
                let mut same = !nonzero_bytes(t ^ o) & 0xFF;
                let mv = (moved[i / 64] >> (i % 64)) as u32 & 0xFF;
                if mv != 0 {
                    same |= mv & !nonzero_bytes(t ^ word(&sc.alt, i));
                }
                // The title's: it stored there since.
                let k = d & !same;
                did.kept += u64::from((k & nonzero_bytes(t ^ n)).count_ones());
                did.force |= k != 0;
                // Every differing byte is acked, stored or not: a record a dword.
                let at = ((off + i) / 4) as u32;
                if d & 0x0F != 0 {
                    ack.add(slot, at, (d & 0x0F) as u8, n as u32, o as u32);
                }
                if d & 0xF0 != 0 {
                    ack.add(slot, at + 1, (d >> 4) as u8, (n >> 32) as u32, (o >> 32) as u32);
                }
                bit_runs(d & !k, i as u32, &mut sc.stores);
            }
            if !sc.stores.is_empty() {
                store.runs(a, new, &sc.stores);
                did.calls += 1;
                did.runs += sc.stores.len() as u64;
                out.stored += sc.stores.iter().map(|r| u64::from(r.len)).sum::<u64>();
            }
        }
    }
    if !ack.is_empty() {
        ct.acks.push(ack);
    }
    did
}

/// The audit (`VICTORY_MERGE_AUDIT=N`, off unless set): every Nth harvest the readback list also copies the
/// mirror tile and the base slot of a few base tiles **with nothing unlanded** to PC memory, and the three
/// copies are compared: the mirror's, the base's and title memory. Any byte off is a protocol error
/// (`merge_audit_bad_bytes`; a line says where, at most 20 times).
///
/// **What "nothing unlanded" is, and how a false alarm is kept out.** A tile is picked ([`Spine::audit_pick`])
/// only with no ack waiting for a visit and no written range over it handed or in flight. Its generation
/// ([`CardTile::moved`]) is noted; it moves with every visit, fill, find over the tile, landing on it, forget,
/// seal and fetch. The copies are checked ([`Spine::audit_check`]) at a later harvest, once that harvest
/// knows its dirty tiles, and only if the generation has not moved, the tile is not dirty or forced, and no
/// written range over it is handed or in flight: then no card write and no upload came between the copy and
/// the check, and the title has not stored since the tile's last visit, whose list ran before the copy.
/// - Mirror against base: checked then.
/// - Base against title memory: a title store may fall between that harvest's write-watch reset and the
///   audit's read, so a difference is only a suspect; it is an error if the tile is still clean and its
///   generation still the same at the harvest after.
/// Anything else is void (`audit_void`), not an error. A tile every find looks at is never audited: the
/// audit covers the tiles the protocol has let come to rest.
///
/// **It runs on today's path too** (the compare on, merge mode off): a card tile that keeps "last sent" is
/// picked the same way, and its slot of the reference stands where the base does (the reference follows
/// every send of ours, so at rest it equals the mirror and title memory). That tells a fault of merge mode
/// from one both paths share: a card write no declared range covers shows on both as mirror off the slot.
#[derive(Default)]
pub(super) struct Audit {
    /// Every this many harvests (0: off), and the harvest the next one is due at (an audit rides a
    /// readback list, so it goes with the first harvest from then on that has one and finds a tile at rest).
    every: u64,
    due: u64,
    /// Audits picked so far (the stamp of [`CardTile::audited`]), and the shard the next one looks at.
    count: u64,
    shard: usize,
    /// Copies that came back, to check at the next harvest; and those with a difference between base and
    /// title memory seen once (bytes off mirror to base, base to title).
    arrived: Vec<AuditCopy>,
    suspects: Vec<(AuditPick, u64, u64, String)>,
    /// Tiles audited (not void), bytes off, audits void.
    pub tiles: u64,
    pub bad: u64,
    pub void: u64,
    said: u32,
}

/// A base tile picked for an audit: its title address, its mirror offset, its slot, its generation then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AuditPick {
    pub tile: u64,
    pub mirror: u64,
    pub slot: u32,
    generation: u64,
}

impl AuditPick {
    /// No base slot: the scope check's pick (`check`), only its mirror tile copied back.
    pub(crate) const MIRROR_ONLY: u32 = u32::MAX;

    /// The scope check's pick of `tile` (mirror place `mirror`) at harvest `epoch`.
    pub(super) fn mirror_only(tile: u64, mirror: u64, epoch: u64) -> AuditPick {
        AuditPick { tile, mirror, slot: Self::MIRROR_ONLY, generation: epoch }
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }
}

/// A picked tile's mirror tile and base slot as the card held them when the audit's list ran.
pub(crate) struct AuditCopy {
    pub pick: AuditPick,
    pub mirror: Box<[u8]>,
    pub base: Box<[u8]>,
}

/// Tiles one audit copies at most (2 x 64 KiB of staging each).
pub(crate) const AUDIT_TILES: usize = 32;

impl Spine {
    /// Turns merge mode's audit on: every `every` harvests (0: off).
    pub fn set_audit(&self, every: u64) {
        self.audit.lock().unwrap_or_else(|e| e.into_inner()).every = every;
    }

    /// The audits of the card tile at title address `tile` so far: those that found nothing off, those
    /// that found bytes off (void ones are in neither). None: no card tile there.
    pub fn audit_of(&self, tile: u64) -> Option<(u32, u32)> {
        let tile = tile / TILE * TILE;
        self.card.lock(tile, At::Gauges).get(&tile).map(|ct| ct.audits)
    }

    /// Tiles audited (not void), bytes off, audits void, so far.
    pub fn audit_counts(&self) -> (u64, u64, u64) {
        let a = self.audit.lock().unwrap_or_else(|e| e.into_inner());
        (a.tiles, a.bad, a.void)
    }

    /// The tiles harvest `epoch`'s readback list copies for the audit (at most `max`; none unless the
    /// audit is on and due): base tiles of one shard, the least lately audited first, with no ack
    /// waiting and no written range handed or in flight. Call it before the readback step splits its
    /// ranges (a tile a find is about to look at then moves its generation, and its audit is void).
    pub(crate) fn audit_pick(&self, epoch: u64, max: usize) -> Vec<AuditPick> {
        let (stamp, first) = {
            let mut a = self.audit.lock().unwrap_or_else(|e| e.into_inner());
            if a.every == 0 || !self.compares() || epoch < a.due || !a.arrived.is_empty() || !a.suspects.is_empty() {
                return Vec::new();
            }
            a.count += 1;
            (a.count, a.shard + 1)
        };
        let busy = self.audit_busy();
        // The next shard with a tile at rest (one shard a pick: one take).
        let mut picks = Vec::new();
        for k in 0..self.card.n() {
            let shard = (first + k) % self.card.n();
            let mut c = self.card.shard(shard, At::Gauges);
            let mut quiet: Vec<(u64, u64)> = c
                .iter()
                .filter(|(t, ct)| (ct.base || ct.sent.is_some()) && ct.label != Label::Sealed && ct.place.live().is_some() && !ct.acks.iter().any(|a| a.epoch.is_none()) && !busy.contains(*t))
                .map(|(&t, ct)| (ct.audited, t))
                .collect();
            quiet.sort_unstable();
            for (_, tile) in quiet.into_iter().take(max) {
                let Some(mirror) = self.bound_mirror(tile) else { continue };
                let Some(ct) = c.get_mut(&tile) else { continue };
                let Some(slot) = ct.place.live() else { continue };
                ct.audited = stamp;
                picks.push(AuditPick { tile, mirror, slot, generation: ct.moved });
            }
            drop(c);
            if !picks.is_empty() {
                let mut a = self.audit.lock().unwrap_or_else(|e| e.into_inner());
                a.shard = shard;
                a.due = epoch + a.every;
                break;
            }
        }
        picks
    }

    /// Tiles with a written range handed over or in flight (its find not landed).
    pub(super) fn audit_busy(&self) -> std::collections::HashSet<u64> {
        let mut b = self.in_flight.lock().unwrap_or_else(|e| e.into_inner()).tiles();
        // (The hand-over is the process's: the native tests' spines share it with other tests.)
        #[cfg(not(test))]
        b.extend(super::super::narrow::pending_tiles());
        b
    }

    /// An audit's copies came back (its list ran: the card side, at the landing of its harvest).
    pub(crate) fn audit_arrived(&self, copies: Vec<AuditCopy>) {
        // (The scope check's picks are checked now: against the title bytes kept at the pick.)
        let (checks, copies): (Vec<AuditCopy>, Vec<AuditCopy>) = copies.into_iter().partition(|c| c.pick.slot == AuditPick::MIRROR_ONLY);
        for c in checks {
            self.check_arrived(c.pick, &c.mirror);
        }
        if !copies.is_empty() {
            self.audit.lock().unwrap_or_else(|e| e.into_inner()).arrived.extend(copies);
        }
    }

    /// The audit's check, in a harvest once its dirty tiles (`dirty`) are known, before any tile is
    /// visited: see [`Audit`]. `wanted`: the tiles the harvest looked at (`memory::scope`); one it
    /// did not look at may be dirty unseen, so its audit is void.
    pub(super) fn audit_check(&self, dirty: &BTreeMap<u64, u16>, os: &mut impl Os, wanted: &dyn Fn(u64) -> bool) {
        let (arrived, suspects) = {
            let mut a = self.audit.lock().unwrap_or_else(|e| e.into_inner());
            if a.arrived.is_empty() && a.suspects.is_empty() {
                return;
            }
            (std::mem::take(&mut a.arrived), std::mem::take(&mut a.suspects))
        };
        let busy = &self.audit_busy();
        // Whether the tile is as it was picked and nothing is on its way to it.
        let still = |p: &AuditPick| {
            if dirty.contains_key(&p.tile) || busy.contains(&p.tile) || !wanted(p.tile) {
                return false;
            }
            let c = self.card.lock(p.tile, At::Gauges);
            c.get(&p.tile).is_some_and(|ct| (ct.base || ct.sent.is_some()) && ct.moved == p.generation && ct.label != Label::Sealed && !ct.acks.iter().any(|a| a.epoch.is_none()))
        };
        let (mut tiles, mut bad, mut void) = (0u64, 0u64, 0u64);
        let mut lines: Vec<String> = Vec::new();
        // (Per tile, for whoever asks about one: audits that found nothing off, audits that found bytes off.)
        let note = |tile: u64, off: bool| {
            if let Some(ct) = self.card.lock(tile, At::Gauges).get_mut(&tile) {
                if off { ct.audits.1 += 1 } else { ct.audits.0 += 1 }
            }
        };
        // Suspects of the harvest before: still clean and the same, so the title did not store around
        // the audit's read.
        for (p, mb, bt, said) in suspects {
            if still(&p) {
                tiles += 1;
                bad += mb + bt;
                note(p.tile, true);
                lines.push(said);
            } else {
                void += 1;
            }
        }
        let mut again = Vec::new();
        let mut title = vec![0u8; TILE as usize];
        for copy in arrived {
            let p = copy.pick;
            if !still(&p) || !os.read(p.tile as usize, &mut title, true) {
                void += 1;
                continue;
            }
            let off = |a: &[u8], b: &[u8]| a.iter().zip(b).filter(|(x, y)| x != y).count() as u64;
            let (mb, bt) = (off(&copy.mirror, &copy.base), off(&copy.base, &title));
            if mb + bt == 0 {
                tiles += 1;
                note(p.tile, false);
                continue;
            }
            let first = (0..TILE as usize).find(|&i| copy.mirror[i] != copy.base[i] || copy.base[i] != title[i]).unwrap_or(0);
            let said = format!(
                "tile {:#x} (mirror {:#x}, slot {}): {mb} bytes off mirror to base, {bt} base to title memory; first at {first:#x}: mirror {:#04x} base {:#04x} title {:#04x}",
                p.tile, p.mirror, p.slot, copy.mirror[first], copy.base[first], title[first]
            );
            if bt == 0 {
                // (Mirror against base needs no look at title memory: an error now.)
                tiles += 1;
                bad += mb;
                note(p.tile, true);
                lines.push(said);
            } else {
                again.push((p, mb, bt, said));
            }
        }
        let mut a = self.audit.lock().unwrap_or_else(|e| e.into_inner());
        a.suspects.extend(again);
        a.tiles += tiles;
        a.bad += bad;
        a.void += void;
        crate::budget::add(crate::budget::Counter::MergeAuditTiles, tiles);
        crate::budget::add(crate::budget::Counter::MergeAuditBadBytes, bad);
        for said in lines {
            if a.said < 20 {
                a.said += 1;
                tracing::error!(target: "memory", "memory: MERGE AUDIT: a tile with nothing unlanded is off: {said}");
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::tests::{Back, FakeCard, FakeOs, Mode, nothing, setup_mode};
    use super::*;

    const BASE: u64 = 0x100_0000;

    /// The spine, title memory, the ring and the card, in merge mode: `tiles` card tiles at [`BASE`], filled
    /// by harvest 1 (so every one with a slot is a base tile), `slots` slots in the reference.
    pub(crate) struct World {
        pub s: Spine,
        pub os: FakeOs,
        pub ring: Mutex<Ring>,
        pub mem: Vec<u8>,
        pub card: FakeCard,
        pub epoch: u64,
        pub tiles: u64,
    }

    impl World {
        pub fn new(tiles: u64, slots: u64) -> World {
            let (s, mut os, ring, mem) = setup_mode(Mode { scatter: true, compare: false });
            s.set_compare(slots * TILE, compare::CAP_MAX);
            s.set_merge(true);
            s.dir.add(BASE, tiles * TILE, RegionKind::Watched).unwrap();
            s.dir.bind_mark(0, tiles);
            // Title memory that is not all zeros: byte i holds a value of its place.
            for k in 0..tiles {
                let bytes: Vec<u8> = (0..TILE).map(|i| (i * 7 + k * 13) as u8 | 1).collect();
                os.write(BASE + k * TILE, &bytes);
            }
            s.card_writes(BASE, tiles * TILE);
            let mut w = World { s, os, ring, mem, card: FakeCard::new(), epoch: 0, tiles };
            let p = w.harvest();
            w.sync(&p);
            w.s.landed(1);
            w
        }

        /// The next harvest: its plan (not on the card yet).
        pub fn harvest(&mut self) -> Plan {
            self.epoch += 1;
            self.s.harvest(self.epoch, &mut self.os, &self.ring, &mut self.mem, || false)
        }

        /// A plan's sync list runs on the card.
        pub fn sync(&mut self, p: &Plan) {
            self.card.apply(&self.mem, p);
            self.ring.lock().unwrap().landed(p.epoch);
        }

        /// The readback list of the harvest to come (numbered `epoch + 1`), run on the card now: before
        /// that harvest's own sync list, as the line sends it.
        pub fn find(&mut self) -> (Back, u64) {
            let e = self.epoch + 1;
            (self.card.read_back(&self.s, e, BASE, self.tiles * TILE), e - 1)
        }

        /// The landing of a find's blocks: the bytes stored.
        pub fn land(&mut self, back: &(Back, u64)) -> u64 {
            back.0.land(&self.s, back.1, &mut self.os)
        }

        /// The card writes `bytes` at title address `at` (the mirror only).
        pub fn card_write(&mut self, at: u64, bytes: &[u8]) {
            let m = self.s.dir.mirror_of(at).expect("mirrored") as usize;
            self.card.mirror[m..m + bytes.len()].copy_from_slice(bytes);
        }

        pub fn title(&mut self, at: u64, len: usize) -> Vec<u8> {
            let mut b = vec![0; len];
            Os::read(&mut self.os, at as usize, &mut b, false);
            b
        }

        pub fn mirror(&self, at: u64, len: usize) -> Vec<u8> {
            let m = self.s.dir.mirror_of(at).expect("mirrored") as usize;
            self.card.mirror[m..m + len].to_vec()
        }

        /// The base's bytes for title address `at` (its tile must have a slot).
        pub fn base(&self, at: u64, len: usize) -> Vec<u8> {
            let m = self.s.dir.mirror_of(at).expect("mirrored");
            let slot = u64::from(self.card.tables[&(m / TILE)]);
            let r = (slot * TILE + m % TILE) as usize;
            self.card.twin[r..r + len].to_vec()
        }

        /// Harvests, finds and landings with nothing else going on, until nothing is left to send or find;
        /// then title memory, the mirror and the base must agree on every tile with a base.
        pub fn settle(&mut self, what: &str) {
            for round in 0.. {
                assert!(round < 8, "{what}: does not settle");
                let back = self.find();
                let p = self.harvest();
                self.sync(&p);
                let stored = self.land(&back);
                self.s.landed(self.epoch);
                let found = back.0.set.as_ref().is_some_and(|(set, out)| compare::decode(set, out, |_, _| {}).unwrap().count != 0);
                if nothing(&p) && stored == 0 && !found && round > 0 {
                    break;
                }
            }
            for k in 0..self.tiles {
                let t = BASE + k * TILE;
                let (title, mirror) = (self.title(t, TILE as usize), self.mirror(t, TILE as usize));
                let off = title.iter().zip(&mirror).position(|(a, b)| a != b);
                assert!(off.is_none(), "{what}: title memory and the mirror differ on tile {k} at {:#x}", off.unwrap());
                if self.s.card.lock(t, At::Test).get(&t).is_some_and(|ct| ct.base) {
                    assert!(self.card.settled(&self.s, t), "{what}: the base and the mirror differ on tile {k}");
                }
            }
        }
    }

    #[test]
    fn a_first_fill_makes_a_base_tile_with_no_last_sent() {
        let mut w = World::new(2, 64);
        assert!(w.s.last_sent(BASE).is_none(), "no last sent is kept");
        assert_eq!(w.base(BASE, TILE as usize), w.title(BASE, TILE as usize), "the base holds title memory");
        assert_eq!(w.mirror(BASE, TILE as usize), w.title(BASE, TILE as usize));
        // A quiet harvest sends nothing (a base tile is not visited for want of "last sent").
        let p = w.harvest();
        assert!(nothing(&p) && p.tiles == 0, "tiles visited: {}", p.tiles);
    }

    /// The mixed page: a title store to one byte of a part and a card write to another, both in flight.
    /// The part goes up whole, and the card's byte stays in the mirror.
    #[test]
    fn a_part_sent_whole_keeps_the_cards_bytes() {
        let mut w = World::new(1, 64);
        w.card_write(BASE + 100, &[0xC1, 0xC2, 0xC3, 0xC4]);
        w.os.write(BASE + 104, &[0xE1]);
        w.os.write(BASE + 98, &[0xE2]);
        let p = w.harvest();
        assert_eq!((p.merges.len(), p.merges[0].len, p.copies.len(), p.scatter.len()), (1, PAGE, 0, 0), "one part, whole, no copy and no record");
        w.sync(&p);
        assert_eq!(w.mirror(BASE + 98, 8), [0xE2, w.title(BASE + 99, 1)[0], 0xC1, 0xC2, 0xC3, 0xC4, 0xE1, w.title(BASE + 105, 1)[0]]);
        // The base took the title's bytes and not the card's: the card's are still to be found.
        assert_eq!(w.base(BASE + 100, 4), w.title(BASE + 100, 4));
        w.settle("mixed page");
        assert_eq!(w.title(BASE + 98, 7), [0xE2, w.title(BASE + 99, 1)[0], 0xC1, 0xC2, 0xC3, 0xC4, 0xE1]);
    }

    /// Sequence 1: a title store while a card write to the same byte is in flight. The title's byte stays
    /// in title memory and wins on the card; the card's other bytes land.
    #[test]
    fn a_title_store_while_a_card_write_is_in_flight_wins_on_both_sides() {
        for land_first in [false, true] {
            let mut w = World::new(1, 64);
            w.card_write(BASE + 16, &[0xC1; 8]);
            let back = w.find();
            w.os.write(BASE + 18, &[0xE1, 0xE2]);
            if land_first {
                // The landing, then the harvest that reads the title's store: its list carries the ack
                // ahead of the merge.
                assert_eq!(w.land(&back), 6, "the six bytes the title left alone");
                assert!(w.s.is_forced(BASE), "the tile goes up again");
                let p = w.harvest();
                assert!(p.acks.is_some());
                w.sync(&p);
            } else {
                // The harvest reads the store first; the landing comes after its copy, before its list.
                let p = w.harvest();
                assert!(p.acks.is_none());
                assert_eq!(w.land(&back), 6);
                w.sync(&p);
            }
            assert_eq!(w.mirror(BASE + 16, 8), [0xC1, 0xC1, 0xE1, 0xE2, 0xC1, 0xC1, 0xC1, 0xC1], "land first {land_first}");
            w.settle("store in flight");
            assert_eq!(w.title(BASE + 16, 8), [0xC1, 0xC1, 0xE1, 0xE2, 0xC1, 0xC1, 0xC1, 0xC1], "land first {land_first}");
            assert_eq!(w.s.merge_kept.load(std::sync::atomic::Ordering::Relaxed), 2);
        }
    }

    /// Sequence 2: once a card result has landed, a title store of the value the byte held before the card
    /// changed it goes up (the base holds the card's value by the time the store is merged).
    #[test]
    fn a_store_of_the_old_value_after_the_landing_goes_up() {
        for same_visit in [false, true] {
            let mut w = World::new(1, 64);
            let old = w.title(BASE + 40, 4);
            w.card_write(BASE + 40, &[9, 9, 9, 9]);
            let back = w.find();
            let p = w.harvest();
            w.sync(&p);
            assert_eq!(w.land(&back), 4);
            assert_eq!(w.title(BASE + 40, 4), [9, 9, 9, 9]);
            if !same_visit {
                // The ack goes first, in a list of its own.
                let p = w.harvest();
                assert_eq!(p.acks.map(|a| a.count), Some(1));
                w.sync(&p);
                assert_eq!(w.base(BASE + 40, 4), [9, 9, 9, 9]);
            }
            // The title resets the "counter" to its old value.
            w.os.write(BASE + 40, &old);
            let p = w.harvest();
            w.sync(&p);
            assert_eq!(w.mirror(BASE + 40, 4), old, "the old value reached the card (same visit {same_visit})");
            w.settle("old value");
            assert_eq!(w.title(BASE + 40, 4), old);
        }
    }

    /// Sequence 3: a landing between a harvest's copy of the part and its list. The ack waits for the
    /// next visit; nothing is lost and nothing is sent over the card's bytes.
    #[test]
    fn a_landing_between_the_copy_and_its_list_is_acked_by_the_next_visit() {
        let mut w = World::new(1, 64);
        w.card_write(BASE + 200, &[7; 16]);
        let back = w.find();
        w.os.write(BASE + 300, &[0xE1]);
        let p = w.harvest();
        // (The part was read before the landing's store.)
        assert_eq!(w.land(&back), 16);
        w.sync(&p);
        assert_eq!(w.mirror(BASE + 200, 16), [7; 16], "the list sent nothing over the card's bytes");
        assert_ne!(w.base(BASE + 200, 16), [7; 16], "the base is not told yet");
        let p = w.harvest();
        assert!(p.acks.is_some() && !p.merges.is_empty(), "the next visit takes the ack and the part");
        w.sync(&p);
        assert_eq!(w.base(BASE + 200, 16), [7; 16]);
        w.settle("landing between");
        assert_eq!((w.title(BASE + 200, 16), w.title(BASE + 300, 1)), (vec![7; 16], vec![0xE1]));
    }

    /// Sequence 4: a block the card writes twice, found the second time before the first landing's ack
    /// reached the card. The second landing takes as "old" what the first one stored.
    #[test]
    fn a_block_written_twice_before_its_ack_lands_both_results() {
        for ack_sent in [false, true] {
            let mut w = World::new(1, 64);
            w.card_write(BASE + 64, &[1, 1, 1, 1]);
            let first = w.find();
            let p = w.harvest();
            w.sync(&p);
            // The card writes the dword again, and another byte of the block.
            w.card_write(BASE + 64, &[2, 2, 2, 2]);
            w.card_write(BASE + 80, &[5]);
            assert_eq!(w.land(&first), 4);
            // The second find runs before the first landing's ack is on the card.
            let second = w.find();
            let p = w.harvest();
            assert!(p.acks.is_some(), "the first landing's ack rides this harvest's list");
            if ack_sent {
                w.sync(&p);
            }
            // Title memory holds the first result, the found "old" does not: with the ack laid over it,
            // the title has not stored, and the second result lands.
            assert_eq!(w.land(&second), 5, "ack sent {ack_sent}");
            assert_eq!(w.title(BASE + 64, 4), [2, 2, 2, 2]);
            if !ack_sent {
                w.sync(&p);
            }
            w.settle("written twice");
            assert_eq!((w.title(BASE + 64, 4), w.title(BASE + 80, 1)), (vec![2, 2, 2, 2], vec![5]));
            assert_eq!(w.s.merge_kept.load(std::sync::atomic::Ordering::Relaxed), 0);
        }
    }

    /// A pair copied out and unchanged since is not copied again (the mark), and a block whose ack has run
    /// differs no more.
    #[test]
    fn a_pair_is_copied_out_once() {
        let mut w = World::new(1, 64);
        w.card_write(BASE + 64, &[1, 1, 1, 1]);
        let count = |b: &(Back, u64)| b.0.set.as_ref().map_or(0, |(set, out)| compare::decode(set, out, |_, _| {}).unwrap().count);
        let first = w.find();
        assert_eq!(count(&first), 1);
        let p = w.harvest();
        w.sync(&p);
        let again = w.find();
        assert_eq!(count(&again), 0, "found, not landed yet: not copied again");
        let p = w.harvest();
        w.sync(&p);
        w.land(&first);
        w.land(&again);
        let p = w.harvest();
        w.sync(&p);
        let after = w.find();
        assert_eq!(count(&after), 0, "acked: the block differs no more");
        w.settle("copied once");
    }

    /// Sequence 5: a piece sent behind a later sync list (the review's A8). The title's store reaches the
    /// card first, the piece writes the same place after it; the find reports the card's value against
    /// the title's, and it lands.
    #[test]
    fn a_piece_behind_a_later_sync_list_lands_over_the_stores_it_ran_after() {
        let mut w = World::new(1, 64);
        w.os.write(BASE + 500, &[0xE1; 4]);
        let p = w.harvest();
        w.sync(&p);
        // The piece (translated before that harvest, sent after it) writes the same dword.
        w.card_write(BASE + 500, &[0xA1; 4]);
        let back = w.find();
        let p = w.harvest();
        w.sync(&p);
        assert_eq!(w.land(&back), 4, "old is the title's store, which title memory still holds");
        w.settle("behind a later list");
        assert_eq!(w.title(BASE + 500, 4), [0xA1; 4]);
    }

    /// The sequence that needs the ack's compare: a harvest reads a title store Y, the title puts the old
    /// value back, the landing stores the card's C over it. Y's merge runs first and moves the base; the
    /// ack must leave it, and the upload behind the ack brings C.
    #[test]
    fn an_ack_leaves_a_base_that_a_merge_moved() {
        let mut w = World::new(1, 64);
        let old = w.title(BASE + 32, 1);
        w.card_write(BASE + 32, &[0xC1]);
        let back = w.find();
        w.os.write(BASE + 32, &[0x55]);
        let p = w.harvest();
        w.os.write(BASE + 32, &old);
        assert_eq!(w.land(&back), 1, "title memory holds the old value: the card's lands");
        w.sync(&p);
        assert_eq!((w.mirror(BASE + 32, 1), w.base(BASE + 32, 1)), (vec![0x55], vec![0x55]), "the title's Y won on the card");
        let p = w.harvest();
        w.sync(&p);
        assert_eq!((w.mirror(BASE + 32, 1), w.base(BASE + 32, 1)), (vec![0xC1], vec![0xC1]), "the card holds what title memory holds");
        w.settle("ack compare");
        assert_eq!(w.title(BASE + 32, 1), [0xC1]);
    }

    /// The title stores while the write is in flight and puts the old value back before the tile goes up:
    /// the ack of the byte the landing left (base := the card's) makes the title's old value differ from
    /// the base, so it goes up and wins.
    #[test]
    fn a_kept_byte_put_back_to_the_old_value_still_wins_on_the_card() {
        let mut w = World::new(1, 64);
        let old = w.title(BASE + 32, 1);
        w.card_write(BASE + 32, &[0xC1]);
        let back = w.find();
        w.os.write(BASE + 32, &[0x55]);
        assert_eq!(w.land(&back), 0, "the title stored there");
        w.os.write(BASE + 32, &old);
        w.settle("kept, put back");
        assert_eq!((w.title(BASE + 32, 1), w.mirror(BASE + 32, 1)), (old.clone(), old));
    }

    /// Sequence 6: a tile with no base slot keeps today's path whole ("last sent", the diff, the
    /// whole-range readback), beside base tiles.
    #[test]
    fn a_tile_with_no_slot_keeps_todays_path() {
        let mut w = World::new(2, 1);
        let (a, b) = (BASE, BASE + TILE);
        let based = |w: &World, t: u64| w.s.card.lock(t, At::Test).get(&t).is_some_and(|ct| ct.base);
        assert_eq!((based(&w, a) as u8 + based(&w, b) as u8, w.s.compare_no_room()), (1, 1), "one slot, one base tile");
        let (with, without) = if based(&w, a) { (a, b) } else { (b, a) };
        assert!(w.s.last_sent(without).is_some() && w.s.last_sent(with).is_none());
        // The mixed page on both.
        for t in [with, without] {
            w.card_write(t + 1024, &[0xC7; 32]);
            w.os.write(t + 8, &[0xE7; 3]);
        }
        let back = w.find();
        assert!(back.0.compared() && back.0.whole.len() == 1, "the base tile is compared, the other read back whole");
        let p = w.harvest();
        assert_eq!((p.merged, p.noslot, p.diffed), (1, 1, 1), "one visit each way");
        assert_eq!(p.scatter.len(), 1, "the tile with no slot sends its runs as records");
        w.sync(&p);
        assert_eq!(w.land(&back), 64);
        w.settle("no slot");
        for t in [with, without] {
            assert_eq!((w.title(t + 1024, 32), w.title(t + 8, 3)), (vec![0xC7; 32], vec![0xE7; 3]));
        }
        assert_eq!(w.s.last_sent(without).unwrap(), w.title(without, TILE as usize));
    }

    /// Sequence 7: a find that overflows. A find's out buffer is sized by what the last finds found on its
    /// tiles (64 blocks with nothing known). Blocks past the cap are not taken and not marked; the ranges
    /// are compared again, with a cap of at least what the card counted, and the rest is found then, the
    /// blocks already taken left out. After the landing the last two finds of the same ranges size the next.
    #[test]
    fn an_overflowing_find_leaves_the_rest_for_the_next_one() {
        let mut w = World::new(2, 64);
        let n = 300u64;
        for k in 0..n {
            w.card_write(BASE + k * compare::BLOCK + 8, &[0xD0 | (k % 16) as u8]);
        }
        let first = w.find();
        let d = |b: &(Back, u64)| b.0.set.as_ref().map(|(set, out)| compare::decode(set, out, |_, _| {}).unwrap()).unwrap();
        let cap = |b: &(Back, u64)| b.0.set.as_ref().unwrap().0.cap;
        assert!(d(&first).overflow() && d(&first).taken == 64 && cap(&first) == 64, "{:?}", d(&first));
        // (As `narrow::land_set` at an overflow: the ranges are carried and the cap rule told the count.)
        w.s.compare_owes(d(&first).count);
        let p = w.harvest();
        w.sync(&p);
        // The carried ranges, compared again before the first landing: only what was left.
        let second = w.find();
        assert_eq!((d(&second).count, d(&second).overflow(), cap(&second)), (236, false, 300));
        assert_eq!(w.land(&first) + w.land(&second), n);
        w.settle("overflow");
        for k in 0..n {
            assert_eq!(w.title(BASE + k * compare::BLOCK + 8, 1), [0xD0 | (k % 16) as u8], "block {k}");
        }
        // The same writes again. The find is sized by the last two finds of the same ranges (the key), not
        // by the tiles' last counts (236): the harvests between found nothing there, so it is at the floor
        // and overflows, and the next takes the rest, as above.
        for k in 0..n {
            w.card_write(BASE + k * compare::BLOCK + 8, &[0x10 | (k % 16) as u8]);
        }
        let third = w.find();
        assert_eq!((d(&third).count, d(&third).overflow(), cap(&third)), (300, true, 64), "sized by the key's last finds");
        w.s.compare_owes(d(&third).count);
        let p = w.harvest();
        w.sync(&p);
        let fourth = w.find();
        assert_eq!((d(&fourth).count, d(&fourth).overflow(), cap(&fourth)), (236, false, 300));
        assert_eq!(w.land(&third) + w.land(&fourth), n);
        w.settle("sized");
    }

    /// The find's size by key: a find of written ranges seen before is sized by what the last two
    /// finds of the same ranges found (half as much again and 64), not by the tiles' last counts,
    /// which stand until a find finds blocks on the tile again.
    #[test]
    fn a_find_is_sized_by_the_last_two_finds_of_its_ranges() {
        let mut w = World::new(4, 64);
        let cap = |b: &(Back, u64)| b.0.set.as_ref().unwrap().0.cap;
        let key = |b: &(Back, u64)| b.0.set.as_ref().unwrap().0.key;
        let count = |b: &(Back, u64)| b.0.set.as_ref().map(|(set, out)| compare::decode(set, out, |_, _| {}).unwrap().count).unwrap();
        let write = |w: &mut World, n: u64, v: u8| {
            for k in 0..n {
                w.card_write(BASE + k * compare::BLOCK + 8, &[v ^ (k % 16) as u8]);
            }
        };
        let mut round = |w: &mut World, n: u64, v: u8| {
            write(w, n, v);
            let b = w.find();
            w.land(&b);
            let p = w.harvest();
            w.sync(&p);
            w.s.landed(w.epoch);
            (cap(&b), count(&b), key(&b))
        };
        let (c1, n1, k1) = round(&mut w, 40, 0xA0);
        assert_eq!((c1, n1), (64, 40), "a key not seen: the tiles' counts (none yet), the floor");
        assert_ne!(k1, 0);
        let (c2, n2, k2) = round(&mut w, 10, 0xB0);
        assert_eq!(k2, k1, "the same ranges, the same key");
        assert_eq!((c2, n2), (40 + 20 + 64, 10), "sized by the last find of the key");
        let (c3, n3, _) = round(&mut w, 0, 0);
        assert_eq!((c3, n3), (40 + 20 + 64, 0), "the larger of the last two");
        let (c4, _, _) = round(&mut w, 0, 0);
        assert_eq!(c4, 10 + 5 + 64, "the last two were 10 and 0");
        let (c5, _, _) = round(&mut w, 0, 0);
        assert_eq!(c5, 64, "two finds of nothing: the floor (the tiles' counts would still say 10)");
        w.settle("keyed");
    }

    /// Sequence 8: a card-side title copy into a tile with a base is a card write like any other: found
    /// and landed, and the base is told.
    #[test]
    fn a_card_side_copy_into_a_base_tile_is_found_and_landed() {
        let mut w = World::new(2, 64);
        w.os.write(BASE + 3000, &[0x31; 700]);
        let p = w.harvest();
        w.sync(&p);
        // The copy, mirror to mirror, into the second tile (across a part).
        let src = w.mirror(BASE + 3000, 700);
        w.card_write(BASE + TILE + 4000, &src);
        let back = w.find();
        let p = w.harvest();
        w.sync(&p);
        // (Every byte the copy changed: a few already held the value.)
        let stored = w.land(&back);
        assert!((600..=700).contains(&stored), "{stored}");
        w.settle("card-side copy");
        assert_eq!(w.title(BASE + TILE + 4000, 700), vec![0x31; 700]);
    }

    /// Sequence 9: a sealed base tile and its fetch. Sealed only with nothing of it on its way (no ack
    /// waiting, its last visit's batch landed); the fetch brings every card byte to title memory, the
    /// fetch's list copies the same bytes into the base, and a title store of the old value then goes up.
    #[test]
    fn a_sealed_base_tile_is_fetched_whole_and_its_base_follows() {
        let mut w = World::new(1, 64);
        let old = w.title(BASE + 100, 4);
        // An ack still waiting: not sealed.
        w.card_write(BASE + 100, &[4, 4, 4, 4]);
        let back = w.find();
        let p = w.harvest();
        w.sync(&p);
        w.land(&back);
        let listed = |_: u64| false;
        assert_eq!(w.s.label(&[(BASE, TILE)], &mut w.os, &listed), vec![(BASE, TILE)], "an ack waits: not sealed");
        // The ack goes; its batch lands; and the tile is left alone long enough.
        let p = w.harvest();
        w.sync(&p);
        w.s.landed(w.epoch);
        for _ in 0..RECENT + seal_retry() {
            let p = w.harvest();
            assert!(nothing(&p));
            w.s.landed(w.epoch);
        }
        assert!(w.s.label(&[(BASE, TILE)], &mut w.os, &listed).is_empty(), "sealed: not compared any more");
        assert!(w.os.noaccess.contains(&BASE));
        // The card writes on; nothing is found or landed while it is sealed.
        w.card_write(BASE + 100, &[6, 6, 6, 6]);
        w.card_write(BASE + 9000, &[8; 40]);
        // The fetch: the mirror tile to title memory, and into the base by the same list.
        let v = w.epoch;
        let (m, slot) = w.s.sealed_place(BASE).expect("sealed");
        let bytes = w.card.mirror[m as usize..(m + TILE) as usize].to_vec();
        let r = (u64::from(slot.expect("its slot")) * TILE) as usize;
        w.card.twin[r..r + TILE as usize].copy_from_slice(&bytes);
        w.card.clear_marks(slot.unwrap());
        let mut stores: Vec<(u64, Vec<u8>)> = Vec::new();
        let f = w.s.fetch_apply(BASE, &bytes, v, &mut w.os, |a, b| stores.push((a, b.to_vec())));
        for (a, b) in stores {
            w.os.write(a, &b);
        }
        assert!(f.done && f.stored == TILE);
        assert_eq!((w.title(BASE + 100, 4), w.title(BASE + 9000, 40)), (vec![6; 4], vec![8; 40]));
        // The fetch's own stores send nothing that changes the card; the old value does.
        w.os.write(BASE + 100, &old);
        let p = w.harvest();
        w.sync(&p);
        assert_eq!(w.mirror(BASE + 100, 4), old, "the same-value rewrite after a fetch reaches the card");
        w.settle("seal and fetch");
    }

    /// A base tile whose last visit's batch has not landed is not sealed (its upload may not be on the card
    /// when a fetch copies the mirror back): a forced tile, so that no title store keeps it "recent".
    #[test]
    fn a_base_tile_is_not_sealed_while_its_last_visit_has_not_landed() {
        let mut w = World::new(1, 64);
        let listed = |_: u64| false;
        w.s.force(BASE, TILE, Src::Other);
        let p = w.harvest();
        assert!(!p.merges.is_empty());
        w.sync(&p);
        assert_eq!(w.s.label(&[(BASE, TILE)], &mut w.os, &listed), vec![(BASE, TILE)], "its visit has not landed: not sealed");
        w.s.landed(w.epoch);
        // (Past the labels' retry gate.)
        for _ in 0..seal_retry() {
            let p = w.harvest();
            assert!(nothing(&p));
            w.s.landed(w.epoch);
        }
        assert!(w.s.label(&[(BASE, TILE)], &mut w.os, &listed).is_empty(), "landed: sealed");
    }

    fn seal_retry() -> u32 {
        40
    }

    /// A plan that is never sent: the acks it took wait again, its parts are forced, and a first fill
    /// that never ran leaves no base.
    #[test]
    fn a_plan_put_back_sends_its_acks_and_parts_again() {
        let mut w = World::new(1, 64);
        w.card_write(BASE + 100, &[4, 4, 4, 4]);
        let back = w.find();
        let p = w.harvest();
        w.sync(&p);
        w.land(&back);
        w.os.write(BASE + 5000, &[0xEE]);
        let lost = w.harvest();
        assert!(lost.acks.is_some() && !lost.merges.is_empty());
        w.s.put_back(&lost);
        let p = w.harvest();
        assert_eq!(p.acks.map(|a| a.count), lost.acks.map(|a| a.count), "the acks come again");
        assert!(p.merges.iter().map(|m| m.len).sum::<u64>() == TILE, "the tile was forced");
        w.sync(&p);
        w.settle("put back");
        assert_eq!((w.title(BASE + 100, 4), w.title(BASE + 5000, 1)), (vec![4; 4], vec![0xEE]));

        // An abandoned harvest (no plan to name its tiles).
        w.card_write(BASE + 200, &[3, 3]);
        let back = w.find();
        let p = w.harvest();
        w.sync(&p);
        w.land(&back);
        let lost = w.harvest();
        assert!(lost.acks.is_some());
        w.s.sync_unsent(lost.epoch);
        w.settle("abandoned");
        assert_eq!(w.title(BASE + 200, 2), [3, 3]);

        // A first fill that never ran: no base, filled again.
        let mut w = World::new(1, 64);
        w.s.forget_sent(BASE, TILE, Src::Other);
        let lost = w.harvest();
        assert!(lost.copies.len() == 1 && w.s.card.lock(BASE, At::Test).get(&BASE).is_some_and(|ct| ct.base));
        w.s.put_back(&lost);
        assert!(!w.s.card.lock(BASE, At::Test).get(&BASE).is_some_and(|ct| ct.base), "no base without its fill");
        let p = w.harvest();
        assert_eq!(p.copies.len(), 1, "filled again");
        w.sync(&p);
        w.settle("fill put back");
    }

    /// A found pair on a tile whose base was filled again since the find (a forget, a resend) lands
    /// nothing: the fill's bytes are the truth.
    #[test]
    fn a_pair_found_before_a_refill_lands_nothing() {
        let mut w = World::new(1, 64);
        w.card_write(BASE + 100, &[4, 4, 4, 4]);
        let back = w.find();
        w.s.resend(BASE, TILE, Src::Other);
        let p = w.harvest();
        assert_eq!(p.copies.len(), 1, "whole again");
        w.sync(&p);
        assert_eq!(w.land(&back), 0);
        w.settle("refill");
        assert_ne!(w.title(BASE + 100, 4), [4, 4, 4, 4], "the card's result was given up with the resend");
    }

    /// Title memory that cannot be read at the landing: the tile is resent (nothing stored by guess).
    #[test]
    fn a_landing_that_cannot_read_title_memory_resends_the_tile() {
        let mut w = World::new(1, 64);
        w.card_write(BASE + 100, &[4, 4, 4, 4]);
        let back = w.find();
        let (set, out) = back.0.set.as_ref().unwrap();
        // (A store with no read: the trait's default.)
        let l = w.s.land_compared(set, out, back.1, |_, _, _| panic!("nothing may be stored")).unwrap();
        assert_eq!(l.landing.stored, 0);
        assert!(w.s.is_forced(BASE) && !w.s.card.lock(BASE, At::Test).get(&BASE).is_some_and(|ct| ct.base));
        w.settle("unread");
    }

    impl World {
        /// An audit's pick for the harvest to come and its copies, as that harvest's readback list makes
        /// them (the card as it is now).
        fn audit_copies(&mut self) -> Vec<AuditCopy> {
            let picks = self.s.audit_pick(self.epoch + 1, 8);
            picks
                .into_iter()
                .map(|pick| {
                    let (m, r) = (pick.mirror as usize, (u64::from(pick.slot) * TILE) as usize);
                    AuditCopy { pick, mirror: self.card.mirror[m..m + TILE as usize].into(), base: self.card.twin[r..r + TILE as usize].into() }
                })
                .collect()
        }

        /// The harvest whose list carried the audit, its copies back, and the harvest that checks them.
        fn audit_round(&mut self, copies: Vec<AuditCopy>) {
            let p = self.harvest();
            self.sync(&p);
            self.s.audit_arrived(copies);
            let p = self.harvest();
            self.sync(&p);
        }
    }

    /// The audit: tiles at rest are compared, mirror, base and title memory, and are equal; a card write
    /// nothing declared, and a base that is not what title memory holds, are found; a tile the title, a
    /// find or a landing touched meanwhile is void, not an error.
    #[test]
    fn the_audit_finds_a_tile_at_rest_that_is_off_and_no_other() {
        // At rest and right.
        let mut w = World::new(2, 64);
        w.s.set_audit(1);
        let copies = w.audit_copies();
        assert!(!copies.is_empty(), "base tiles at rest are picked");
        w.audit_round(copies);
        let (tiles, bad, void) = w.s.audit_counts();
        assert!(tiles >= 1 && bad == 0 && void == 0, "{tiles} {bad} {void}");

        // A card write no range declared: the mirror is off the base.
        let mut w = World::new(1, 64);
        w.s.set_audit(1);
        w.card_write(BASE + 77, &[0xC1, 0xC2]);
        let copies = w.audit_copies();
        w.audit_round(copies);
        assert_eq!(w.s.audit_counts(), (1, 2, 0), "two bytes off, mirror to base");

        // Mirror and base agree and title memory holds something else (a lost upload): a suspect at the
        // first check, an error at the next harvest, the tile still clean.
        let mut w = World::new(1, 64);
        w.s.set_audit(1);
        let m = w.s.dir.mirror_of(BASE).unwrap() as usize;
        w.card.mirror[m + 9] ^= 0x40;
        w.card.twin[9] ^= 0x40;
        assert_eq!(w.card.tables[&(m as u64 / TILE)], 0, "slot 0");
        let copies = w.audit_copies();
        w.audit_round(copies);
        assert_eq!(w.s.audit_counts(), (0, 0, 0), "a suspect only");
        let p = w.harvest();
        w.sync(&p);
        assert_eq!(w.s.audit_counts(), (1, 1, 0), "one byte off, base to title memory");

        // The title stores to the tile between the copies and the check: void.
        let mut w = World::new(1, 64);
        w.s.set_audit(1);
        let copies = w.audit_copies();
        w.os.write(BASE + 5, &[0xEE]);
        w.audit_round(copies);
        assert_eq!(w.s.audit_counts(), (0, 0, 1), "the title's store is no error");

        // The title stores after the tile's last visit and before the check: the tile is dirty in the
        // checking harvest (its visit comes after the check), and that alone makes the audit void.
        let mut w = World::new(1, 64);
        w.s.set_audit(1);
        let copies = w.audit_copies();
        let p = w.harvest();
        w.sync(&p);
        w.s.audit_arrived(copies);
        w.os.write(BASE + 5, &[0xEE]);
        let p = w.harvest();
        w.sync(&p);
        assert_eq!(w.s.audit_counts(), (0, 0, 1), "a store the checking harvest finds is no error");

        // A find over the tile, and a landing on it, between the pick and the check: void.
        let mut w = World::new(1, 64);
        w.s.set_audit(1);
        let copies = w.audit_copies();
        w.card_write(BASE + 300, &[0xC9]);
        let back = w.find();
        let p = w.harvest();
        w.sync(&p);
        w.land(&back);
        w.s.audit_arrived(copies);
        let p = w.harvest();
        w.sync(&p);
        let (tiles, bad, void) = w.s.audit_counts();
        assert_eq!((tiles, bad), (0, 0), "a tile a find looked at is not audited (void {void})");
        assert_eq!(void, 1);

        // Off unless set.
        let mut w = World::new(1, 64);
        assert!(w.audit_copies().is_empty());
    }

    /// The read scope (`memory::scope`): a tile the checking harvest did not look at may be dirty unseen,
    /// so a suspect there is void, not an error; once a harvest looks at it again, it is checked.
    #[test]
    fn the_audit_voids_a_tile_a_scoped_harvest_did_not_look_at() {
        use crate::memory::scope::{Tiles, Want};
        let mut w = World::new(1, 64);
        w.s.set_audit(1);
        let m = w.s.dir.mirror_of(BASE).unwrap() as usize;
        w.card.mirror[m + 9] ^= 0x40;
        w.card.twin[9] ^= 0x40;
        let copies = w.audit_copies();
        w.audit_round(copies);
        assert_eq!(w.s.audit_counts(), (0, 0, 0), "a suspect only");
        // The next harvest wants other memory only: void.
        w.s.set_want(Want::Tiles(Tiles::of(&w.s.dir, vec![(0x7000_0000, 1)])));
        let p = w.harvest();
        w.sync(&p);
        assert_eq!(w.s.audit_counts(), (0, 0, 1), "not looked at: void");
    }

    /// The audit on today's path (the compare on, merge mode off): a card tile's slot of the reference in
    /// place of the base. At rest it is clean; a card write no range declared shows as the mirror off the
    /// slot, as in merge mode.
    #[test]
    fn the_audit_runs_on_todays_path_too() {
        for undeclared in [false, true] {
            let (s, mut os, ring, mut mem) = setup_mode(Mode { scatter: true, compare: true });
            let mut card = FakeCard::new();
            s.dir.add(BASE, TILE, RegionKind::Watched).unwrap();
            s.dir.bind_mark(0, 1);
            os.write(BASE, &[7; 64]);
            s.card_writes(BASE, TILE);
            s.set_audit(1);
            let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
            card.apply(&mem, &p);
            s.landed(1);
            assert!(s.last_sent(BASE).is_some() && !s.merges());
            if undeclared {
                card.mirror[50] = 0xFF;
            }
            let picks = s.audit_pick(2, 8);
            assert_eq!(picks.len(), 1, "a tile that keeps last sent is picked");
            let copies = picks.into_iter().map(|pick| AuditCopy { pick, mirror: card.mirror[..TILE as usize].into(), base: card.twin[..TILE as usize].into() }).collect();
            let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
            card.apply(&mem, &p);
            s.audit_arrived(copies);
            s.harvest(3, &mut os, &ring, &mut mem, || false);
            assert_eq!(s.audit_counts(), (1, u64::from(undeclared), 0), "undeclared {undeclared}");
        }
    }

    /// Review, A1: a title store Y read by a harvest before the landing; Y's merge moves the base; the card
    /// writes again after it. The second find reports (C2, Y), and the first landing's ack (which cannot
    /// apply: the base is Y) must not be laid over that `old`: title memory holds Y, the base's byte, so the
    /// card's later write lands.
    #[test]
    fn a_card_write_after_a_merge_that_moved_the_base_lands() {
        let mut w = World::new(1, 64);
        w.card_write(BASE + 32, &[0xC1]);
        let first = w.find();
        w.os.write(BASE + 32, &[0x55]);
        let p = w.harvest();
        assert_eq!(w.land(&first), 0, "the title stored there: kept");
        w.sync(&p);
        assert_eq!((w.mirror(BASE + 32, 1), w.base(BASE + 32, 1)), (vec![0x55], vec![0x55]));
        // The next piece writes the byte, after the title's store reached the card.
        w.card_write(BASE + 32, &[0xC2]);
        let second = w.find();
        let p = w.harvest();
        w.sync(&p);
        assert_eq!(w.land(&second), 1, "the card's later write lands over the title's earlier store");
        w.settle("write after a moved base");
        assert_eq!(w.title(BASE + 32, 1), [0xC2]);
    }

    /// Review, A2: as `an_ack_leaves_a_base_that_a_merge_moved`, and the card writes again after Y's merge.
    /// Title memory holds what the first landing stored (C1), the found `old` is Y: neither is a title
    /// store since, so the later write lands, and the card ends with it.
    #[test]
    fn a_card_write_after_a_moved_base_lands_over_the_landings_own_store() {
        let mut w = World::new(1, 64);
        let old = w.title(BASE + 32, 1);
        w.card_write(BASE + 32, &[0xC1]);
        let first = w.find();
        w.os.write(BASE + 32, &[0x55]);
        let p = w.harvest();
        w.os.write(BASE + 32, &old);
        assert_eq!(w.land(&first), 1);
        w.sync(&p);
        w.card_write(BASE + 32, &[0xC2]);
        let second = w.find();
        let p = w.harvest();
        w.sync(&p);
        assert_eq!(w.land(&second), 1, "title memory holds the first landing's store: the later write lands");
        w.settle("write after a moved base, over the landing's store");
        assert_eq!((w.title(BASE + 32, 1), w.mirror(BASE + 32, 1)), (vec![0xC2], vec![0xC2]));
    }

    /// Found by the audit (run mg-audit600): the card writes a value, and writes the old value back before
    /// the first write's ack has reached the card. Mirror and base are equal again, title memory holds the
    /// first value. The find copies the equal pair (the block's mark says a copy is still to land), and its
    /// landing, with the ack to come laid over `old`, stores the value the card put back.
    #[test]
    fn a_card_write_that_puts_the_old_value_back_before_the_ack_lands() {
        for ack_sent in [false, true] {
            let mut w = World::new(1, 64);
            let old = w.title(BASE + 77, 2);
            w.card_write(BASE + 77, &[0xAB, 0xCD]);
            let first = w.find();
            let p = w.harvest();
            w.sync(&p);
            // The card puts the old bytes back: mirror equals base again.
            w.card_write(BASE + 77, &old);
            assert_eq!(w.land(&first), 2);
            assert_eq!(w.title(BASE + 77, 2), [0xAB, 0xCD]);
            // The second write's own find: an equal pair, copied because the first copy is still marked.
            let second = w.find();
            let n = second.0.set.as_ref().map(|(set, out)| compare::decode(set, out, |_, _| {}).unwrap().count).unwrap();
            assert_eq!(n, 1, "the equal pair is copied out");
            let p = w.harvest();
            if ack_sent {
                w.sync(&p);
            }
            assert_eq!(w.land(&second), 2, "the value the card put back lands (ack sent {ack_sent})");
            assert_eq!(w.title(BASE + 77, 2), old);
            if !ack_sent {
                w.sync(&p);
            }
            // Copied once: the mark of an equal pair is 0, and the block is at rest again.
            let third = w.find();
            let n = third.0.set.as_ref().map_or(0, |(set, out)| compare::decode(set, out, |_, _| {}).unwrap().count);
            w.land(&third);
            w.settle("old value put back");
            assert_eq!((w.title(BASE + 77, 2), w.mirror(BASE + 77, 2), w.base(BASE + 77, 2)), (old.clone(), old.clone(), old), "ack sent {ack_sent} ({n} found by the third find)");
        }
    }

    /// Review, B: a pair that comes again. The card sets a flag, it lands and is acked, the title clears it,
    /// the card sets it again: the same pair, byte for byte. The ack took the mark back, so it is found.
    #[test]
    fn a_pair_that_comes_again_is_found_again() {
        let mut w = World::new(1, 64);
        let clear = w.title(BASE + 40, 1);
        for round in 0..3 {
            w.card_write(BASE + 40, &[0xF1]);
            let back = w.find();
            let p = w.harvest();
            w.sync(&p);
            assert_eq!(w.land(&back), 1, "round {round}: the flag lands");
            // The ack, then the title's clear.
            let p = w.harvest();
            w.sync(&p);
            w.os.write(BASE + 40, &clear);
            let p = w.harvest();
            w.sync(&p);
            assert_eq!(w.mirror(BASE + 40, 1), clear, "round {round}: the clear reached the card");
        }
        // The same after a fill of the slot (a resend) in place of the landing.
        w.card_write(BASE + 40, &[0xF1]);
        let lost = w.find();
        w.s.resend(BASE, TILE, Src::Other);
        let p = w.harvest();
        w.sync(&p);
        assert_eq!(w.land(&lost), 0, "given up with the resend");
        w.card_write(BASE + 40, &[0xF1]);
        let back = w.find();
        let p = w.harvest();
        w.sync(&p);
        assert_eq!(w.land(&back), 1, "the same pair after a fill is found (the fill cleared the slot's marks)");
        w.settle("a pair again");
    }

    /// Review, C: a harvest whose list is never sent, under a later one that visited the tile too. The
    /// title bytes only the lost list carried go up again.
    #[test]
    fn an_unsent_harvest_under_a_later_visit_sends_its_parts_again() {
        let mut w = World::new(1, 64);
        w.os.write(BASE + 100, &[0xE1]);
        let lost = w.harvest();
        w.os.write(BASE + 9000, &[0xE2]);
        let later = w.harvest();
        w.s.sync_unsent(lost.epoch);
        w.sync(&later);
        w.settle("unsent under a later visit");
        assert_eq!((w.mirror(BASE + 100, 1), w.mirror(BASE + 9000, 1)), (vec![0xE1], vec![0xE2]));
    }

    #[test]
    fn two_acks_of_one_dword_become_one_record() {
        let (mut a, mut b) = (Ack::default(), Ack::default());
        a.push(3, 4, &[1, 2, 3], &[9, 9, 9]);
        a.push(3, 100, &[7], &[8]);
        b.push(3, 5, &[0x22, 0x33, 0x44], &[2, 3, 0x66]);
        b.push(3, 200, &[5, 5, 5, 5], &[6, 6, 6, 6]);
        assert_eq!((a.parts, b.parts), (1, 1));
        let mut out = Vec::new();
        unsent_records(&[a, b], &mut out);
        let first = 3 << 14;
        assert_eq!(
            out,
            [
                // Byte 4: the first ack's; bytes 5, 6: the first's old, the second's new; byte 7: the second's.
                AckRecord { key: (first + 1) | 15 << 28, new: 0x4433_2201, old: 0x6609_0909 },
                AckRecord { key: (first + 25) | 1 << 28, new: 7, old: 8 },
                AckRecord { key: (first + 50) | 15 << 28, new: 0x0505_0505, old: 0x0606_0606 },
            ]
        );
        // An ack some list carries already is not sent again.
        let mut c = Ack::default();
        c.push(0, 0, &[1], &[2]);
        c.epoch = Some(5);
        let mut out = Vec::new();
        unsent_records(&[c], &mut out);
        assert!(out.is_empty());
        assert_eq!(ack_apply(0x0403_0201, 0b0110, 0xAABB_CCDD, 0xFF03_02FF), 0x04BB_CC01);
        assert_eq!(ack_apply(0x0403_0201, 0b0110, 0xAABB_CCDD, 0xFF03_77FF), 0x04BB_0201, "a byte the base moved on is left");
        assert_eq!(merge_apply(0x1122_3344, 0xAAAA_AAAA, 0x1122_0044), (0xAAAA_33AA, 0x1122_3344));
    }

    /// Random rounds, one thread, every order the line allows: card writes, title stores (some over the
    /// card's bytes, some of old values), harvests whose lists reach the card late, landings late. The
    /// card owns bytes 0..16 of every 64, the title 16..32, both write 32..48. At the end title memory,
    /// the mirror and the base agree everywhere; a card-owned byte holds the card's last value and a
    /// title-owned byte the title's.
    #[test]
    fn random_rounds_end_exact() {
        let rounds: u64 = std::env::var("VICTORY_MERGE_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(40);
        for round in 0..rounds {
            random_round(0x5EED_0000_0000_0001 ^ round.wrapping_mul(0x9E37_79B9_7F4A_7C15), round % 4 == 3);
        }
    }

    fn random_round(seed: u64, short_of_slots: bool) {
        let mut seed = seed | 1;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n.max(1)
        };
        let tiles = 3u64;
        let mut w = World::new(tiles, if short_of_slots { 2 } else { 64 });
        // The card's and the title's last values of the bytes they own.
        let mut card_owned: HashMap<u64, u8> = HashMap::new();
        let mut title_owned: HashMap<u64, u8> = HashMap::new();
        // Lists on their way to the card, in send order; finds on their way to the landing.
        enum Work {
            Sync(Plan),
            Piece(Vec<(u64, Vec<u8>)>),
        }
        let mut queue: std::collections::VecDeque<Work> = Default::default();
        let mut finds: std::collections::VecDeque<(Back, u64)> = Default::default();
        let place = |next: &mut dyn FnMut(u64) -> u64, class: u64| BASE + next(tiles * TILE / 64) * 64 + class * 16 + next(16);
        for step in 0..400 {
            match next(10) {
                // The title stores: its own bytes, or contested ones (sometimes the value it read).
                0..=2 => {
                    for _ in 0..1 + next(4) {
                        let contested = next(3) == 0;
                        let at = place(&mut next, if contested { 2 } else { 1 });
                        let v = if contested && next(3) == 0 { w.title(at, 1)[0] } else { next(256) as u8 };
                        w.os.write(at, &[v]);
                        if !contested {
                            title_owned.insert(at, v);
                        }
                    }
                }
                // A piece is sent: card writes to its own bytes and to contested ones, behind the queue.
                3..=4 => {
                    let mut writes = Vec::new();
                    for _ in 0..1 + next(5) {
                        let contested = next(3) == 0;
                        let at = place(&mut next, if contested { 2 } else { 0 });
                        let v = next(256) as u8;
                        if !contested {
                            card_owned.insert(at, v);
                        }
                        writes.push((at, vec![v]));
                    }
                    queue.push_back(Work::Piece(writes));
                }
                // A harvest: its find runs once everything sent before it has run (so the queue is run
                // out first, as the one host queue does), then its plan is sent.
                5..=6 => {
                    while let Some(work) = queue.pop_front() {
                        match work {
                            Work::Sync(p) => w.sync(&p),
                            Work::Piece(writes) => writes.iter().for_each(|(at, b)| w.card_write(*at, b)),
                        }
                    }
                    finds.push_back(w.find());
                    let p = w.harvest();
                    queue.push_back(Work::Sync(p));
                }
                // The card runs the next list.
                7 => match queue.pop_front() {
                    Some(Work::Sync(p)) => w.sync(&p),
                    Some(Work::Piece(writes)) => writes.iter().for_each(|(at, b)| w.card_write(*at, b)),
                    None => {}
                },
                // The oldest find lands (its harvest's list need not have run: landings wait for the
                // batch that took the harvest only on the real line; any order the spine allows).
                _ => {
                    if let Some(back) = finds.pop_front() {
                        w.land(&back);
                        w.s.landed(back.1);
                    }
                }
            }
            let _ = step;
        }
        while let Some(work) = queue.pop_front() {
            match work {
                Work::Sync(p) => w.sync(&p),
                Work::Piece(writes) => writes.iter().for_each(|(at, b)| w.card_write(*at, b)),
            }
        }
        while let Some(back) = finds.pop_front() {
            w.land(&back);
        }
        w.settle("random round");
        for (&at, &v) in &card_owned {
            assert_eq!(w.title(at, 1)[0], v, "card-owned byte {at:#x} (seed {seed:#x})");
        }
        for (&at, &v) in &title_owned {
            assert_eq!(w.title(at, 1)[0], v, "title-owned byte {at:#x} (seed {seed:#x})");
        }
    }
}
