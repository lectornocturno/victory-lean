//! Physical pages and their aliases, and dirtiness of view memory.
//!
//! The title maps one physical 64 KiB page (a slice of a section) at several
//! addresses. The kernel cannot write-watch views, so a page is **guarded**:
//! every address that shows it is made read-only, and the first write
//! through any of them faults ([`Physical::write_fault`]). The fault opens all
//! of them (read-write) and notes the page dirty. Dirtiness belongs to the
//! page, not the address: the harvest takes a dirty page once and sends it to
//! the mirror tile of *every* address that shows it (each alias is a mirror
//! tile of its own).
//!
//! The harvest's order per page: guard first (all addresses read-only), then
//! read. A write after the guard faults and dirties the page again, so it is
//! never lost ([`Physical::take_dirty`]).
//!
//! A page the kernel writes now ([`Physical::kernel_begin`]) is left open and
//! dirty until the write ends: the kernel does not fault into our handler.
//!
//! A page shown in more than [`MANY`] places (what the title shows where it
//! has nothing) is not guarded: it is dirty at every harvest (counted).

use std::collections::{BTreeMap, HashMap, HashSet};

use super::TILE;

/// Places past which a page is not guarded.
pub(crate) const MANY: usize = 64;

/// A physical page: section handle and byte offset of the 64 KiB slice.
pub(crate) type Page = (usize, u64);

/// Changes protection for the guards.
pub(crate) trait Protect {
    /// Makes `[at, at + len)` read-only or read-write; whether done.
    fn protect(&mut self, at: usize, len: usize, readonly: bool) -> bool;
    /// Makes `[at, at + len)` no-access (a sealed card tile); whether done.
    fn noaccess(&mut self, at: usize, len: usize) -> bool;
}

/// Why a view page could not be sealed ([`Physical::seal`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoSeal {
    /// Shown at two or more mirror tiles (card results must travel through
    /// title memory to the other tiles), or at more than [`MANY`] places.
    Alias,
    /// Not clean: dirty, not guarded, or the kernel's now.
    Busy,
    /// Protection refused.
    Failed,
}

/// Whether the guards protect runs of adjacent addresses with one call (`VICTORY_GUARD_RUNS=1`, or
/// `VICTORY_REVIEW_LEVERS=1`; off unless set).
pub(crate) fn guard_runs() -> bool {
    super::harvest::levers::guard_runs()
}

/// Guards pages whose addresses are `lists` (one list a page, every address read-only), with one
/// protect call per run of adjacent addresses over all of them; whether each page's addresses are
/// all read-only now. The end state is the per-page walk's: a run whose call fails is done address by
/// address, and a page with any address that could not be made read-only gets every one of its
/// addresses read-write again, as the walk does. (A run's call that fails changes nothing on the
/// native path, which checks before it protects; on Wine's path a failed call may have changed part
/// of the run, and the address-by-address calls that follow set every address of it anyway.)
pub(crate) fn guard_in_runs(os: &mut impl Protect, lists: &[Vec<usize>]) -> Vec<bool> {
    let mut all: Vec<usize> = lists.iter().flatten().copied().collect();
    all.sort_unstable();
    all.dedup();
    let mut failed: HashSet<usize> = HashSet::new();
    let mut i = 0;
    while i < all.len() {
        let mut j = i + 1;
        while j < all.len() && all[j] == all[j - 1] + TILE as usize {
            j += 1;
        }
        let ok = os.protect(all[i], (j - i) * TILE as usize, true);
        crate::budget::add(crate::budget::Counter::RvViewsProtectRuns, 1);
        if !ok {
            for &a in &all[i..j] {
                if !os.protect(a, TILE as usize, true) {
                    failed.insert(a);
                }
            }
        }
        i = j;
    }
    lists
        .iter()
        .map(|addrs| {
            let ok = !addrs.iter().any(|a| failed.contains(a));
            if !ok {
                for &a in addrs {
                    os.protect(a, TILE as usize, false);
                }
            }
            ok
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct Physical {
    /// Views by address: length, section, offset.
    views: BTreeMap<usize, (usize, usize, u64)>,
    /// Page → the tile addresses that show it.
    shown: HashMap<Page, Vec<usize>>,
    /// Pages whose every address is read-only by our hand.
    guarded: HashSet<Page>,
    /// Pages written since their last harvest (or never harvested).
    dirty: HashSet<Page>,
    /// Ranges the kernel writes now (title addresses).
    kernel: Vec<(usize, usize)>,
    /// Pages sealed (2.8d) → their card tile: a card-only tile's page,
    /// no-access at every address that shows it. Never guarded or dirty at
    /// the same time.
    sealed: HashMap<Page, usize>,
    /// Sealed pages that lost their address without a fetch (must stay 0).
    pub sealed_lost: u64,
    /// Addresses to open again ([`Self::open_lost`]).
    reopen: Vec<usize>,
    /// Write faults taken, pages guarded, pages too widely shown.
    pub faults: u64,
    pub guards: u64,
    pub many: u64,
    /// Dirty marks on sealed pages dropped by the harvest.
    pub sealed_skipped: u64,
    /// 2.8k P: every address that shows a page sealed for **another**
    /// address (`sealed_tile_at(a) = Some(t)`, `t != a`), kept as `sealed`
    /// and `shown` change, so step 4 takes one snapshot a harvest instead of
    /// asking the per-tile test under one take a tile.
    sealed_elsewhere: HashSet<usize>,
    /// `sealed_elsewhere.len()`, written under the physical lock and read
    /// without it (the step-4 gate: 0, no take at all).
    aliased_n: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Physical {
    /// The page shown at tile address `at`.
    pub fn page_at(&self, at: usize) -> Option<Page> {
        let (&base, &(len, section, offset)) = self.views.range(..=at).next_back()?;
        (at < base + len).then(|| (section, offset + ((at - base) / TILE as usize * TILE as usize) as u64))
    }

    /// Every tile address that shows `page`.
    pub fn aliases(&self, page: Page) -> &[usize] {
        self.shown.get(&page).map_or(&[], |v| v)
    }

    /// Drops `page`'s addresses from `sealed_elsewhere` (before `sealed` or
    /// `shown` change for it).
    fn unmark(&mut self, page: Page) {
        if self.sealed.contains_key(&page)
            && let Some(v) = self.shown.get(&page)
        {
            for a in v {
                self.sealed_elsewhere.remove(a);
            }
        }
    }

    /// Adds `page`'s addresses but its card tile to `sealed_elsewhere`, if
    /// it is sealed (after `sealed` or `shown` changed for it).
    fn mark(&mut self, page: Page) {
        if let Some(&t) = self.sealed.get(&page)
            && let Some(v) = self.shown.get(&page)
        {
            self.sealed_elsewhere.extend(v.iter().copied().filter(|&a| a != t));
        }
    }

    /// Publishes the count and, in debug builds, checks the set against the
    /// per-address test.
    fn aliased_changed(&self) {
        self.aliased_n.store(self.sealed_elsewhere.len(), std::sync::atomic::Ordering::Release);
        #[cfg(debug_assertions)]
        if self.sealed.len() <= 4096 {
            let mut want = HashSet::new();
            for (page, &t) in &self.sealed {
                for &a in self.aliases(*page) {
                    debug_assert_eq!(self.page_at(a), Some(*page), "shown and views agree at {a:#x}");
                    if a != t {
                        want.insert(a);
                    }
                }
            }
            debug_assert_eq!(want, self.sealed_elsewhere, "the aliased set equals the per-address test");
            for &a in &self.sealed_elsewhere {
                debug_assert!(self.sealed_tile_at(a).is_some_and(|t| t != a));
            }
        }
    }

    /// The addresses that show a page sealed for another address (P; a
    /// clone: the caller lets the lock go at once).
    pub fn sealed_elsewhere(&self) -> HashSet<usize> {
        self.sealed_elsewhere.clone()
    }

    /// The count of [`Self::sealed_elsewhere`], readable without the lock.
    pub fn aliased_handle(&self) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        self.aliased_n.clone()
    }

    /// The runtime mapped `len` bytes of `section` from `offset` at `at`.
    /// The new addresses show the page with what it holds now: their tiles
    /// take it whole at the next harvest, and a guarded page is no longer
    /// guarded at every address (the new one is writable), so it is dirty.
    pub fn view(&mut self, at: usize, len: usize, section: usize, offset: u64) {
        let (at, len) = (at / TILE as usize * TILE as usize, len.div_ceil(TILE as usize) * TILE as usize);
        // (A sealed page whose card address is mapped over here without an
        // unmapping: its other addresses wait in `reopen`.)
        self.drop_views(at, len);
        self.views.insert(at, (len, section, offset));
        for k in (0..len).step_by(TILE as usize) {
            let page = (section, offset + k as u64);
            self.unmark(page);
            if self.sealed.remove(&page).is_some() {
                // (`title_memory_view` fetches a sealed page before it is shown again.)
                self.sealed_lost += 1;
            }
            self.shown.entry(page).or_default().push(at + k);
            // Guarded no longer (the new address is writable), and the new
            // address's tile takes the page: dirty either way.
            self.guarded.remove(&page);
            self.dirty.insert(page);
        }
        self.aliased_changed();
    }

    /// The runtime unmaps `[at, at + len)`: those addresses show nothing now
    /// (their protection goes with the mapping). The page's other addresses
    /// keep theirs.
    /// Addresses still showing a sealed page whose card tile's address went
    /// here without a fetch (counted `sealed_lost`) wait for
    /// [`Self::open_lost`].
    pub fn unmapping(&mut self, at: usize, len: usize) {
        self.drop_views(at / TILE as usize * TILE as usize, len.div_ceil(TILE as usize) * TILE as usize);
    }

    /// Opens the addresses [`Self::unmapping`] or [`Self::view`] left
    /// no-access with nothing to fetch them from (call under the same
    /// lock); whether any.
    pub fn open_lost(&mut self, os: &mut impl Protect) -> bool {
        let any = !self.reopen.is_empty();
        for a in std::mem::take(&mut self.reopen) {
            os.protect(a, TILE as usize, false);
        }
        any
    }

    /// Removes the views over `[at, at + len)`, keeping the parts outside.
    /// Addresses still showing a sealed page that lost its card address
    /// here wait in `reopen` ([`Self::open_lost`]).
    fn drop_views(&mut self, at: usize, len: usize) {
        let mut lost_pages: Vec<Page> = Vec::new();
        let end = at + len;
        let first = self.views.range(..=at).next_back().filter(|(b, v)| **b + v.0 > at).map(|(b, _)| *b);
        let hit: Vec<usize> = first.into_iter().chain(self.views.range(at + 1..end).map(|(b, _)| *b)).collect();
        for base in hit {
            let Some((vlen, section, offset)) = self.views.remove(&base) else { continue };
            for k in (0..vlen).step_by(TILE as usize) {
                let addr = base + k;
                if addr < at || addr >= end {
                    continue;
                }
                let page = (section, offset + k as u64);
                self.unmark(page);
                if self.sealed.get(&page) == Some(&addr) {
                    // Its card tile's address goes (the unmapping hook
                    // fetched it first, unless that failed): the addresses
                    // that stay are opened by the caller.
                    self.sealed.remove(&page);
                    self.sealed_lost += 1;
                    lost_pages.push(page);
                }
                if let Some(v) = self.shown.get_mut(&page) {
                    v.retain(|&a| a != addr);
                    if v.is_empty() {
                        self.shown.remove(&page);
                        self.guarded.remove(&page);
                        self.dirty.remove(&page);
                    }
                }
                self.mark(page);
            }
            if base < at {
                self.views.insert(base, (at - base, section, offset));
            }
            if base + vlen > end {
                self.views.insert(end, (base + vlen - end, section, offset + (end - base) as u64));
            }
        }
        let lost: Vec<usize> = lost_pages.iter().flat_map(|p| self.aliases(*p).to_vec()).collect();
        self.reopen.extend(lost);
        self.aliased_changed();
    }

    /// A section is gone: nothing of it is shown any more.
    pub fn section_gone(&mut self, section: usize) {
        let views: Vec<(usize, usize)> =
            self.views.iter().filter(|(_, v)| v.1 == section).map(|(&b, v)| (b, v.0)).collect();
        for (b, l) in views {
            self.drop_views(b, l);
        }
    }

    /// A write faulted at `at`: if it is a guarded page, every address of it
    /// is opened and the page is dirty; whether it was ours.
    pub fn write_fault(&mut self, at: usize, os: &mut impl Protect) -> bool {
        let Some(page) = self.page_at(at / TILE as usize * TILE as usize) else { return false };
        if !self.guarded.remove(&page) {
            return false;
        }
        self.faults += 1;
        self.dirty.insert(page);
        // All before the write goes on: it is a write of every alias's bytes.
        let mut all = true;
        for &a in self.aliases(page) {
            all &= os.protect(a, TILE as usize, false);
        }
        all
    }

    /// The kernel will write `[at, at + len)`: its pages are opened and dirty,
    /// and not guarded again until [`kernel_end`](Self::kernel_end).
    pub fn kernel_begin(&mut self, at: usize, len: usize, os: &mut impl Protect) {
        self.kernel.push((at, at.saturating_add(len)));
        self.written(at, len, os);
    }

    pub fn kernel_end(&mut self, at: usize, len: usize) {
        let r = (at, at.saturating_add(len));
        if let Some(i) = self.kernel.iter().position(|&k| k == r) {
            self.kernel.swap_remove(i);
        }
        // What the kernel wrote: dirty (it was opened at the start, and
        // stays dirty; the next harvest guards it again).
        for page in self.pages_in(at, len) {
            self.dirty.insert(page);
        }
    }

    /// Something that does not fault wrote `[at, at + len)` (the kernel, a
    /// DMA): its guarded pages are opened, and every page is dirty.
    pub fn written(&mut self, at: usize, len: usize, os: &mut impl Protect) {
        for page in self.pages_in(at, len) {
            if self.guarded.remove(&page) {
                for &a in self.aliases(page) {
                    os.protect(a, TILE as usize, false);
                }
            }
            self.dirty.insert(page);
        }
    }

    fn pages_in(&self, at: usize, len: usize) -> Vec<Page> {
        let end = at.saturating_add(len);
        let mut out = Vec::new();
        let first = self.views.range(..=at).next_back().filter(|(b, v)| **b + v.0 > at).map(|(b, _)| *b);
        for base in first.into_iter().chain(self.views.range(at.saturating_add(1)..end).map(|(b, _)| *b)) {
            let (vlen, section, offset) = self.views[&base];
            let from = at.max(base) / TILE as usize * TILE as usize;
            for addr in (from..end.min(base + vlen)).step_by(TILE as usize) {
                out.push((section, offset + (addr - base) as u64));
            }
        }
        out
    }

    /// The harvest's step for view memory, for the tiles `want` says the
    /// mirror holds: every dirty page is guarded again (all its addresses
    /// read-only), then handed out with every address that shows it, and the
    /// addresses remapped since the last harvest with theirs. The caller
    /// reads the bytes after this returns. Pages the kernel writes now, or
    /// that could not be guarded, stay dirty for the next harvest (and are
    /// handed out now as well).
    pub fn take_dirty(&mut self, os: &mut impl Protect, want: impl Fn(usize) -> bool) -> Vec<(Page, Vec<usize>)> {
        self.take_dirty_in(os, want, |_| true)
    }

    /// [`take_dirty`](Self::take_dirty) for a scoped harvest (`memory::scope`):
    /// only pages one of whose `want` addresses `take` names are guarded and
    /// handed out (with every `want` address that shows them, so no address
    /// of a taken page is left stale). The others stay dirty and unguarded
    /// (no fault for nothing) until a harvest takes them.
    pub fn take_dirty_in(&mut self, os: &mut impl Protect, want: impl Fn(usize) -> bool, take: impl Fn(usize) -> bool) -> Vec<(Page, Vec<usize>)> {
        let mut out = Vec::new();
        crate::budget::add(crate::budget::Counter::RvViewsDirty, self.dirty.len() as u64);
        // Only pages one of whose addresses `take` names are looked at further; the rest stay
        // dirty as they are, with nothing allocated or asked for them (a scoped harvest leaves
        // most of the dirty set to later ones: run sc-heap1 spent 1.4 ms a frame more here
        // walking it whole at every harvest).
        let dirty: Vec<Page> = self.dirty.iter().copied().filter(|&p| {
                // (Sealed pages and pages no address shows are dropped from the dirty set below, as before.)
                let a = self.aliases(p);
                a.is_empty() || self.sealed.contains_key(&p) || a.iter().any(|&a| take(a))
            })
            .collect();
        for p in &dirty {
            self.dirty.remove(p);
        }
        let mut again = Vec::new();
        // (The review: the addresses guarded, to count the runs one call each would take.)
        let mut protected: Vec<usize> = Vec::new();
        // Guard runs (`VICTORY_GUARD_RUNS=1`, off unless set; the time-complexity review): the pages
        // to guard are collected, and their addresses guarded one call per run of adjacent ones after
        // the walk (still under this lock), not one call per address. Same end state (see
        // [`guard_in_runs`]).
        let runs_on = guard_runs();
        let mut pending: Vec<Page> = Vec::new();
        for page in dirty {
            if self.sealed.contains_key(&page) {
                // Sealed: the mirror holds everything there, and the page
                // stays no-access (a mark from a bind or a forced range).
                self.sealed_skipped += 1;
                continue;
            }
            let addrs: Vec<usize> = self.aliases(page).to_vec();
            if addrs.is_empty() {
                continue;
            }
            let wanted: Vec<usize> = addrs.iter().copied().filter(|&a| want(a)).collect();
            if wanted.is_empty() {
                // No mirror tile holds it: not guarded (no faults for nothing),
                // and not dirty (binding a tile marks its pages dirty again).
                continue;
            }
            if !wanted.iter().any(|&a| take(a)) {
                // Not this harvest's: dirty, open, for one that wants it.
                again.push(page);
                continue;
            }
            let held = addrs.iter().any(|&a| self.kernel.iter().any(|&(k0, k1)| k0 < a + TILE as usize && a < k1));
            let guarded = if held || addrs.len() > MANY {
                if addrs.len() > MANY {
                    self.many += 1;
                }
                false
            } else if runs_on {
                crate::budget::add(crate::budget::Counter::RvViewsProtects, addrs.len() as u64);
                protected.extend_from_slice(&addrs);
                pending.push(page);
                out.push((page, wanted));
                continue;
            } else {
                let protect_started = std::time::Instant::now();
                let mut all = true;
                for &a in &addrs {
                    all &= os.protect(a, TILE as usize, true);
                }
                if !all {
                    for &a in &addrs {
                        os.protect(a, TILE as usize, false);
                    }
                }
                crate::budget::add(crate::budget::Counter::RvViewsProtects, addrs.len() as u64);
                protected.extend_from_slice(&addrs);
                crate::budget::add_since(crate::budget::Counter::RvViewsProtectNs, protect_started);
                all
            };
            if guarded {
                self.guarded.insert(page);
                self.guards += 1;
            } else {
                again.push(page);
            }
            out.push((page, wanted));
        }
        if !pending.is_empty() {
            let protect_started = std::time::Instant::now();
            let lists: Vec<Vec<usize>> = pending.iter().map(|&p| self.aliases(p).to_vec()).collect();
            let done = guard_in_runs(os, &lists);
            for (page, all) in pending.into_iter().zip(done) {
                if all {
                    self.guarded.insert(page);
                    self.guards += 1;
                } else {
                    again.push(page);
                }
            }
            crate::budget::add_since(crate::budget::Counter::RvViewsProtectNs, protect_started);
        }
        self.dirty.extend(again);
        crate::budget::add(crate::budget::Counter::RvViewsOut, out.len() as u64);
        if !runs_on {
            protected.sort_unstable();
            let runs = protected.iter().enumerate().filter(|&(i, &a)| i == 0 || protected[i - 1] + TILE as usize != a).count();
            crate::budget::add(crate::budget::Counter::RvViewsProtectRuns, runs as u64);
        }
        out
    }

    /// Marks every page shown in `[at, at + len)` dirty (a range of the
    /// mirror was just bound: its tiles take what the pages hold).
    pub fn all_dirty(&mut self, at: usize, len: usize) {
        for page in self.pages_in(at, len) {
            self.dirty.insert(page);
        }
    }

    /// Seals `page` (2.8d) for its card tile at `tile`: of the addresses
    /// that show it, `tile` is the only one `mirrored` says is a mirror tile
    /// (other addresses are the title's alone: no card result has to reach
    /// them through title memory), it is guarded and clean, and not the
    /// kernel's. Every address that shows it becomes no-access. Returns how
    /// many addresses show it.
    pub fn seal(&mut self, page: Page, tile: usize, os: &mut impl Protect, mirrored: impl Fn(usize) -> bool) -> Result<usize, NoSeal> {
        let addrs: Vec<usize> = self.aliases(page).to_vec();
        if addrs.len() > MANY || addrs.iter().any(|&a| a != tile && mirrored(a)) || !addrs.contains(&tile) {
            return Err(NoSeal::Alias);
        }
        if !self.guarded.contains(&page)
            || self.dirty.contains(&page)
            || addrs.iter().any(|&at| self.kernel.iter().any(|&(k0, k1)| k0 < at + TILE as usize && at < k1))
        {
            return Err(NoSeal::Busy);
        }
        let mut all = true;
        for &a in &addrs {
            all &= os.noaccess(a, TILE as usize);
        }
        if !all {
            // (Read-only again everywhere: the guard stands.)
            for &a in &addrs {
                os.protect(a, TILE as usize, true);
            }
            return Err(NoSeal::Failed);
        }
        self.guarded.remove(&page);
        self.sealed.insert(page, tile);
        self.mark(page);
        self.aliased_changed();
        Ok(addrs.len())
    }

    /// The card tile of the sealed page shown at `at`, if it is one (the
    /// fault handler: `at` may be any address that shows it).
    pub fn sealed_tile_at(&self, at: usize) -> Option<usize> {
        let page = self.page_at(at / TILE as usize * TILE as usize)?;
        self.sealed.get(&page).copied()
    }

    /// Opens a sealed page for the fetch's store (read-write at every
    /// address that shows it); [`Self::fetched`] leaves it dirty. None: not
    /// sealed.
    pub fn unseal_open(&mut self, page: Page, os: &mut impl Protect) -> Option<usize> {
        let tile = *self.sealed.get(&page)?;
        let addrs: Vec<usize> = self.aliases(page).to_vec();
        let mut opened = Vec::new();
        for &a in &addrs {
            if !os.protect(a, TILE as usize, false) {
                // (Closed again: the page stays sealed everywhere.)
                for &o in &opened {
                    os.noaccess(o, TILE as usize);
                }
                return None;
            }
            opened.push(a);
        }
        Some(tile)
    }

    /// The fetch stored a sealed page's bytes: it stays open and is dirty,
    /// so the next harvest guards it again and sends whatever a title store
    /// made while it was open changed (the fetch's own bytes are "last sent").
    pub fn fetched(&mut self, page: Page) {
        self.unmark(page);
        if self.sealed.remove(&page).is_some() {
            self.dirty.insert(page);
        }
        self.aliased_changed();
    }

    /// The address of sealed page `(section, offset)`, if it is one.
    pub fn page_at_section(&self, section: usize, offset: u64) -> Option<usize> {
        self.sealed.get(&(section, offset / TILE * TILE)).copied()
    }

    pub fn is_sealed(&self, page: Page) -> bool {
        self.sealed.contains_key(&page)
    }

    /// Sealed pages now.
    pub fn sealed_count(&self) -> usize {
        self.sealed.len()
    }

    pub fn is_guarded(&self, page: Page) -> bool {
        self.guarded.contains(&page)
    }

    /// Whether `page` is dirty (written since the harvest that last guarded it).
    pub fn is_dirty(&self, page: Page) -> bool {
        self.dirty.contains(&page)
    }

    pub fn dirty_count(&self) -> usize {
        self.dirty.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Protection as a map, for the tests.
    #[derive(Default)]
    struct Fake {
        readonly: HashSet<usize>,
        noaccess: HashSet<usize>,
        refuse: HashSet<usize>,
    }

    impl Protect for Fake {
        fn noaccess(&mut self, at: usize, _len: usize) -> bool {
            if self.refuse.contains(&at) {
                return false;
            }
            self.readonly.remove(&at);
            self.noaccess.insert(at);
            true
        }
        fn protect(&mut self, at: usize, len: usize, readonly: bool) -> bool {
            // (A range of tiles, as the guard runs ask: tile by tile, failing at a refused one.)
            for at in (at..at + len.max(T)).step_by(T) {
                self.noaccess.remove(&at);
                if self.refuse.contains(&at) {
                    return false;
                }
                if readonly {
                    self.readonly.insert(at);
                } else {
                    self.readonly.remove(&at);
                }
            }
            true
        }
    }

    const T: usize = TILE as usize;

    /// Protection per tile with ranges (the guard runs' tests): a range call that meets a refused
    /// tile fails having changed nothing (`partial` false, the native path) or the tiles before it
    /// (`partial` true, as Wine may).
    #[derive(Default, Clone, PartialEq, Eq, Debug)]
    struct Ranged {
        readonly: std::collections::BTreeSet<usize>,
        refuse: std::collections::BTreeSet<usize>,
        partial: bool,
        calls: u64,
    }

    impl Protect for Ranged {
        fn noaccess(&mut self, _at: usize, _len: usize) -> bool {
            false
        }
        fn protect(&mut self, at: usize, len: usize, readonly: bool) -> bool {
            self.calls += 1;
            let tiles: Vec<usize> = (at..at + len).step_by(T).collect();
            let bad = tiles.iter().position(|t| self.refuse.contains(t));
            let upto = match bad {
                Some(k) if self.partial => k,
                Some(_) => 0,
                None => tiles.len(),
            };
            for &t in &tiles[..upto] {
                if readonly {
                    self.readonly.insert(t);
                } else {
                    self.readonly.remove(&t);
                }
            }
            bad.is_none()
        }
    }

    #[test]
    fn guard_runs_leave_what_the_per_page_walk_leaves() {
        let mut seed = 0x5eed_u64;
        let mut rnd = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for round in 0..400 {
            // Pages with 1-4 aliases at addresses in a small space, so runs and gaps both happen.
            let mut used = std::collections::BTreeSet::new();
            let mut lists: Vec<Vec<usize>> = Vec::new();
            for _ in 0..1 + rnd(12) {
                let mut l = Vec::new();
                for _ in 0..1 + rnd(4) {
                    let a = 0x100_0000 + rnd(48) as usize * T;
                    if used.insert(a) {
                        l.push(a);
                    }
                }
                if !l.is_empty() {
                    lists.push(l);
                }
            }
            let mut base = Ranged { partial: round % 2 == 1, ..Ranged::default() };
            for _ in 0..rnd(4) {
                base.refuse.insert(0x100_0000 + rnd(48) as usize * T);
            }
            for _ in 0..rnd(8) {
                base.readonly.insert(0x100_0000 + rnd(48) as usize * T);
            }
            // The per-page walk, as `take_dirty_in` does it with the setting off.
            let mut walk = base.clone();
            let want: Vec<bool> = lists
                .iter()
                .map(|addrs| {
                    let mut all = true;
                    for &a in addrs {
                        all &= walk.protect(a, T, true);
                    }
                    if !all {
                        for &a in addrs {
                            walk.protect(a, T, false);
                        }
                    }
                    all
                })
                .collect();
            let mut runs = base.clone();
            let got = guard_in_runs(&mut runs, &lists);
            assert_eq!(got, want, "round {round}: which pages are guarded");
            assert_eq!(runs.readonly, walk.readonly, "round {round}: protection at every address");
            if base.refuse.is_empty() {
                assert!(runs.calls <= walk.calls, "round {round}: more calls than the walk");
            }
        }
    }

    #[test]
    fn a_harvest_with_guard_runs_takes_what_one_without_takes() {
        for runs_on in [false, true] {
            super::super::harvest::levers::TEST.with(|c| c.set(Some(runs_on)));
            let (mut p, mut os) = (Physical::default(), Ranged::default());
            // Two pages shown twice, side by side at both places; one more page alone.
            p.view(0x100_0000, 2 * T, 7, 0);
            p.view(0x300_0000, 2 * T, 7, 0);
            p.view(0x500_0000, T, 8, 0);
            p.all_dirty(0x100_0000, 2 * T);
            p.all_dirty(0x500_0000, T);
            let mut out = p.take_dirty_in(&mut os, |_| true, |_| true);
            out.sort();
            assert_eq!(out.len(), 3);
            assert_eq!(os.readonly.len(), 5, "runs {runs_on}: every address guarded");
            assert_eq!(p.guards, 3);
            assert!(p.dirty.is_empty());
            if runs_on {
                assert_eq!(os.calls, 3, "one call for each run of adjacent addresses");
            } else {
                assert_eq!(os.calls, 5);
            }
        }
        super::super::harvest::levers::TEST.with(|c| c.set(None));
    }

    #[test]
    fn a_write_through_one_alias_dirties_the_page_at_every_address() {
        let (mut p, mut os) = (Physical::default(), Fake::default());
        p.view(0x100_0000, 2 * T, 7, 0);
        p.view(0x200_0000, T, 7, T as u64); // second page again
        let all = |_| true;
        let first = p.take_dirty(&mut os, all);
        assert_eq!(first.len(), 2);
        assert!(os.readonly.contains(&(0x100_0000 + T)) && os.readonly.contains(&0x200_0000));
        assert!(p.take_dirty(&mut os, all).is_empty(), "clean once guarded");
        // Write through the second alias.
        assert!(p.write_fault(0x200_0000 + 12, &mut os));
        assert!(!os.readonly.contains(&(0x100_0000 + T)), "every address opened");
        let d = p.take_dirty(&mut os, all);
        assert_eq!(d.len(), 1);
        let mut addrs = d[0].1.clone();
        addrs.sort();
        assert_eq!(addrs, vec![0x100_0000 + T, 0x200_0000]);
        assert!(p.write_fault(0x100_0000 + 5, &mut os), "the first page is still guarded: its write is taken");
        assert!(!p.write_fault(0x100_0000 + 6, &mut os), "and open after it: not ours any more");
        assert!(!p.write_fault(0x900_0000, &mut os), "no view there");
    }

    #[test]
    fn a_remap_hands_the_new_address_its_page_whole() {
        let (mut p, mut os) = (Physical::default(), Fake::default());
        p.view(0x100_0000, T, 1, 0);
        p.take_dirty(&mut os, |_| true);
        // The title maps another page at the same address.
        p.unmapping(0x100_0000, T);
        p.view(0x100_0000, T, 2, 0);
        let d = p.take_dirty(&mut os, |_| true);
        assert_eq!(d, vec![((2, 0), vec![0x100_0000])]);
        // A guarded page shown anew at a second address.
        p.view(0x300_0000, T, 2, 0);
        assert!(!p.is_guarded((2, 0)));
        let d = p.take_dirty(&mut os, |_| true);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].1.len(), 2);
    }

    #[test]
    fn the_kernel_keeps_a_page_open_until_it_is_done() {
        let (mut p, mut os) = (Physical::default(), Fake::default());
        p.view(0x100_0000, T, 1, 0);
        p.take_dirty(&mut os, |_| true);
        p.kernel_begin(0x100_0000 + 100, 50, &mut os);
        assert!(!os.readonly.contains(&0x100_0000));
        assert_eq!(p.take_dirty(&mut os, |_| true).len(), 1);
        assert!(!os.readonly.contains(&0x100_0000), "not guarded while the kernel writes");
        assert_eq!(p.dirty_count(), 1, "stays dirty");
        p.kernel_end(0x100_0000 + 100, 50);
        assert_eq!(p.take_dirty(&mut os, |_| true).len(), 1);
        assert!(os.readonly.contains(&0x100_0000));
        assert_eq!(p.dirty_count(), 0);
    }

    #[test]
    fn a_page_that_cannot_be_guarded_stays_dirty() {
        let (mut p, mut os) = (Physical::default(), Fake::default());
        p.view(0x100_0000, T, 1, 0);
        p.view(0x400_0000, T, 1, 0);
        os.refuse.insert(0x400_0000);
        assert_eq!(p.take_dirty(&mut os, |_| true).len(), 1);
        assert!(!os.readonly.contains(&0x100_0000), "none read-only if one cannot be");
        assert_eq!(p.dirty_count(), 1);
    }

    #[test]
    fn unmapping_part_of_a_view_keeps_the_rest() {
        let (mut p, mut os) = (Physical::default(), Fake::default());
        p.view(0x100_0000, 4 * T, 3, 0);
        p.take_dirty(&mut os, |_| true);
        p.unmapping(0x100_0000 + T, T);
        assert_eq!(p.page_at(0x100_0000 + 2 * T), Some((3, 2 * T as u64)));
        assert_eq!(p.page_at(0x100_0000 + T), None);
        assert_eq!(p.page_at(0x100_0000), Some((3, 0)));
        assert!(p.aliases((3, T as u64)).is_empty());
    }

    #[test]
    fn a_page_no_mirror_tile_holds_is_left_alone() {
        let (mut p, mut os) = (Physical::default(), Fake::default());
        p.view(0x100_0000, T, 1, 0);
        assert!(p.take_dirty(&mut os, |_| false).is_empty());
        assert!(os.readonly.is_empty(), "not guarded");
        assert_eq!(p.dirty_count(), 0);
        p.all_dirty(0x100_0000, T);
        assert_eq!(p.take_dirty(&mut os, |_| true).len(), 1, "a bind brings it back");
    }

    #[test]
    fn a_clean_page_at_one_address_seals_and_the_fetch_guards_it_again() {
        let (mut p, mut os) = (Physical::default(), Fake::default());
        p.view(0x100_0000, T, 1, 0);
        p.view(0x200_0000, T, 2, 0);
        p.view(0x300_0000, T, 2, 0);
        let all = |_| true;
        assert_eq!(p.seal((1, 0), 0x100_0000, &mut os, all), Err(NoSeal::Busy), "dirty: never harvested");
        p.take_dirty(&mut os, |_| true);
        assert_eq!(p.seal((2, 0), 0x200_0000, &mut os, all), Err(NoSeal::Alias), "two mirror tiles show it");
        // Shown at two addresses, one of them a mirror tile: sealed at both.
        assert_eq!(p.seal((2, 0), 0x200_0000, &mut os, |a| a == 0x200_0000), Ok(2));
        assert!(os.noaccess.contains(&0x200_0000) && os.noaccess.contains(&0x300_0000));
        assert_eq!(p.sealed_tile_at(0x300_0000 + 5), Some(0x200_0000), "a fault at the other address finds the card tile");
        assert_eq!(p.unseal_open((2, 0), &mut os), Some(0x200_0000));
        assert!(!os.noaccess.contains(&0x300_0000), "opened at every address");
        p.fetched((2, 0));
        assert_eq!(p.take_dirty(&mut os, |_| true).len(), 1, "fetched: dirty, guarded again by the harvest");
        assert_eq!(p.seal((1, 0), 0x100_0000, &mut os, all), Ok(1));
        assert!(os.noaccess.contains(&0x100_0000) && p.is_sealed((1, 0)) && !p.is_guarded((1, 0)));
        // A bind marks it dirty: the harvest leaves it sealed and no-access.
        p.all_dirty(0x100_0000, T);
        assert!(p.take_dirty(&mut os, |_| true).is_empty());
        assert!(os.noaccess.contains(&0x100_0000) && p.sealed_skipped == 1);
        // The fetch: open, (store), guarded and clean again.
        assert_eq!(p.unseal_open((1, 0), &mut os), Some(0x100_0000));
        assert!(!os.noaccess.contains(&0x100_0000) && !os.readonly.contains(&0x100_0000));
        p.fetched((1, 0));
        assert!(!os.readonly.contains(&0x100_0000) && !p.is_guarded((1, 0)) && !p.is_sealed((1, 0)));
        assert_eq!(p.dirty_count(), 1, "open and dirty: the next harvest guards it");
        // Sealed again, then unmapped without a fetch: counted as lost.
        p.take_dirty(&mut os, |_| true);
        assert_eq!(p.seal((1, 0), 0x100_0000, &mut os, all), Ok(1));
        p.unmapping(0x100_0000, T);
        assert!(!p.open_lost(&mut os), "no other address to open");
        assert_eq!((p.sealed_lost, p.sealed_count()), (1, 0));
    }

    /// P (2.8k): the aliased set follows seals, views, unmappings and
    /// fetches (each change also checks it against the per-address test in
    /// debug builds).
    #[test]
    fn the_aliased_set_holds_the_addresses_of_pages_sealed_elsewhere() {
        let (mut p, mut os) = (Physical::default(), Fake::default());
        let n = p.aliased_handle();
        let set = |p: &Physical| {
            let mut v: Vec<usize> = p.sealed_elsewhere().into_iter().collect();
            v.sort();
            v
        };
        p.view(0x100_0000, T, 1, 0);
        p.view(0x200_0000, T, 1, 0);
        p.view(0x300_0000, 2 * T, 1, 0); // page (1, 0) and (1, T)
        p.take_dirty(&mut os, |_| true);
        assert!(set(&p).is_empty());
        assert_eq!(p.seal((1, 0), 0x100_0000, &mut os, |a| a == 0x100_0000), Ok(3));
        assert_eq!(set(&p), vec![0x200_0000, 0x300_0000]);
        assert_eq!(n.load(std::sync::atomic::Ordering::Relaxed), 2);
        // Another view over one alias: that address shows another page now.
        p.view(0x200_0000, T, 5, 0);
        assert_eq!(set(&p), vec![0x300_0000]);
        // A new alias of a sealed page: the view drops the seal (counted lost).
        p.view(0x400_0000, T, 1, 0);
        assert!(set(&p).is_empty() && !p.is_sealed((1, 0)));
        p.take_dirty(&mut os, |_| true);
        assert_eq!(p.seal((1, 0), 0x100_0000, &mut os, |a| a == 0x100_0000), Ok(3));
        assert_eq!(set(&p), vec![0x300_0000, 0x400_0000]);
        // Unmapping an alias drops it alone.
        p.unmapping(0x400_0000, T);
        assert_eq!(set(&p), vec![0x300_0000]);
        // Unmapping part of a view keeps the rest's addresses.
        p.unmapping(0x300_0000 + T, T);
        assert_eq!(set(&p), vec![0x300_0000]);
        // The fetch unseals: nothing left.
        assert_eq!(p.unseal_open((1, 0), &mut os), Some(0x100_0000));
        assert_eq!(set(&p), vec![0x300_0000], "open but sealed until the fetch's end");
        p.fetched((1, 0));
        assert!(set(&p).is_empty());
        assert_eq!(n.load(std::sync::atomic::Ordering::Relaxed), 0);
        // The card tile's address goes without a fetch: the seal and its aliases go.
        p.take_dirty(&mut os, |_| true);
        assert_eq!(p.seal((1, 0), 0x100_0000, &mut os, |a| a == 0x100_0000), Ok(2));
        assert_eq!(set(&p), vec![0x300_0000]);
        p.unmapping(0x100_0000, T);
        assert!(set(&p).is_empty());
        // A section gone.
        p.view(0x500_0000, T, 9, 0);
        p.view(0x600_0000, T, 9, 0);
        p.take_dirty(&mut os, |_| true);
        assert_eq!(p.seal((9, 0), 0x500_0000, &mut os, |a| a == 0x500_0000), Ok(2));
        assert_eq!(set(&p), vec![0x600_0000]);
        p.section_gone(9);
        assert!(set(&p).is_empty());
    }

    #[test]
    fn only_wanted_addresses_are_handed_out() {
        let (mut p, mut os) = (Physical::default(), Fake::default());
        p.view(0x100_0000, T, 1, 0);
        p.view(0x200_0000, T, 1, 0);
        let d = p.take_dirty(&mut os, |a| a == 0x200_0000);
        assert_eq!(d, vec![((1, 0), vec![0x200_0000])]);
        assert!(os.readonly.contains(&0x100_0000), "guarded at every address all the same");
    }

    /// The read scope (`memory::scope`): a page no address of which the
    /// harvest takes stays dirty and open; once one is taken, the page goes
    /// out with every bound address that shows it (staleness per address).
    #[test]
    fn a_scoped_take_leaves_other_pages_dirty_and_open() {
        let (mut p, mut os) = (Physical::default(), Fake::default());
        p.view(0x100_0000, T, 1, 0);
        p.view(0x200_0000, T, 1, 0); // page (1, 0) at two addresses
        p.view(0x300_0000, T, 2, 0); // page (2, 0)
        let d = p.take_dirty_in(&mut os, |_| true, |a| a == 0x300_0000);
        assert_eq!(d, vec![((2, 0), vec![0x300_0000])]);
        assert!(!os.readonly.contains(&0x100_0000) && !os.readonly.contains(&0x200_0000), "not guarded: no fault for nothing");
        assert_eq!(p.dirty_count(), 1, "page (1, 0) stays dirty");
        assert!(p.take_dirty_in(&mut os, |_| true, |a| a == 0x300_0000).is_empty(), "still not wanted, still not taken");
        let mut d = p.take_dirty_in(&mut os, |_| true, |a| a == 0x200_0000);
        d[0].1.sort();
        assert_eq!(d, vec![((1, 0), vec![0x100_0000, 0x200_0000])], "taken for one address, out at both");
        assert!(os.readonly.contains(&0x100_0000) && os.readonly.contains(&0x200_0000));
        assert_eq!(p.dirty_count(), 0);
        // A sealed page marked dirty (a bind) leaves the dirty set whatever the harvest wants.
        assert_eq!(p.seal((2, 0), 0x300_0000, &mut os, |_| true), Ok(1));
        p.all_dirty(0x300_0000, T);
        assert!(p.take_dirty_in(&mut os, |_| true, |_| false).is_empty());
        assert_eq!(p.dirty_count(), 0, "never sealed and dirty at once");
    }
}
