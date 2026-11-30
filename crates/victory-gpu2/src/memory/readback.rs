//! The readback list: the only card results copied into title memory.
//!
//! Session 2.2's read trap (and 2.4's view trap) say what the title's CPU
//! reads of the card's writes:
//! - bottom-of-pipe values (frame tokens): the landing stores them with the
//!   CPU (`line::Landing::Value`); nothing to copy;
//! - a few shader-result buffers (the city's three 128 KiB ones, the water
//!   maps): **fixed entries**, named when the buffer is made
//!   ([`buffer`], by 2.5 at creation, never by address), copied mirror →
//!   staging at the end of a batch that writes them and stored by the landing;
//! - the destinations of title copies that land in memory no mirrored
//!   buffer covers: **copy entries**, made per copy at translation
//!   (`Card::record_copy`) and finished by the landing (from staging, or a CPU
//!   copy when the source is not mirrored either, as the old core did).
//!
//! Every byte stored here counts `ReadbackBytes`; nothing else in the core
//! copies card results back (`budget::Counter::CopybackBytes` stays 0).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{Readback, ReadbackIndex, ReadbackKind};

/// Fixed entries there can be; copy entries take the indices above.
const FIXED: u16 = 256;

/// Where a copy entry's bytes come from at the landing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum From {
    /// Readback staging (the card copied the source there).
    Staging(u64),
    /// Title memory (neither side mirrored: a CPU copy, as the old core did).
    Title(u64),
}

#[derive(Clone, Copy)]
struct Entry {
    rb: Readback,
    from: Option<From>,
    /// The staging ring's sequence number of its piece.
    seq: u64,
}

struct Table {
    fixed: Vec<Entry>,
    copies: Vec<Option<Entry>>,
    next: usize,
}

static TABLE: Mutex<Table> = Mutex::new(Table { fixed: Vec::new(), copies: Vec::new(), next: 0 });
static SEQ: AtomicU64 = AtomicU64::new(0);
/// Bytes stored by landings, since the start (the log line).
pub(crate) static BYTES: AtomicU64 = AtomicU64::new(0);

fn table() -> std::sync::MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A shader-result buffer the title's CPU reads, named when it is made: its
/// fixed entry. None if the fixed list is full (logged). shortcut: nothing
/// names them yet; 2.5 does at creation (the city's three 128 KiB buffers:
/// digest section 10; how to know them at creation is 2.5's to find).
pub fn buffer(address: u64, len: u64) -> Option<ReadbackIndex> {
    let mut t = table();
    if let Some(i) = t.fixed.iter().position(|e| e.rb.address == address && e.rb.len == len) {
        return Some(ReadbackIndex(i as u16));
    }
    if t.fixed.len() >= FIXED as usize {
        tracing::warn!(len, "readback list: fixed entries used up");
        return None;
    }
    t.fixed.push(Entry { rb: Readback { address, len, kind: ReadbackKind::Buffer }, from: None, seq: 0 });
    Some(ReadbackIndex(t.fixed.len() as u16 - 1))
}

/// The fixed entries.
pub(crate) fn fixed() -> Vec<Readback> {
    table().fixed.iter().map(|e| e.rb).collect()
}

/// A copy entry for a title copy's destination `[dst, dst + len)`.
pub(crate) fn copy_entry(dst: u64, len: u64, from: From) -> ReadbackIndex {
    let seq = match from {
        From::Staging(_) => SEQ.fetch_add(1, Ordering::Relaxed) + 1,
        From::Title(_) => 0,
    };
    if seq != 0
        && let Some(c) = super::card::card()
    {
        c.readback.lock().unwrap_or_else(|e| e.into_inner()).close(seq);
    }
    let mut t = table();
    let slots = (u16::MAX - FIXED) as usize;
    if t.copies.len() < slots {
        t.copies.resize(slots, None);
    }
    // The next free slot (copies land in order, so this rarely walks).
    let mut i = t.next;
    for _ in 0..slots {
        if t.copies[i].is_none() {
            break;
        }
        i = (i + 1) % slots;
    }
    t.copies[i] = Some(Entry { rb: Readback { address: dst, len, kind: ReadbackKind::CopyDest }, from: Some(from), seq });
    t.next = (i + 1) % slots;
    ReadbackIndex(FIXED + i as u16)
}

/// Entry `index`.
pub(crate) fn entry(index: ReadbackIndex) -> Option<Readback> {
    let t = table();
    if index.0 < FIXED {
        t.fixed.get(index.0 as usize).map(|e| e.rb)
    } else {
        t.copies.get((index.0 - FIXED) as usize).copied().flatten().map(|e| e.rb)
    }
}

/// A fixed entry's card copy went to staging `at`.
pub(crate) fn staged(index: ReadbackIndex, at: u64) {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    if let Some(c) = super::card::card() {
        c.readback.lock().unwrap_or_else(|e| e.into_inner()).close(seq);
    }
    if let Some(e) = table().fixed.get_mut(index.0 as usize) {
        e.from = Some(From::Staging(at));
        e.seq = seq;
    }
}

/// The landing of entry `index` (after its batch's host fence): its bytes
/// are stored into title memory. Copy entries are done with after this.
pub fn land(index: ReadbackIndex) {
    let e = {
        let mut t = table();
        if index.0 < FIXED {
            t.fixed.get(index.0 as usize).copied()
        } else {
            t.copies.get_mut((index.0 - FIXED) as usize).and_then(Option::take)
        }
    };
    let Some(e) = e else { return };
    let (dst, len) = (e.rb.address, e.rb.len);
    let spine = super::spine();
    match e.from {
        Some(From::Staging(at)) => {
            let Some(c) = super::card::card() else { return };
            let bytes = c.staging(at, len);
            store(dst, bytes);
            // The mirror already holds these bytes: "last sent" takes them,
            // so the harvest that sees the store sends nothing.
            spine.landed_bytes(dst, bytes);
            c.readback.lock().unwrap_or_else(|e| e.into_inner()).landed(e.seq);
        }
        Some(From::Title(src)) => {
            let mut buf = vec![0u8; len as usize];
            super::read_title(src, &mut buf);
            store(dst, &buf);
        }
        None => return,
    }
    BYTES.fetch_add(len, Ordering::Relaxed);
}

/// Stores `bytes` at title address `at` (a CPU store, as the title's own:
/// write watching and the guards see it).
fn store(at: u64, bytes: &[u8]) {
    super::write_title(at, bytes);
}
