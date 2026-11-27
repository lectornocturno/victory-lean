//! The test-only compare (`VICTORY_INPLACE_CHECK=n`, 0 off): every n-th
//! region opened is read by the card on a queue of its own, at its first
//! and last page the title shows, right away and again two seconds later,
//! and compared with what the CPU reads at the title's address just before
//! and just after. A byte the card reads as zero where the CPU read
//! something else both times is a "zero read" (memory that was not what was
//! opened); any other difference a mismatch. Regions whose memory changed
//! meanwhile are skipped; mismatches in regions the card writes are counted
//! apart (the card's own writes race the compare).

use super::place::Placed;
use super::*;
use std::sync::Mutex;
use std::sync::mpsc::{Sender, channel};

pub(super) struct Item {
    buffer: ID3D12Resource,
    at: usize,
    pages: Vec<usize>,
    since: u64,
    written: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// What the title showed at each checked page when it was opened.
    shown: Vec<Option<Vec<backing::Piece>>>,
    view: bool,
    /// Placed again over memory remapped a moment before.
    after: bool,
}

// SAFETY: the buffer is a free-threaded COM object; the rest is data.
unsafe impl Send for Item {}

/// Checked regions, zero reads, mismatches (read-only regions),
/// mismatches (regions the card writes), skipped.
static COUNTS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

fn every() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_INPLACE_CHECK").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

fn sender() -> Option<Sender<(u64, Item)>> {
    static TX: Mutex<Option<Sender<(u64, Item)>>> = Mutex::new(None);
    let mut tx = TX.lock().unwrap_or_else(|e| e.into_inner());
    if tx.is_none() {
        let (send, receive) = channel::<(u64, Item)>();
        let device = crate::host::host()?.device.clone();
        std::thread::Builder::new()
            .name("victory-inplace-check".into())
            .spawn(move || {
                let Ok(mut rig) = Rig::new(&device) else { return };
                let mut later: std::collections::VecDeque<(u64, Item)> = Default::default();
                loop {
                    let next = match later.front() {
                        Some(&(due, _)) => receive.recv_timeout(std::time::Duration::from_millis(due.saturating_sub(crate::host::now_ms()))),
                        None => receive.recv().map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected),
                    };
                    let (round, item) = match next {
                        Ok(got) => got,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            let Some((_, item)) = later.pop_front() else { continue };
                            (1, item)
                        }
                        Err(_) => return,
                    };
                    one(&mut rig, &item);
                    if round == 0 {
                        later.push_back((crate::host::now_ms() + 2000, item));
                    }
                }
            })
            .ok()?;
        *tx = Some(send);
    }
    tx.clone()
}

fn one(rig: &mut Rig, item: &Item) {
    if changed_since(item.since, item.at as u64, (item.pages.last().copied().unwrap_or(0) + K64) as u64) {
        COUNTS[4].fetch_add(1, Ordering::Relaxed);
        return;
    }
    let (mut zeros, mut differ, mut cpu_zero, mut moved, mut bad) = (0usize, 0usize, 0usize, 0usize, 0usize);
    for (k, &page) in item.pages.iter().enumerate() {
        let title = item.at + page;
        // A page that differs is read again once: the title may be writing
        // it while it is compared (a byte written twice between the CPU's
        // two reads, with the card's read between). Only what differs twice
        // counts.
        let mut found = None;
        for _ in 0..2 {
            let mut before = vec![0u8; K64];
            crate::host::copy_mapped(before.as_mut_ptr(), title as *const u8, K64, false);
            let Ok(got) = rig.fetch(&item.buffer, page as u64, K64) else {
                COUNTS[4].fetch_add(1, Ordering::Relaxed);
                return;
            };
            let mut after = vec![0u8; K64];
            crate::host::copy_mapped(after.as_mut_ptr(), title as *const u8, K64, false);
            let (mut z, mut d) = (0usize, 0usize);
            for i in 0..K64 {
                if got[i] != before[i] && got[i] != after[i] {
                    if got[i] == 0 { z += 1 } else { d += 1 }
                }
            }
            found = (z + d > 0).then_some((z, d, before.iter().filter(|&&b| b == 0).count()));
            if found.is_none() {
                break;
            }
            COUNTS[7].fetch_add(1, Ordering::Relaxed);
        }
        if let Some((z, d, cz)) = found {
            zeros += z;
            differ += d;
            bad += 1;
            cpu_zero += cz;
            if item.view && view_pieces(title, K64) != item.shown.get(k).cloned().flatten() {
                moved += 1;
            }
        }
    }
    if changed_since(item.since, item.at as u64, (item.pages.last().copied().unwrap_or(0) + K64) as u64) {
        COUNTS[4].fetch_add(1, Ordering::Relaxed);
        return;
    }
    COUNTS[0].fetch_add(1, Ordering::Relaxed);
    if item.after {
        COUNTS[5].fetch_add(1, Ordering::Relaxed);
        if zeros + differ > 0 {
            COUNTS[6].fetch_add(1, Ordering::Relaxed);
        }
    }
    if zeros > 0 {
        COUNTS[1].fetch_add(1, Ordering::Relaxed);
    }
    if zeros + differ > 0 {
        let written = item.written.load(Ordering::Relaxed);
        COUNTS[if written { 3 } else { 2 }].fetch_add(1, Ordering::Relaxed);
        static TOLD: AtomicU64 = AtomicU64::new(0);
        if TOLD.fetch_add(1, Ordering::Relaxed) < 16 {
            tracing::warn!(zeros, differ, written, view = item.view, bad_pages = bad, cpu_zero, shows_other_pages_now = moved, "title memory in place: the card read other bytes than the CPU");
        }
    }
}

/// A region just opened: checked if it is the n-th.
pub(super) fn queue(placed: &Placed, at: usize, pages: Vec<usize>, view: bool, since: u64, after: bool) {
    let n = every();
    if n == 0 || pages.is_empty() {
        return;
    }
    static SEEN: AtomicU64 = AtomicU64::new(0);
    if !SEEN.fetch_add(1, Ordering::Relaxed).is_multiple_of(n) {
        return;
    }
    // The buffer begins at `at` (a 64 KiB line): page offsets are the
    // same in it and in title memory.
    let shown = pages.iter().map(|&page| if view { view_pieces(at + page, K64) } else { None }).collect();
    let item = Item { buffer: placed.buffer.clone(), at, pages, since, written: placed.held.written_flag(), shown, view, after };
    if let Some(tx) = sender() {
        let _ = tx.send((0, item));
    }
}

pub(super) fn line() -> String {
    if every() == 0 {
        return "check off".to_owned();
    }
    let [n, zeros, ro, rw, skipped, after, after_bad, again] = [0, 1, 2, 3, 4, 5, 6, 7].map(|i| COUNTS[i].load(Ordering::Relaxed));
    format!(
        "check: {n} regions read back, {zeros} with zero reads, {ro} mismatched (read-only), {rw} mismatched (card-written), {skipped} skipped; \
         of those read back {after} placed again right after a remap there, {after_bad} of them mismatched; {again} pages read again after a first difference"
    )
}
