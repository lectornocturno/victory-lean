//! The scope check (`VICTORY_SCOPE_CHECK=N`, off unless set; with the read
//! scope on, `super::super::scope`): on every Nth frame, each scoped harvest
//! picks up to [`CHECK_TILES`] plain tiles (no card tile, not sealed, tracked,
//! forced or in flight) of the ranges its submissions named, some it took and
//! some clean, and keeps their title bytes as of the end of its reads. The
//! next readback list copies their mirror tiles back (with merge mode's
//! audit, `merge::Audit`); the mirror must hold those bytes.
//!
//! **Why that is exact.** The bytes are read after the harvest's own reads,
//! and the tile is then asked whether anything wrote it since its last reset
//! (write watch without reset; a view page's guard). A tile written in
//! between is not picked (`scope_check_dirty`). So title memory did not
//! change from the harvest's reset to the pick: the harvest's copies (or an
//! earlier one's, for a clean tile) put exactly those bytes in the mirror,
//! and a later harvest changes the mirror tile only if it takes the tile,
//! which voids the pick (`scope_check_void`; a lost sync list too). Anything
//! else off is an error (`scope_check_bad_bytes`; a line says where, at most
//! 20 times).
//!
//! **What it does not see** (review): it picks only from the ranges the harvest
//! named, so a read that was never named (a table view the title changed after
//! translation, a wide piece's buffer after the frame's full pass) is outside
//! it; and a named tile the harvest left dirty is not picked (`scope_check_dirty`,
//! which ordinary title stores also raise). What it catches is dirt lost before
//! (a bit reset or a page left clean without its bytes going up) on a tile that
//! is named again, and any fault of the copies or the mirror places.

use std::collections::{BTreeMap, HashMap};

use super::{AuditPick, Os, Spine, TILE};
use crate::memory::held::At;

/// Tiles a harvest picks at most.
pub(crate) const CHECK_TILES: usize = 4;
/// Picks whose copies have not come back after this many harvests are void.
const AGE: u64 = 512;

#[derive(Default)]
pub(super) struct Check {
    /// Every this many frames (0: off).
    every: u64,
    /// Picked, not yet given to a readback list, by (tile, epoch).
    pending: BTreeMap<(u64, u64), Pick>,
    /// Given to a readback list, its copies not back yet.
    out: HashMap<(u64, u64), Pick>,
    said: u32,
    /// Tiles checked, bytes off, picks void, tiles dirty at a pick (also on the budget line).
    counts: [u64; 4],
}

const TILES: usize = 0;
const BAD: usize = 1;
const VOID: usize = 2;
const DIRTY: usize = 3;

impl Check {
    fn add(&mut self, k: usize, n: u64) {
        use crate::budget::Counter::*;
        self.counts[k] += n;
        crate::budget::add([ScopeCheckTiles, ScopeCheckBadBytes, ScopeCheckVoid, ScopeCheckDirty][k], n);
    }
}

pub(super) struct Pick {
    mirror: u64,
    bytes: Vec<u8>,
    moved: bool,
}

/// `VICTORY_SCOPE_CHECK` (frames; 0 or unset: off).
pub(super) fn every_from_env() -> u64 {
    std::env::var("VICTORY_SCOPE_CHECK").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

impl Spine {
    /// Turns the scope check on, every `every` frames (0: off).
    pub fn set_scope_check(&self, every: u64) {
        self.check.lock().unwrap_or_else(|e| e.into_inner()).every = every;
    }

    /// The check's counts: tiles checked, bytes off, picks void, tiles dirty at a pick.
    pub fn scope_check_counts(&self) -> [u64; 4] {
        self.check.lock().unwrap_or_else(|e| e.into_inner()).counts
    }

    /// A harvest's tiles are final (`dirty`): picks they hold move (void).
    pub(super) fn check_moved(&self, dirty: &BTreeMap<u64, u16>) {
        let mut c = self.check.lock().unwrap_or_else(|e| e.into_inner());
        if c.pending.is_empty() && c.out.is_empty() {
            return;
        }
        for (k, p) in c.pending.iter_mut() {
            p.moved |= dirty.contains_key(&k.0);
        }
        for (k, p) in c.out.iter_mut() {
            p.moved |= dirty.contains_key(&k.0);
        }
    }

    /// Harvest `epoch`'s sync list never goes: its picks are void.
    pub(super) fn check_unsent(&self, epoch: u64) {
        let mut g = self.check.lock().unwrap_or_else(|e| e.into_inner());
        let c = &mut *g;
        for (k, p) in c.pending.iter_mut().chain(c.out.iter_mut()) {
            p.moved |= k.1 == epoch;
        }
    }

    /// At the end of harvest `epoch`'s reads (`dirty`: what it took): its picks (see the module).
    pub(super) fn check_pick(&self, epoch: u64, frame: u64, ranges: &[(u64, u64)], dirty: &BTreeMap<u64, u16>, os: &mut impl Os) {
        let count = |k: usize, n: u64| self.check.lock().unwrap_or_else(|e| e.into_inner()).add(k, n);
        {
            let mut c = self.check.lock().unwrap_or_else(|e| e.into_inner());
            if c.every == 0 {
                return;
            }
            // (Old picks whose copies never came: void.)
            let before = c.pending.len() + c.out.len();
            c.pending.retain(|k, _| k.1 + AGE > epoch);
            c.out.retain(|k, _| k.1 + AGE > epoch);
            let gone = (before - c.pending.len() - c.out.len()) as u64;
            c.add(VOID, gone);
            if frame % c.every != 0 || c.pending.len() >= 4 * CHECK_TILES {
                return;
            }
        }
        // Candidates: bound tiles of the named ranges, taken and clean, at most a few thousand.
        let (mut taken, mut clean) = (Vec::new(), Vec::new());
        'ranges: for &(a, len) in ranges {
            let mut t = a / TILE * TILE;
            while t < a.saturating_add(len) {
                if taken.len() + clean.len() >= 4096 {
                    break 'ranges;
                }
                if let Some(m) = self.bound_mirror(t)
                    && !self.dir.is_tracked(m / TILE)
                    && !self.dir.is_sealed(m / TILE)
                {
                    if dirty.contains_key(&t) { taken.push((t, m)) } else { clean.push((t, m)) }
                }
                t += TILE;
            }
        }
        let busy = self.audit_busy();
        let forced = self.forced.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let is_card = |t: u64| self.card.lock(t, At::Gauges).contains_key(&t);
        let mut seed = epoch.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let mut picks: Vec<(u64, u64)> = Vec::new();
        for set in [&taken, &clean] {
            for _ in 0..8 {
                if set.is_empty() || picks.len() >= CHECK_TILES || picks.len() * 2 >= CHECK_TILES && std::ptr::eq(set, &taken) {
                    break;
                }
                let (t, m) = set[next(set.len())];
                if picks.iter().any(|p| p.0 == t) || busy.contains(&t) || forced.contains_key(&t) || is_card(t) {
                    continue;
                }
                picks.push((t, m));
            }
        }
        for (t, m) in picks {
            // A view page whose other addresses include a card tile: its landing may store there (skipped).
            // (The aliases first, the physical lock let go before any card shard is taken: the lock
            // order is card, then physical.)
            let page = {
                let p = self.physical_at(At::Gauges);
                p.page_at(t as usize).map(|page| (page, p.aliases(page).to_vec()))
            };
            let page = page.map(|(page, aliases)| (page, aliases.iter().any(|&a| a as u64 != t && is_card(a as u64))));
            if page.is_some_and(|p| p.1) {
                continue;
            }
            let mut bytes = vec![0u8; TILE as usize];
            if !os.read(t as usize, &mut bytes, true) {
                count(VOID, 1);
                continue;
            }
            // Written since its last reset? (After the read: a write between them is caught.)
            let written = match page {
                Some((page, _)) => {
                    let p = self.physical_at(At::Gauges);
                    Some(!p.is_guarded(page) || p.is_dirty(page))
                }
                None => os.written(t as usize, TILE as usize),
            };
            match written {
                Some(false) => {
                    self.check.lock().unwrap_or_else(|e| e.into_inner()).pending.insert((t, epoch), Pick { mirror: m, bytes, moved: false });
                }
                Some(true) => count(DIRTY, 1),
                None => count(VOID, 1),
            }
        }
    }

    /// The picks the next readback list copies back (harvest `epoch`'s list): mirror only.
    pub(crate) fn check_take(&self) -> Vec<AuditPick> {
        let mut c = self.check.lock().unwrap_or_else(|e| e.into_inner());
        let taken = std::mem::take(&mut c.pending);
        let mut out = Vec::new();
        for ((t, e), p) in taken {
            if p.moved {
                c.add(VOID, 1);
                continue;
            }
            out.push(AuditPick::mirror_only(t, p.mirror, e));
            c.out.insert((t, e), p);
        }
        out
    }

    /// A pick's mirror tile came back (`mirror`).
    pub(super) fn check_arrived(&self, pick: AuditPick, mirror: &[u8]) {
        let mut c = self.check.lock().unwrap_or_else(|e| e.into_inner());
        let Some(p) = c.out.remove(&(pick.tile, pick.generation())) else { return };
        if p.moved {
            c.add(VOID, 1);
            return;
        }
        c.add(TILES, 1);
        let off = p.bytes.iter().zip(mirror).filter(|(a, b)| a != b).count() as u64;
        if off != 0 {
            c.add(BAD, off);
            if c.said < 20 {
                c.said += 1;
                let first = (0..TILE as usize).find(|&i| p.bytes[i] != mirror[i]).unwrap_or(0);
                tracing::error!(
                    target: "memory",
                    "memory: SCOPE CHECK: tile {:#x} (mirror {:#x}, picked at harvest {}): {off} bytes of the mirror off title memory; first at {first:#x}: title {:#04x} mirror {:#04x}",
                    pick.tile, p.mirror, pick.generation(), p.bytes[first], mirror[first]
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{FakeOs, apply, setup_in, watched_and_bound};
    use super::super::{Plan, Ring};
    use super::*;
    use std::sync::Mutex;

    const BASE: u64 = 0x100_0000;

    /// A harvest whose copies are applied to `mirror`, as its sync list would.
    fn sent(s: &Spine, os: &mut FakeOs, ring: &Mutex<Ring>, mem: &mut Vec<u8>, mirror: &mut [u8], epoch: u64) -> Plan {
        let plan = s.harvest(epoch, os, ring, mem, || false);
        apply(mirror, mem, &plan);
        ring.lock().unwrap().landed(epoch);
        plan
    }

    fn back(s: &Spine, mirror: &[u8], picks: &[AuditPick]) {
        for p in picks {
            s.check_arrived(*p, &mirror[p.mirror as usize..(p.mirror + TILE) as usize]);
        }
    }

    #[test]
    fn a_pick_of_a_named_tile_matches_the_mirror_and_a_moved_one_is_void() {
        let (s, mut os, ring, mut mem) = setup_in(false);
        watched_and_bound(&s, BASE, 4);
        s.set_scope_check(1);
        let mut mirror = vec![0u8; 64 * TILE as usize];
        sent(&s, &mut os, &ring, &mut mem, &mut mirror, 1);
        os.write(BASE + 10, &[1, 2, 3]);
        os.write(BASE + TILE + 10, &[4]);
        sent(&s, &mut os, &ring, &mut mem, &mut mirror, 2);
        let dirty: BTreeMap<u64, u16> = [(BASE, 1u16), (BASE + TILE, 1)].into();
        s.check_pick(2, 0, &[(BASE, 4 * TILE)], &dirty, &mut os);
        let picks = s.check_take();
        assert!(!picks.is_empty() && picks.len() <= CHECK_TILES, "{picks:?}");
        back(&s, &mirror, &picks);
        let n = s.scope_check_counts();
        assert_eq!((n[TILES], n[BAD]), (picks.len() as u64, 0), "the mirror holds what title memory held");
        // A pick whose tile a later harvest takes is void, whatever the mirror holds.
        s.check_pick(3, 0, &[(BASE + 2 * TILE, TILE)], &BTreeMap::new(), &mut os);
        os.write(BASE + 2 * TILE + 20, &[9]);
        sent(&s, &mut os, &ring, &mut mem, &mut mirror, 4);
        assert!(s.check_take().is_empty(), "moved before its copy");
        assert_eq!(s.scope_check_counts()[VOID], 1);
    }

    #[test]
    fn a_stale_mirror_under_a_clean_pick_is_an_error() {
        let (s, mut os, ring, mut mem) = setup_in(false);
        watched_and_bound(&s, BASE, 1);
        s.set_scope_check(1);
        let mut mirror = vec![0u8; 64 * TILE as usize];
        sent(&s, &mut os, &ring, &mut mem, &mut mirror, 1);
        os.write(BASE + 10, &[7]);
        // A harvest that reset the tile's bit and did not take it: the fault the check is there for,
        // made by hand.
        let mut pages = Vec::new();
        assert!(os.write_watch(BASE as usize, TILE as usize, &mut pages) && !pages.is_empty());
        s.check_pick(2, 0, &[(BASE, TILE)], &BTreeMap::new(), &mut os);
        let picks = s.check_take();
        assert_eq!(picks.len(), 1);
        back(&s, &mirror, &picks);
        assert_eq!(s.scope_check_counts()[BAD], 1);
    }

    #[test]
    fn a_tile_written_since_its_reset_is_not_picked() {
        let (s, mut os, ring, mut mem) = setup_in(false);
        watched_and_bound(&s, BASE, 1);
        s.set_scope_check(1);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        os.write(BASE + 10, &[7]);
        s.check_pick(2, 0, &[(BASE, TILE)], &BTreeMap::new(), &mut os);
        assert!(s.check_take().is_empty());
        assert_eq!(s.scope_check_counts()[DIRTY], 1);
    }

    #[test]
    fn a_lost_sync_list_voids_its_picks() {
        let (s, mut os, ring, mut mem) = setup_in(false);
        watched_and_bound(&s, BASE, 1);
        s.set_scope_check(1);
        s.harvest(1, &mut os, &ring, &mut mem, || false);
        s.check_pick(2, 0, &[(BASE, TILE)], &BTreeMap::new(), &mut os);
        s.check_unsent(2);
        assert!(s.check_take().is_empty());
    }
}
