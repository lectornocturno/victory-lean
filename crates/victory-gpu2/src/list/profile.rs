//! Card profile (diagnostics only, a measurement branch;
//! `VICTORY_CARD_PROFILE=N`): where the card's time goes inside the title's
//! translated lists. In the pieces translated during every N-th frame, a
//! card timestamp is written wherever the kind of call or the title's
//! pipeline changes, plus one where the list is made and one before it is
//! closed, so the stamps tile the whole list. A segment's time (from its
//! stamp to the next) goes to its label: the kind and the pipeline's name.
//!
//! Stamps come in blocks of [`BLOCK`] from one query heap used as a ring; a
//! block is not used again for [`REUSE_S`] seconds. A piece's stamps are
//! read [`READ_S`] seconds after it was translated (from the mapped readback
//! buffer, zeroed when the block was taken: a list not sent by then reads 0
//! and is left out, counted). Running totals are printed about every 10 s
//! on the `cardprofile:` lines, per sampled frame.
//!
//! Not in it: lists of our own (harvest work, clamps), a kept recording's
//! later runs (its stamps are read once), time between lists.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

const BLOCK: u32 = 64;
const BLOCKS: u32 = 4096;
const REUSE_S: u64 = 6;
const READ_S: u64 = 2;

pub(crate) const SETUP: u8 = 0;
pub(crate) const DRAW: u8 = 1;
pub(crate) const DISPATCH: u8 = 2;
pub(crate) const MESH: u8 = 3;
pub(crate) const INDIRECT: u8 = 4;
pub(crate) const COPY: u8 = 5;
pub(crate) const CLEAR: u8 = 6;
pub(crate) const RESOLVE: u8 = 7;
pub(crate) const BARRIER: u8 = 8;
pub(crate) const END: u8 = 9;
const KINDS: [&str; 10] = ["setup", "draw", "dispatch", "mesh", "indirect", "copy", "clear", "resolve", "barrier", "end"];

/// No pipeline (the key's second half for calls that use none).
pub(crate) const NONE: u64 = u64::MAX;

struct Prof {
    heap: ID3D12QueryHeap,
    read: ID3D12Resource,
    at: usize,
    frequency: u64,
    cursor: u32,
    taken: Vec<Option<Instant>>,
    pending: VecDeque<Pending>,
    /// Label -> (ticks, segments).
    by_label: HashMap<String, (u64, u64)>,
    by_kind: [(u64, u64); 10],
    frames: HashSet<u64>,
    pieces: u64,
    unread: u64,
    refused: u64,
    said: Instant,
}

// SAFETY: D3D12 objects are free-threaded; `at` is a persistent mapping of
// a readback buffer.
unsafe impl Send for Prof {}

struct Pending {
    /// Stamp indices in list order, one more than `labels`.
    stamps: Vec<u32>,
    labels: Vec<(u8, String)>,
    born: Instant,
    frame: u64,
}

/// Every how many frames a frame is sampled (0: off).
pub(crate) fn every() -> u64 {
    static N: OnceLock<u64> = OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_CARD_PROFILE").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0))
}

fn prof() -> Option<&'static Mutex<Prof>> {
    static P: OnceLock<Option<Mutex<Prof>>> = OnceLock::new();
    P.get_or_init(|| {
        if every() == 0 {
            return None;
        }
        let host = crate::host::host();
        // SAFETY: plain object creation with valid descriptions; the buffer
        // stays mapped (a readback heap).
        let made = unsafe {
            (|| -> windows::core::Result<Prof> {
                let mut heap: Option<ID3D12QueryHeap> = None;
                host.device.CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: BLOCK * BLOCKS, NodeMask: 0 },
                    &mut heap,
                )?;
                let mut read: Option<ID3D12Resource> = None;
                host.device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: 8 * u64::from(BLOCK * BLOCKS),
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut read,
                )?;
                let read = read.ok_or_else(windows::core::Error::empty)?;
                let mut at = std::ptr::null_mut();
                read.Map(0, None, Some(&mut at))?;
                Ok(Prof {
                    heap: heap.ok_or_else(windows::core::Error::empty)?,
                    read,
                    at: at as usize,
                    frequency: crate::memory::card::card().map_or(Ok(1), |c| c.queue().GetTimestampFrequency())?.max(1),
                    cursor: 0,
                    taken: vec![None; BLOCKS as usize],
                    pending: VecDeque::new(),
                    by_label: HashMap::new(),
                    by_kind: [(0, 0); 10],
                    frames: HashSet::new(),
                    pieces: 0,
                    unread: 0,
                    refused: 0,
                    said: Instant::now(),
                })
            })()
        };
        match made {
            Ok(p) => {
                tracing::info!(target: "cardprofile", "cardprofile: on, every {} frames (VICTORY_CARD_PROFILE), frequency {}", every(), p.frequency);
                Some(Mutex::new(p))
            }
            Err(e) => {
                tracing::warn!(error = %e, "cardprofile: not made");
                None
            }
        }
    })
    .as_ref()
}

impl Prof {
    /// A block of stamps (its first index), zeroed in the readback buffer.
    fn block(&mut self) -> Option<u32> {
        let b = self.cursor as usize;
        if self.taken[b].is_some_and(|t| t.elapsed().as_secs() < REUSE_S) {
            self.refused += 1;
            return None;
        }
        self.taken[b] = Some(Instant::now());
        self.cursor = (self.cursor + 1) % BLOCKS;
        let first = b as u32 * BLOCK;
        // SAFETY: inside the mapped buffer; the card wrote this block's last
        // results at least `REUSE_S` ago.
        unsafe { std::ptr::write_bytes((self.at + 8 * first as usize) as *mut u8, 0, 8 * BLOCK as usize) };
        Some(first)
    }

    /// Reads the pieces old enough, and says the totals now and then.
    fn turn(&mut self) {
        while self.pending.front().is_some_and(|p| p.born.elapsed().as_secs() >= READ_S) {
            let p = self.pending.pop_front().expect("looked at");
            // SAFETY: stamp indices lie inside the mapped buffer.
            let t: Vec<u64> = p.stamps.iter().map(|&i| unsafe { ((self.at + 8 * i as usize) as *const u64).read_volatile() }).collect();
            if t.iter().any(|&x| x == 0) {
                self.unread += 1;
                continue;
            }
            self.pieces += 1;
            self.frames.insert(p.frame);
            for (k, (kind, label)) in p.labels.iter().enumerate() {
                let d = t[k + 1].saturating_sub(t[k]);
                if d > self.frequency {
                    continue;
                }
                let e = self.by_label.entry(label.clone()).or_insert((0, 0));
                e.0 += d;
                e.1 += 1;
                let e = &mut self.by_kind[*kind as usize];
                e.0 += d;
                e.1 += 1;
            }
        }
        if self.said.elapsed().as_secs() >= 10 && !self.frames.is_empty() {
            self.said = Instant::now();
            let frames = self.frames.len() as f64;
            let ms = |ticks: u64| ticks as f64 * 1000.0 / self.frequency as f64 / frames;
            let total: u64 = self.by_kind.iter().map(|k| k.0).sum();
            let kinds: Vec<String> = KINDS
                .iter()
                .zip(self.by_kind.iter())
                .filter(|(_, k)| k.1 > 0)
                .map(|(n, k)| format!("{n} {:.2} ms / {:.0} segs", ms(k.0), k.1 as f64 / frames))
                .collect();
            tracing::info!(
                target: "cardprofile",
                "cardprofile: totals: frames {} pieces {} unread {} refused {} | per sampled frame: all {:.2} ms | {}",
                self.frames.len(),
                self.pieces,
                self.unread,
                self.refused,
                ms(total),
                kinds.join(" | ")
            );
            let mut top: Vec<(&String, &(u64, u64))> = self.by_label.iter().collect();
            top.sort_by_key(|(_, v)| std::cmp::Reverse(v.0));
            for chunk in top.iter().take(60).collect::<Vec<_>>().chunks(6) {
                let line: Vec<String> = chunk.iter().map(|(l, v)| format!("{l} = {:.3} ms / {:.1} segs", ms(v.0), v.1 as f64 / frames)).collect();
                tracing::info!(target: "cardprofile", "cardprofile: top: {}", line.join(" ; "));
            }
        }
    }
}

/// The stamps of one piece (host list) being translated.
pub(crate) struct Piece {
    stamps: Vec<u32>,
    keys: Vec<(u8, u64)>,
    /// The block being filled: next index and how many are left in it.
    next: u32,
    left: u32,
    /// Blocks used: (first index, stamps written), for the resolve.
    blocks: Vec<(u32, u32)>,
    frame: u64,
    full: bool,
}

impl Piece {
    /// A piece's stamps, if this frame is sampled (asked when its list is made).
    pub(crate) fn begin() -> Option<Piece> {
        let n = every();
        if n == 0 {
            return None;
        }
        let frame = crate::frame::current();
        if frame % n != 0 {
            return None;
        }
        prof()?;
        Some(Piece { stamps: Vec::new(), keys: Vec::new(), next: 0, left: 0, blocks: Vec::new(), frame, full: false })
    }

    fn stamp(&mut self, list: &ID3D12GraphicsCommandList) -> bool {
        let Some(p) = prof() else { return false };
        let mut p = p.lock().unwrap_or_else(|e| e.into_inner());
        if self.left == 0 {
            match p.block() {
                Some(first) => {
                    self.next = first;
                    self.left = BLOCK;
                    self.blocks.push((first, 0));
                }
                None => {
                    self.full = true;
                    return false;
                }
            }
        }
        // SAFETY: the piece's open list; a stamp index inside the heap.
        unsafe { list.EndQuery(&p.heap, D3D12_QUERY_TYPE_TIMESTAMP, self.next) };
        self.stamps.push(self.next);
        self.next += 1;
        self.left -= 1;
        self.blocks.last_mut().expect("a block is there").1 += 1;
        true
    }

    /// A call of `key` (kind, title pipeline) comes next: a stamp if the
    /// key changed.
    pub(crate) fn mark(&mut self, list: &ID3D12GraphicsCommandList, key: (u8, u64)) {
        if self.full || self.keys.last() == Some(&key) {
            return;
        }
        if self.stamp(list) {
            self.keys.push(key);
        }
    }

    /// The list is about to be closed: the last stamp, the results copied
    /// out, and the piece queued for reading. `name`: a title pipeline's name.
    pub(crate) fn end(mut self, list: &ID3D12GraphicsCommandList, name: impl Fn(u64) -> Option<String>) {
        if self.keys.is_empty() {
            return;
        }
        // The closing stamp must come: one stamp is kept back by `full`
        // only if no block could be taken at all (then there are no keys).
        let closed = self.stamp(list);
        let Some(p) = prof() else { return };
        let mut p = p.lock().unwrap_or_else(|e| e.into_inner());
        for &(first, used) in &self.blocks {
            if used > 0 {
                // SAFETY: the piece's open list; the range lies in the heap
                // and the buffer.
                unsafe { list.ResolveQueryData(&p.heap, D3D12_QUERY_TYPE_TIMESTAMP, first, used, &p.read, 8 * u64::from(first)) };
            }
        }
        if !closed {
            // The last segment has no end: left out.
            self.keys.pop();
        }
        let labels: Vec<(u8, String)> = self
            .keys
            .iter()
            .map(|&(kind, pipeline)| {
                let what = if pipeline == NONE { String::new() } else { name(pipeline).unwrap_or_else(|| "?".into()) };
                (kind, format!("{} [{}]", KINDS[kind as usize], what))
            })
            .collect();
        self.stamps.truncate(labels.len() + 1);
        if !labels.is_empty() {
            p.pending.push_back(Pending { stamps: self.stamps, labels, born: Instant::now(), frame: self.frame });
        }
        p.turn();
    }
}
