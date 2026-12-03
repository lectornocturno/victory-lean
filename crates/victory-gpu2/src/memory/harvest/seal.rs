//! Card tile labels (session 2.8d, "shrink readback"): which card tiles are
//! read back (and compared) at all. Platform-free; tested natively.
//!
//! A card tile ([`CardTile`]) is one of:
//! - **New**: not decided yet; read back (or compared) like a shared one.
//! - **Sealed** (card-only): the title's CPU has not touched it since the
//!   card began to write it. Its title memory is made **no-access**; the
//!   mirror is the truth. It is not read back and not compared, a landing
//!   stores nothing there, and a harvest never reads it (a bind or a forced
//!   range that names it is left alone: the mirror already holds
//!   everything). The title's first touch faults and **fetches** the tile
//!   (the mirror tile copied to title memory: a wait on the card, once a
//!   tile, counted), and the tile is shared from then on.
//! - **Shared**: read back (or compared) after every batch that writes it,
//!   as before. Sticky.
//! - **Listed**: on a fixed readback entry (value pages, the shader-result
//!   buffers named at creation): never sealed.
//!
//! **Why a fetch is exact.** A tile is sealed only when no title store of it
//! is unharvested (a view page guarded and clean; a private tile's write
//! watch shows nothing once it is no-access), and from then on any title
//! access faults first. So its title memory equals "last sent". The mirror
//! holds every card result and every harvest's sync up to the newest one
//! sent before the fetch's copy (`v`). Bytes a later harvest sent (undo
//! entries above `v`: title stores harvested before the seal and not yet on
//! the card) are left alone; every other byte of title memory and "last
//! sent" takes the mirror's. That is what landing everything would store.
//! A later title store of the old value differs from "last sent" and goes
//! up (the same-value rewrite).
//!
//! **Landings after a fetch.** A readback whose harvest was sent before the
//! fetch's copy (`after < fetched`) holds an older snapshot of the tile: the
//! fetch brought its results already, and storing it could undo newer card
//! results. Such landings skip the tile.
//!
//! shortcut: a title store in the microseconds between a fetch opening a
//! tile and its own store is overwritten, and a kernel read of a sealed
//! buffer (a syscall such as `WriteFile` from it, not wrapped) fails instead
//! of faulting (ledger: labels).
//!
//! Aliases: a view page shown at two or more **mirror tiles** stays shared
//! (card results must travel through title memory to the other mirror
//! tiles). One shown at other addresses that are no mirror tile is sealed
//! at all of them; whatever finds it through such an address (the fault
//! handler, `sealed_in`, a bind's force) is led to its card tile.

use super::*;

/// A card tile's label (see the module notes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Label {
    #[default]
    New,
    Sealed,
    Shared,
    Listed,
}

/// Harvests before a tile that could not be sealed is asked again.
const RETRY: u32 = 32;

/// Sealed card tiles now (the memory line).
pub(crate) static SEALED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What sealing a private (write-watched) tile found ([`Os::seal_private`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrivateSeal {
    /// No-access now, and write watching shows no unharvested store.
    Sealed,
    /// A store not harvested yet: left read-write.
    Dirty,
    /// Not committed read-write private memory, or a call failed: left as it was.
    Failed,
}

/// What the write-fault handler does about sealed tiles ([`Spine::on_fault`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnFault {
    /// Not a sealed tile's fault (or this thread holds a spine lock): the
    /// guard path follows.
    NotSealed,
    /// A sealed tile was fetched: the access goes again.
    Fetched,
    /// The fetch failed: the fault goes on to whoever handles it.
    Pass,
    /// A sealed tile met by an access of ours: refused (counted).
    RefusedOurs,
    /// Opened since this thread faulted: the access goes again.
    Again,
}

/// What a fetch did ([`Spine::fetch_apply`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Fetched {
    /// The tile was sealed (and is shared now).
    pub done: bool,
    /// Bytes stored into title memory.
    pub stored: u64,
}

impl Spine {
    /// The readback step's labels (harvest worker): the parts of `ranges`
    /// to read back (or compare). Parts on sealed tiles are left out
    /// (counted); new card tiles are sealed where they can be (`listed`:
    /// whether a title tile is on a fixed readback entry).
    pub(crate) fn label(&self, ranges: &[(u64, u64)], os: &mut impl Os, listed: &dyn Fn(u64) -> bool) -> Vec<(u64, u64)> {
        let seq = self.seq.load(std::sync::atomic::Ordering::Relaxed) as u32;
        let mut keep = Vec::with_capacity(ranges.len());
        // With the small fixes (`VICTORY_CARD_LOCK`, on by default) the
        // card lock over up to 64 tiles, let go after any seal attempt:
        // landings and faults wait for one seal at most, and the walk takes
        // the lock some 64 times fewer. Without them a tile at a time, as
        // before 2.8g. (2.8h: the paired presents came with 2.8g's timed lock
        // path, not with this hold; run R2 holds over 64 with no pairing.)
        // (2.8i) A cursor over the shards: it lets go when the walk leaves a
        // shard, after a seal attempt and after `hold` tiles, and lives
        // across ranges; at one shard its takes are the ones before S.
        let hold: u32 = if self.small_fixes() { 64 } else { 1 };
        let mut held = self.card.cursor(At::Seal);
        for &(a, len) in ranges {
            let end = a.saturating_add(len);
            // (The review's count of tiles visited: one add a range.)
            crate::budget::add(crate::budget::Counter::RvLabelTiles, end.div_ceil(TILE).saturating_sub(a / TILE));
            let mut at = a;
            let mut from: Option<u64> = None;
            while at < end {
                let tile = at / TILE * TILE;
                let to = (tile + TILE).min(end);
                let sealed = {
                    let (c, n) = held.visit(tile);
                    let (sealed, tried) = match c.get_mut(&tile) {
                        Some(ct) => match ct.label {
                            Label::Sealed => (true, false),
                            Label::Shared | Label::Listed => (false, false),
                            Label::New => self.try_seal(tile, ct, os, listed, seq),
                        },
                        None => (false, false),
                    };
                    if tried || n >= hold {
                        held.release();
                    }
                    sealed
                };
                if sealed {
                    instr::add(instr::N::SealedSkipBytes, to - at);
                    if let Some(f) = from.take() {
                        keep.push((f, at - f));
                    }
                } else if from.is_none() {
                    from = Some(at);
                }
                at = to;
            }
            if let Some(f) = from {
                keep.push((f, end - f));
            }
        }
        drop(held);
        keep
    }

    /// Seals new card tile `tile` if it can be (card lock held; takes the
    /// physical lock after it, the landing's order). Whether it is sealed,
    /// and whether it was tried (past the retry gate).
    fn try_seal(&self, tile: u64, ct: &mut CardTile, os: &mut impl Os, listed: &dyn Fn(u64) -> bool, seq: u32) -> (bool, bool) {
        let started = std::time::Instant::now();
        let sealed = self.try_seal_at(tile, ct, os, listed, seq);
        let tried = ct.tried == seq.max(1);
        if tried {
            crate::budget::add_since(crate::budget::Counter::RvSealTryNs, started);
        }
        (sealed, tried)
    }

    fn try_seal_at(&self, tile: u64, ct: &mut CardTile, os: &mut impl Os, listed: &dyn Fn(u64) -> bool, seq: u32) -> bool {
        use instr::{N, add};
        // A tile that could not be sealed is asked again a frame or so
        // later, not at every harvest (2.8d run m1-seal1: 80k tries a second,
        // nearly all aliases).
        // (The label back-off, on unless `VICTORY_LABEL_BACKOFF=0`: a tile whose last tries failed because its page is
        // shown at another mirror tile, a fact of the mapping that rarely changes, waits twice as long
        // after each, up to 32 times RETRY (~30 frames). Sealing only saves work: a later seal is exact.)
        let wait = if super::levers::label_backoff() { RETRY << ct.alias_fails.min(5) } else { RETRY };
        if ct.tried != 0 && seq.wrapping_sub(ct.tried) < wait {
            return false;
        }
        ct.tried = seq.max(1);
        add(N::SealTries, 1);
        let alias_fails = std::mem::take(&mut ct.alias_fails);
        if listed(tile) {
            ct.label = Label::Listed;
            add(N::SealListed, 1);
            return false;
        }
        // No harvest's bytes of the tile still to land: a put-back or an
        // abandoned harvest could otherwise ask to send them again, which a
        // sealed tile never does (with the RECENT rule below these are long
        // gone for any tile the title left alone).
        let landed_after = self.landed_after.load(std::sync::atomic::Ordering::Acquire);
        ct.undo.retain(|u| u.epoch > landed_after);
        // Merge mode (`merge`): the rule is "page clean and the base equals title memory". The base equals
        // title memory once nothing of the tile is on its way: no ack the base has not been told (a
        // landing's store), and no visit whose batch has not landed (its upload, its first fill). The clean
        // page is checked below, as for any tile.
        let unsettled = if ct.base {
            ct.acks.retain(|a| a.epoch.is_none_or(|e| e > landed_after));
            !ct.acks.is_empty() || ct.visited > landed_after
        } else {
            ct.sent.is_none() || !ct.undo.is_empty()
        };
        if unsettled {
            add(N::SealNoSent, 1);
            return false;
        }
        if self.dir.mirror_of(tile).is_some_and(|m| self.dir.is_tracked(m / TILE)) {
            add(N::SealTracked, 1);
            return false;
        }
        if ct.both.dirty.iter().any(|&d| within(d, seq, RECENT)) {
            add(N::SealRecent, 1);
            return false;
        }
        // Counted before the tile is protected (the fault handler looks at
        // this first), taken back if it is not sealed. Its sealed bit too
        // (2.8h: set before the protection, as the count).
        SEALED.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let bit = self.dir.mirror_of(tile).map(|m| m / TILE);
        if let Some(m) = bit {
            self.dir.set_sealed(m, true);
        }
        let undo = || {
            if let Some(m) = bit {
                self.dir.set_sealed(m, false);
            }
            SEALED.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            false
        };
        let mut p = self.physical_at(At::Seal);
        if let Some(page) = p.page_at(tile as usize) {
            match p.seal(page, tile as usize, os, |a| self.watched(a as u64)) {
                Ok(n) => {
                    // (Under the physical lock: P's step-4 check reads it.)
                    self.seals_created.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    add(N::SealedAliased, u64::from(n > 1))
                }
                Err(super::super::physical::NoSeal::Alias) => {
                    add(N::SealAlias, 1);
                    ct.alias_fails = alias_fails.saturating_add(1);
                    return undo();
                }
                Err(super::super::physical::NoSeal::Busy) => {
                    add(N::SealViewBusy, 1);
                    return undo();
                }
                Err(super::super::physical::NoSeal::Failed) => {
                    add(N::SealFailed, 1);
                    return undo();
                }
            }
        } else {
            drop(p);
            match os.seal_private(tile as usize, TILE as usize) {
                PrivateSeal::Sealed => {}
                PrivateSeal::Dirty => {
                    add(N::SealDirty, 1);
                    return undo();
                }
                PrivateSeal::Failed => {
                    add(N::SealFailed, 1);
                    return undo();
                }
            }
        }
        ct.label = Label::Sealed;
        ct.moved += 1;
        ct.sealed_bit = bit;
        add(N::Sealed, 1);
        true
    }

    /// Whether title tile `tile`'s sealed bit is set (2.8h; no lock). A set
    /// bit may be stale (confirm under the card lock); a tile whose label is
    /// sealed always has it set at its mirror place.
    fn sealed_bit(&self, tile: u64) -> bool {
        self.dir.mirror_of(tile).is_some_and(|m| self.dir.is_sealed(m / TILE))
    }

    /// Tiles of `[at, at + len)` whose sealed bit is set (2.8i; no lock):
    /// what a caller that holds a spine lock, and so takes none, counts as
    /// refused. A set bit may be stale.
    pub(crate) fn sealed_bits_in(&self, at: u64, len: u64) -> u64 {
        if len == 0 || SEALED.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return 0;
        }
        (at / TILE..at.saturating_add(len).div_ceil(TILE)).filter(|&t| self.sealed_bit(t * TILE)).count() as u64
    }

    /// The sealed card tile a title fault at `at` belongs to
    /// ([`sealed_tile_for`](Self::sealed_tile_for)), for the fault handler.
    /// With the small fixes on (2.8h) the card lock is taken only to confirm
    /// a set sealed bit: a plain guard fault takes no card lock. The bit is
    /// set before a tile is protected and cleared only after its label
    /// leaves sealed, both under the card lock, so a fault on a sealed tile
    /// always finds it set.
    pub(crate) fn fault_sealed_tile(&self, at: u64) -> Option<u64> {
        if SEALED.load(std::sync::atomic::Ordering::Acquire) == 0 {
            return None;
        }
        if !self.small_fixes() {
            return self.sealed_tile_for(at);
        }
        let tile = at / TILE * TILE;
        if self.sealed_bit(tile) && self.sealed_at(tile).is_some() {
            return Some(tile);
        }
        let t = self.physical_at(At::Fetch).sealed_tile_at(at as usize)? as u64;
        (self.sealed_bit(t) && self.sealed_at(t).is_some()).then_some(t)
    }

    /// What the write-fault handler does about sealed tiles (2.8h: the
    /// decision out of `win.rs`, platform-free, so the stress test runs it).
    /// `ours`: the faulting access is a read or store of ours (refused, not
    /// fetched); `fetch` fetches a tile (whether it is not sealed any more);
    /// `accessible`: whether the access would go through now.
    pub(crate) fn on_fault(&self, at: u64, ours: bool, fetch: impl FnOnce(u64) -> bool, accessible: impl FnOnce() -> bool) -> OnFault {
        // (A thread of ours holding the card or the physical lock cannot
        // ask: it falls through to what it did before.)
        if self.held_by_this_thread() {
            return OnFault::NotSealed;
        }
        if let Some(tile) = self.fault_sealed_tile(at) {
            if ours {
                instr::add(instr::N::SealedOurs, 1);
                return OnFault::RefusedOurs;
            }
            return if fetch(tile) { OnFault::Fetched } else { OnFault::Pass };
        }
        // Sealed and opened again while this thread faulted (a seal that
        // found a store, a fetch by another thread): go again.
        if !ours && accessible() {
            return OnFault::Again;
        }
        OnFault::NotSealed
    }

    /// Whether title address `at` is on a sealed card tile, and the tile's
    /// mirror offset (the fault handler, a fetch).
    pub(crate) fn sealed_at(&self, at: u64) -> Option<u64> {
        let tile = at / TILE * TILE;
        let c = self.card.lock(tile, At::Fetch);
        let sealed = c.get(&tile).is_some_and(|ct| ct.label == Label::Sealed);
        // (2.8h: a sealed tile's bit is set wherever its address is mirrored;
        // looked at under the lock, which every change of either holds.)
        debug_assert!(!sealed || self.dir.mirror_of(tile).is_none_or(|m| self.dir.is_sealed(m / TILE)), "sealed tile {tile:#x} without its sealed bit");
        drop(c);
        if !sealed {
            return None;
        }
        self.dir.mirror_of(tile)
    }

    /// A sealed tile's mirror offset and its slot of the compare's
    /// reference (if it has a live one): what a fetch copies. None: not
    /// sealed (any more), or not mirrored.
    pub(crate) fn sealed_place(&self, tile: u64) -> Option<(u64, Option<u32>)> {
        let c = self.card.lock(tile, At::Fetch);
        let ct = c.get(&tile).filter(|ct| ct.label == Label::Sealed)?;
        let slot = if self.compares() { ct.place.live() } else { None };
        drop(c);
        Some((self.dir.mirror_of(tile)?, slot))
    }

    /// The sealed card tile a fault at `at` belongs to: the tile at `at`,
    /// or the card tile of a sealed view page `at` also shows.
    pub(crate) fn sealed_tile_for(&self, at: u64) -> Option<u64> {
        if self.sealed_at(at).is_some() {
            return Some(at / TILE * TILE);
        }
        let t = self.physical_at(At::Fetch).sealed_tile_at(at as usize)? as u64;
        self.sealed_at(t).map(|_| t)
    }

    /// Sealed tiles of `[at, at + len)` (title tile addresses).
    pub(crate) fn sealed_in(&self, at: u64, len: u64) -> Vec<u64> {
        if len == 0 || SEALED.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return Vec::new();
        }
        let tiles: Vec<u64> = (at / TILE..at.saturating_add(len).div_ceil(TILE)).map(|t| t * TILE).collect();
        // (2.8h, small fixes: the card lock only to confirm set sealed bits.)
        let look: Vec<u64> = if self.small_fixes() { tiles.iter().copied().filter(|&t| self.sealed_bit(t)).collect() } else { tiles.clone() };
        let mut out: Vec<u64> = Vec::new();
        if !look.is_empty() {
            // (A walk over their shards; at one shard, one take.)
            let mut c = self.card.cursor(At::Fetch);
            out = look.into_iter().filter(|&t| c.tile(t).get(&t).is_some_and(|ct| ct.label == Label::Sealed)).collect();
            drop(c);
        }
        // An address that only shows a page sealed for another tile (no
        // mirror tile of its own, or not one yet): that card tile (2.8d
        // review: binds, tracks, kernel writes and our reads through it).
        let p = self.physical_at(At::Fetch);
        for &t in &tiles {
            if let Some(a) = p.sealed_tile_at(t as usize).map(|a| a as u64)
                && a != t
                && !out.contains(&a)
            {
                out.push(a);
            }
        }
        out
    }

    /// Card tiles of sealed pages that forced tiles (a bind, a track, a
    /// remap) show at another address: the harvest fetches them before it
    /// reads those tiles (2.8d review: a page sealed for tile A and bound at
    /// B would else go up to B's mirror tile from no-access memory).
    pub(crate) fn sealed_behind_forced(&self) -> Vec<u64> {
        if SEALED.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return Vec::new();
        }
        let forced: Vec<u64> = self.forced.lock().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
        let p = self.physical_at(At::Fetch);
        let mut out: Vec<u64> = forced
            .iter()
            .filter_map(|&t| p.sealed_tile_at(t as usize).map(|a| a as u64).filter(|&a| a != t))
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }


    /// A fetch's second half: `bytes` is the mirror tile of sealed title
    /// tile `tile` as the card held it after every harvest up to `v` (the
    /// newest sent before the fetch's copy). Every byte of title memory and
    /// "last sent" takes it except bytes a harvest above `v` sent; the tile
    /// is opened (a view page guarded and clean again, private memory
    /// read-write) and shared from now on. `store` writes title memory (it
    /// is open when called). Nothing happens if the tile is not sealed any
    /// more.
    pub(crate) fn fetch_apply(&self, tile: u64, bytes: &[u8], v: u64, os: &mut impl Os, store: impl FnMut(u64, &[u8])) -> Fetched {
        self.fetch_keeping(tile, bytes, v, None, os, store)
    }

    /// [`fetch_apply`](Self::fetch_apply), leaving title memory in `keep`
    /// (byte offsets `[from, to)` in the tile's page: what a DMA that does not
    /// fault wrote while the tile was sealed, through whichever address) as
    /// it is. "Last sent" takes the card's bytes there too (what the mirror
    /// holds), so the forced diff that follows sends exactly the bytes where
    /// the DMA's differ from the card's.
    pub(crate) fn fetch_keeping(
        &self,
        tile: u64,
        bytes: &[u8],
        v: u64,
        keep: Option<(usize, usize)>,
        os: &mut impl Os,
        mut store: impl FnMut(u64, &[u8]),
    ) -> Fetched {
        assert_eq!(bytes.len() as u64, TILE);
        let mut c = self.card.lock(tile, At::Fetch);
        let Some(ct) = c.get_mut(&tile) else { return Fetched::default() };
        if ct.label != Label::Sealed {
            return Fetched::default();
        }
        let mut p = self.physical_at(At::Fetch);
        let page = p.page_at(tile as usize);
        let open = match page {
            Some(page) => p.unseal_open(page, os).is_some(),
            None => os.unseal_private(tile as usize, TILE as usize),
        };
        if !open {
            instr::add(instr::N::FetchFailed, 1);
            return Fetched::default();
        }
        // Bytes a harvest above `v` sent (not on the card yet when it was
        // copied): title memory and "last sent" hold the title's store there.
        let mut later = vec![false; TILE as usize];
        for u in ct.undo.iter().filter(|u| u.epoch > v) {
            for (f, old) in u.runs() {
                later[f..f + old.len()].fill(true);
            }
        }
        // Merge mode (`merge`): a base tile keeps no "last sent". It was sealed with nothing of it on its
        // way, so no harvest above `v` sent a byte of it: every byte of title memory takes the card's, and
        // the fetch's own list copied the same bytes into its base (`Card::fetch_tile`). Kept bytes (a
        // DMA's) then differ from the base where they differ from the card's, and the forced upload below
        // merges exactly those.
        let mut sent = if ct.base {
            ct.acks.clear();
            None
        } else {
            Some(ct.sent.get_or_insert_with(|| vec![0; TILE as usize].into_boxed_slice()))
        };
        // Kept bytes are the title's: not stored. "Last sent" takes the
        // card's bytes there (the mirror's), unless a later harvest sent
        // them, so the forced diff below sends the DMA's where they differ.
        if let Some((f, t)) = keep {
            let (f, t) = (f.min(TILE as usize), t.min(TILE as usize));
            for i in f..t {
                if !later[i] {
                    if let Some(sent) = sent.as_mut() {
                        sent[i] = bytes[i];
                    }
                    later[i] = true;
                }
            }
        }
        let mut out = Fetched { done: true, stored: 0 };
        let mut i = 0;
        while i < TILE as usize {
            if later[i] {
                i += 1;
                continue;
            }
            let j = (i..TILE as usize).find(|&k| later[k]).unwrap_or(TILE as usize);
            store(tile + i as u64, &bytes[i..j]);
            if let Some(sent) = sent.as_mut() {
                sent[i..j].copy_from_slice(&bytes[i..j]);
            }
            out.stored += (j - i) as u64;
            i = j;
        }
        if let Some(page) = page {
            // Left open and dirty (not guarded clean): a title store made
            // while the page was open for this store is harvested (2.8d
            // review; one store before ours in that window is still lost).
            p.fetched(page);
        }
        ct.label = Label::Shared;
        ct.moved += 1;
        ct.fetched = v;
        if let Some(m) = ct.sealed_bit.take() {
            self.dir.set_sealed(m, false);
        }
        SEALED.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        drop(p);
        drop(c);
        if keep.is_some() {
            instr::add(instr::N::SealedOverwritten, 1);
            self.force(tile, TILE, Src::Written);
        }
        out
    }

    /// The tile's memory is gone or shows other pages (a free, a remap):
    /// a sealed tile's label goes with its "last sent" (nothing to fetch:
    /// the caller fetched first where the bytes still matter).
    pub(crate) fn unseal_gone(dir: &Directory, ct: &mut CardTile) {
        if ct.label == Label::Sealed {
            SEALED.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(m) = ct.sealed_bit.take() {
            dir.set_sealed(m, false);
        }
        ct.label = Label::New;
        ct.fetched = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{FakeCard, FakeOs, Mode, all_modes, nothing, setup_mode};
    use super::*;

    const T: u64 = 0x100_0000;

    /// The fetch as `memory::fetch` makes it, with the fake platform: the
    /// mirror tile's bytes at `v`; the stores land in title memory as the
    /// title's code would see them (write watching notes them).
    fn fetch(s: &Spine, card: &FakeCard, os: &mut FakeOs, v: u64) -> Fetched {
        let m = s.sealed_at(T).expect("sealed") as usize;
        let bytes = card.mirror[m..m + TILE as usize].to_vec();
        let mut stores: Vec<(u64, Vec<u8>)> = Vec::new();
        let f = s.fetch_apply(T, &bytes, v, os, |a, b| stores.push((a, b.to_vec())));
        for (a, b) in stores {
            os.write(a, &b);
        }
        f
    }

    fn sealed_card_tile(mode: Mode) -> (Spine, FakeOs, Mutex<Ring>, Vec<u8>, FakeCard) {
        let (s, mut os, ring, mut mem) = setup_mode(mode);
        let mut card = FakeCard::new();
        s.dir.add(T, TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 1);
        s.card_writes(T, TILE);
        let p = s.harvest(1, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        // Batches sent after harvest 1 landed: its undo entries go.
        s.landed(1);
        (s, os, ring, mem, card)
    }

    /// 2.8h A1: a title fault looks at the sealed bit first with the small
    /// fixes on: a plain fault takes no card lock; a fault on a sealed tile
    /// finds it (bit set before the protection) and fetches it; a fetch
    /// clears the bit. By default the handler's takes are as before.
    #[test]
    fn a_title_fault_takes_the_card_lock_only_for_a_set_sealed_bit() {
        use super::super::super::held::{At, trace_begin, trace_end};
        for small in [false, true] {
            let (s, mut os, _ring, _mem, card) = sealed_card_tile(Mode { scatter: true, compare: false });
            s.set_card_lock(if small { card_lock::SMALL } else { 0 });
            let m = s.dir.mirror_of(T).unwrap() / TILE;
            assert!(!s.dir.is_sealed(m));
            assert!(s.label(&[(T, TILE)], &mut os, &|_| false).is_empty());
            assert!(s.sealed_at(T).is_some() && s.dir.is_sealed(m), "the bit goes with the seal");
            // A plain fault (no sealed tile there; SEALED is not 0: ours is).
            trace_begin();
            let r = s.on_fault(T + 4 * TILE, false, |_| panic!("not sealed"), || false);
            let takes = trace_end().iter().filter(|x| x.0 == At::Card && x.2).count();
            assert_eq!(r, OnFault::NotSealed);
            assert_eq!(takes, if small { 0 } else { 1 }, "small fixes {small}");
            // Opened by another thread meanwhile: go again.
            assert_eq!(s.on_fault(T + 4 * TILE, false, |_| panic!("not sealed"), || true), OnFault::Again);
            // An access of ours to the sealed tile is refused; a title one fetches it.
            assert_eq!(s.on_fault(T + 8, true, |_| panic!("ours"), || false), OnFault::RefusedOurs);
            let mut asked = None;
            assert_eq!(s.on_fault(T + 8, false, |t| {
                asked = Some(t);
                true
            }, || false), OnFault::Fetched);
            assert_eq!(asked, Some(T));
            // A thread holding a spine lock falls through (no fetch, no lock).
            s.with_card_and_physical_held(|| assert_eq!(s.on_fault(T + 8, false, |_| panic!("held"), || true), OnFault::NotSealed));
            assert!(fetch(&s, &card, &mut os, 1).done);
            assert!(!s.dir.is_sealed(m) && s.sealed_at(T).is_none(), "a fetch clears the bit");
            assert_eq!(s.fault_sealed_tile(T), None);
            // Another sealed tile, freed: the bit goes with the label.
            let (s, mut os, _ring, _mem, _card) = sealed_card_tile(Mode { scatter: true, compare: false });
            s.set_card_lock(if small { card_lock::SMALL } else { 0 });
            assert!(s.label(&[(T, TILE)], &mut os, &|_| false).is_empty() && s.dir.is_sealed(m));
            s.forget_sent(T, TILE, Src::Freed);
            assert!(!s.dir.is_sealed(m) && s.sealed_at(T).is_none());
        }
    }

    #[test]
    fn a_card_only_tile_is_sealed_skipped_and_fetched_exactly() {
        all_modes(a_card_only_tile_is_sealed_skipped_and_fetched_exactly_in);
    }

    fn a_card_only_tile_is_sealed_skipped_and_fetched_exactly_in(mode: Mode) {
        let (s, mut os, ring, mut mem, mut card) = sealed_card_tile(mode);
        // Batch 1 bumps a counter on the card; harvest 2's readback step seals the tile.
        card.mirror[0..4].copy_from_slice(&[5, 0, 0, 0]);
        let keep = s.label(&[(T, TILE)], &mut os, &|_| false);
        assert!(keep.is_empty(), "nothing read back or compared, {mode:?}");
        assert!(os.noaccess.contains(&T) && s.sealed_at(T).is_some());
        // A readback taken before (an older snapshot) lands nothing there
        // (`os.write` would panic on the sealed tile).
        assert_eq!(s.land(T, &card.mirror[..TILE as usize], 1, |a, b| os.write(a, b)), 0);
        // A bind's force names it: the harvest leaves it (a read would panic).
        s.force(T, TILE, Src::Force);
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert!(nothing(&p), "{mode:?}");
        // Batch 2 writes more; then the title touches it: fetched behind harvest 2.
        card.mirror[8..12].copy_from_slice(&[9; 4]);
        let f = fetch(&s, &card, &mut os, 2);
        assert!(f.done && f.stored == TILE);
        assert!(!os.noaccess.contains(&T) && s.sealed_at(T).is_none());
        assert_eq!(os.mem[&T][0..4], [5, 0, 0, 0]);
        assert_eq!(os.mem[&T][8..12], [9; 4]);
        // A landing of a readback of harvest 2 or older brings an older snapshot: left alone.
        let mut old = card.mirror[..TILE as usize].to_vec();
        old[8..12].copy_from_slice(&[0; 4]);
        assert_eq!(s.land(T, &old, 1, |a, b| os.write(a, b)), 0);
        assert_eq!(os.mem[&T][8..12], [9; 4]);
        // The fetch's own stores send nothing ("last sent" holds them).
        let p = s.harvest(3, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        assert_eq!(card.mirror[0..4], [5, 0, 0, 0]);
        // The same-value rewrite: the title resets the counter to what it held before the card.
        os.write(T, &[0; 4]);
        let p = s.harvest(4, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        assert_eq!(card.mirror[0..4], [0; 4], "the title's reset reaches the mirror, {mode:?}");
        // Shared from now on: read back again.
        assert_eq!(s.label(&[(T, TILE)], &mut os, &|_| false), vec![(T, TILE)]);
    }

    /// The label back-off (`VICTORY_LABEL_BACKOFF`): a card tile whose page is shown at another bound
    /// tile fails every seal try on the alias; with the back-off its tries come at most every 1,024
    /// harvests after a few failures (32, 64, ... 1,024), without it every 32; never sealed either way.
    #[test]
    fn an_aliased_tile_is_tried_less_and_less_often_with_the_back_off() {
        use super::super::tests::setup;
        for backoff in [false, true] {
            super::super::levers::TEST_LABEL.with(|c| c.set(Some(backoff)));
            let (s, mut os, ring, mut mem) = setup();
            let base = 0x200_0000u64;
            s.dir.add(base, 2 * TILE, RegionKind::Pool).unwrap();
            s.dir.bind_mark(0, 2);
            {
                let mut p = s.physical();
                p.view(base as usize, TILE as usize, 5, 0);
                p.view((base + TILE) as usize, TILE as usize, 5, 0);
            }
            s.card_writes(base, TILE);
            s.harvest(1, &mut os, &ring, &mut mem, || false);
            s.landed(1);
            // Past the "recent" window of the first harvest's whole send.
            s.seq.fetch_add(400, std::sync::atomic::Ordering::Relaxed);
            let tried = |s: &Spine| s.card.lock(base, At::Test).get(&base).map(|ct| ct.tried).unwrap();
            let mut tries: Vec<u32> = Vec::new();
            for _ in 0..3000 {
                s.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let before = tried(&s);
                assert_eq!(s.label(&[(base, TILE)], &mut os, &|_| false), vec![(base, TILE)], "never sealed: read back");
                let after = tried(&s);
                if after != before {
                    tries.push(after);
                }
            }
            let gaps: Vec<u32> = tries.windows(2).map(|w| w[1] - w[0]).collect();
            if backoff {
                assert_eq!(&gaps[..5], &[64, 128, 256, 512, 1024], "back-off {gaps:?}");
                assert!(gaps[5..].iter().all(|&g| g == 1024), "at most every 1,024 harvests: {gaps:?}");
            } else {
                assert!(gaps.iter().all(|&g| g == RETRY), "every 32 without it: {gaps:?}");
            }
        }
        super::super::levers::TEST_LABEL.with(|c| c.set(None));
    }

    /// 2.8h: the labels take the card lock once a tile by default (as
    /// before 2.8g), and over up to 64 tiles with the small fixes on.
    #[test]
    fn the_labels_take_the_card_lock_once_a_tile_by_default() {
        use super::super::super::held::{At, trace_begin, trace_end};
        for small in [false, true] {
            let s = Spine::new(64 * TILE);
            s.set_card_lock(if small { card_lock::SMALL } else { 0 });
            // (At one shard: the takes before S.)
            s.set_card_shards(1, 4);
            let mut os = FakeOs::default();
            s.card_writes(T, 8 * TILE);
            // Listed at the first walk (each a try: let go after it).
            s.label(&[(T, 8 * TILE)], &mut os, &|_| true);
            trace_begin();
            assert_eq!(s.label(&[(T, 8 * TILE)], &mut os, &|_| true), vec![(T, 8 * TILE)]);
            let t = trace_end();
            let one = [(At::Card, At::Seal, true), (At::Card, At::Seal, false)];
            let want: Vec<_> = one.iter().copied().cycle().take(if small { 2 } else { 16 }).collect();
            assert_eq!(t, want, "small fixes {small}");
        }
    }

    #[test]
    fn a_tile_with_a_store_not_harvested_is_not_sealed() {
        let (s, mut os, _ring, _mem, _card) = sealed_card_tile(Mode { scatter: true, compare: false });
        os.write(T + 100, &[1]);
        assert_eq!(s.label(&[(T, TILE)], &mut os, &|_| false), vec![(T, TILE)]);
        assert!(!os.noaccess.contains(&T) && s.sealed_at(T).is_none());
    }

    #[test]
    fn a_tile_the_title_wrote_lately_or_a_listed_one_is_not_sealed() {
        let (s, mut os, ring, mut mem, _card) = sealed_card_tile(Mode { scatter: true, compare: false });
        os.write(T + 100, &[1]);
        s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert_eq!(s.label(&[(T, TILE)], &mut os, &|_| false), vec![(T, TILE)], "dirtied within RECENT harvests");
        let (s, mut os, _ring, _mem, _card) = sealed_card_tile(Mode { scatter: true, compare: false });
        assert_eq!(s.label(&[(T, TILE)], &mut os, &|t| t == T), vec![(T, TILE)], "on a fixed readback entry");
        assert_eq!(s.label(&[(T, TILE)], &mut os, &|_| false), vec![(T, TILE)], "listed stays listed");
    }

    #[test]
    fn a_sealed_tile_keeps_its_label_unless_its_memory_goes() {
        let (s, mut os, _ring, _mem, _card) = sealed_card_tile(Mode { scatter: true, compare: false });
        assert!(s.label(&[(T, TILE)], &mut os, &|_| false).is_empty());
        // A resend (results unknowable): the mirror holds everything, nothing changes.
        s.resend(T, TILE, Src::Resend);
        assert!(s.sealed_at(T).is_some());
        // Freed: the label goes with "last sent".
        s.forget_sent(T, TILE, Src::Freed);
        assert!(s.sealed_at(T).is_none());
    }

    #[test]
    fn only_the_unsealed_parts_of_a_range_are_kept() {
        let (s, mut os, ring, mut mem) = setup_mode(Mode { scatter: true, compare: false });
        s.dir.add(T, 3 * TILE, RegionKind::Watched).unwrap();
        s.dir.bind_mark(0, 3);
        s.card_writes(T, 3 * TILE);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        s.landed(1);
        // The middle tile has a store waiting: only it stays.
        os.write(T + TILE + 4, &[1]);
        assert_eq!(s.label(&[(T + 16, 3 * TILE - 32)], &mut os, &|_| false), vec![(T + TILE, TILE)]);
    }

    /// At harvest threads {1, 2, 4}, P (2.8k, one physical take a harvest)
    /// off and on.
    #[test]
    fn a_page_sealed_for_one_tile_and_bound_at_another_address_is_not_read_there() {
        for threads in [1, 2, 4] {
            for p in [false, true] {
                a_page_sealed_for_one_tile_and_bound_at_another_address_is_not_read_there_in(threads, p);
            }
        }
    }

    fn a_page_sealed_for_one_tile_and_bound_at_another_address_is_not_read_there_in(threads: usize, p: bool) {
        let (s, mut os, ring, mut mem) = setup_mode(Mode { scatter: true, compare: false });
        s.set_threads(threads);
        s.set_card_lock(if p { s.card_lock() | card_lock::SEALED_ONCE } else { s.card_lock() & !card_lock::SEALED_ONCE });
        s.dir.add(T, 2 * TILE, RegionKind::Pool).unwrap();
        s.dir.bind_mark(0, 1);
        // One physical page shown at T (a mirror tile) and at T + TILE (not bound yet).
        s.physical().view(T as usize, TILE as usize, 1, 0);
        s.physical().view((T + TILE) as usize, TILE as usize, 1, 0);
        s.card_writes(T, TILE);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        s.landed(1);
        assert!(s.label(&[(T, TILE)], &mut os, &|_| false).is_empty(), "sealed: the other address is no mirror tile");
        assert!(os.noaccess.contains(&T) && os.noaccess.contains(&(T + TILE)), "no-access at both addresses");
        assert_eq!(s.sealed_in(T + TILE, 16), vec![T], "found through the other address");
        // A bind at the other address: forced there, the worker fetches T first.
        s.dir.bind_mark(1, 1);
        s.force(T + TILE, TILE, Src::BindNew);
        // (Card-written there too: the guard comes before the card tile's own path.)
        s.card_writes(T + TILE, TILE);
        assert_eq!(s.sealed_behind_forced(), vec![T]);
        // A harvest before that fetch puts the tile back (a read would panic).
        let h = s.harvest(2, &mut os, &ring, &mut mem, || false);
        assert!(nothing(&h) && s.is_forced(T + TILE), "threads {threads}, P {p}");
    }

    /// P (2.8k): step 4's sealed check takes the physical lock once a tile
    /// with the setting off (as before), once a harvest with it on, and not
    /// at all when no address shows a page sealed elsewhere.
    #[test]
    fn step_4_takes_the_physical_lock_once_a_tile_or_once_a_harvest() {
        use super::super::super::held::{At, trace_begin, trace_end};
        let takes = |p: bool, alias: bool| -> usize {
            let (s, mut os, ring, mut mem) = setup_mode(Mode { scatter: true, compare: false });
            s.set_threads(1);
            s.set_card_lock(if p { s.card_lock() | card_lock::SEALED_ONCE } else { s.card_lock() & !card_lock::SEALED_ONCE });
            s.dir.add(T, TILE, RegionKind::Pool).unwrap();
            s.dir.bind_mark(0, 1);
            // Plain tiles beside it, write-watched.
            s.dir.add(T + TILE, 4 * TILE, RegionKind::Watched).unwrap();
            s.physical().view(T as usize, TILE as usize, 1, 0);
            if alias {
                s.physical().view((T + 7 * TILE) as usize, TILE as usize, 1, 0);
            }
            s.card_writes(T, TILE);
            s.harvest(1, &mut os, &ring, &mut mem, || false);
            s.landed(1);
            assert!(s.label(&[(T, TILE)], &mut os, &|_| false).is_empty(), "sealed");
            s.dir.bind_mark(1, 4);
            s.harvest(2, &mut os, &ring, &mut mem, || false);
            for k in 1..5 {
                os.write(T + k * TILE + 8, &[k as u8]);
            }
            trace_begin();
            let h = s.harvest(3, &mut os, &ring, &mut mem, || false);
            let t = trace_end();
            assert!(h.tiles >= 4, "the bound tiles are visited");
            t.iter().filter(|e| **e == (At::Physical, At::HarvestTile, true)).count()
        };
        assert!(takes(false, true) >= 4, "off: one take a tile");
        assert!(takes(false, false) >= 4, "off: one take a tile");
        assert_eq!(takes(true, true), 1, "P: one take a harvest");
        assert_eq!(takes(true, false), 0, "P: no address shows a page sealed elsewhere");
    }

    #[test]
    fn a_dma_into_a_sealed_tile_keeps_its_bytes_and_the_cards() {
        let (s, mut os, ring, mut mem, mut card) = sealed_card_tile(Mode { scatter: true, compare: false });
        assert!(s.label(&[(T, TILE)], &mut os, &|_| false).is_empty());
        card.mirror[0..4].copy_from_slice(&[5; 4]);
        // The card also wrote 104..108 (9s); a DMA then writes 100..104 (7s) and
        // 104..108 back to zeros, the value "last sent" held there before:
        // behind the protection (no fault). The hook fetches keeping 100..108.
        card.mirror[104..108].copy_from_slice(&[9; 4]);
        os.mem.entry(T).or_insert_with(|| vec![0; TILE as usize])[100..104].copy_from_slice(&[7; 4]);
        let m = s.sealed_at(T).unwrap() as usize;
        let bytes = card.mirror[m..m + TILE as usize].to_vec();
        let mut stores: Vec<(u64, Vec<u8>)> = Vec::new();
        let f = s.fetch_keeping(T, &bytes, 1, Some((100, 108)), &mut os, |a, b| stores.push((a, b.to_vec())));
        assert!(f.done && f.stored == TILE - 8);
        for (a, b) in stores {
            os.write(a, &b);
        }
        assert_eq!(os.mem[&T][0..4], [5; 4], "the card's bytes");
        assert_eq!(os.mem[&T][100..104], [7; 4], "the DMA's bytes");
        let p = s.harvest(2, &mut os, &ring, &mut mem, || false);
        card.apply(&mem, &p);
        assert_eq!(card.mirror[100..104], [7; 4], "and they go up");
        assert_eq!(card.mirror[104..108], [0; 4], "a DMA byte equal to the old last sent goes up too (the card's 9s are gone)");
        assert_eq!(card.mirror[0..4], [5; 4]);
    }
}
