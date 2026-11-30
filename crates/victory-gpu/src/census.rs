//! Census (diagnostics only, `VICTORY_CENSUS=1`): what is written where, per
//! frame. The title's writes the kernel's write watch reports (the askings),
//! those of guarded blocks, what the card puts into title memory, the
//! title's value writes and the runtime's remappings, as counts and sets of
//! 64 KiB pages, with one line a second ([`line`]) for a script to parse
//! (`scripts/p2/census.py`).
//!
//! The hooks only observe. Off, each is one relaxed load. They take the
//! census's own mutex and nothing else (some run under the runtime's
//! remapping lock or the guards' lock): all resolution against other
//! modules' registries is done by [`line`] on the presenter thread. Every
//! buffer is bounded ([`CAP`]); what does not fit is counted in `dropped`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::{LazyLock, Mutex, MutexGuard, OnceLock};

use crate::watch::PAGE;

/// The kernel's page.
const KP: usize = 4096;
/// The most entries of a list or a set of 64 KiB pages.
const CAP: usize = 1 << 20;
/// The most entries of the set of 4 KiB pages.
const CAP_KP: usize = 1 << 22;
/// The most 4 KiB pages the unasked scan remembers.
const CAP_SCAN: usize = 1 << 22;

/// Whose result went into title memory.
#[derive(Clone, Copy)]
pub(crate) enum CardKind {
    CopyBack,
    InPlace,
    Land,
    CardMerge,
    Other,
    Value,
}

const KINDS: [(&str, CardKind); 6] = [
    ("copyback", CardKind::CopyBack),
    ("inplace", CardKind::InPlace),
    ("land", CardKind::Land),
    ("cardmerge", CardKind::CardMerge),
    ("other", CardKind::Other),
    ("value", CardKind::Value),
];

/// 0: not looked at yet, 1: off, 2: on.
static STATE: AtomicU8 = AtomicU8::new(0);
/// Entries dropped for want of room, in all.
static DROPPED: AtomicU64 = AtomicU64::new(0);

#[inline]
fn on() -> bool {
    match STATE.load(Relaxed) {
        2 => true,
        1 => false,
        _ => init(),
    }
}

#[cold]
fn init() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    let on = *ENV.get_or_init(|| std::env::var("VICTORY_CENSUS").is_ok_and(|v| v == "1"));
    STATE.store(if on { 2 } else { 1 }, Relaxed);
    on
}

fn dropped(n: u64) {
    if n != 0 {
        DROPPED.fetch_add(n, Relaxed);
    }
}

/// What one second (one report) holds.
#[derive(Default)]
struct Window {
    frames: u64,
    asks: u64,
    asks_max: u64,
    found_kp: u64,
    found_pg: u64,
    dist_sum: u64,
    dist_max: u64,
    subs: u64,
    sub_sum: u64,
    sub_max: u64,
    guard: u64,
    card_bytes: [u64; KINDS.len()],
    /// 64 KiB pages the CPU wrote (found by askings, guard faults).
    cpu: HashSet<usize>,
    card_kp: HashSet<usize>,
    card_pg: HashSet<usize>,
    /// 4 KiB pages the askings found written (watched memory only).
    cpu_kp: HashSet<usize>,
    /// 64 KiB blocks guard faults opened (view memory: no 4 KiB detail).
    guard_pg: HashSet<usize>,
    /// Per frame: 4 KiB pages both the CPU and the card wrote that frame, summed.
    both_kp_frames: u64,
    values: u64,
    value_writes: Vec<(usize, usize)>,
    remaps: Vec<(usize, usize, bool)>,
}

#[derive(Default)]
struct Census {
    window: Window,
    /// This frame's askings and the 64 KiB pages they found.
    frame_asks: u64,
    frame_set: HashSet<usize>,
    /// This frame's 4 KiB pages the askings found, and card results.
    frame_cpu_kp: HashSet<usize>,
    frame_card_kp: HashSet<usize>,
    /// Since the start: 4 KiB pages (watched) and 64 KiB blocks (views)
    /// both the CPU and the card wrote within one window (what an in-place
    /// move "once" would collect).
    ever_both_kp: HashSet<usize>,
    ever_both_view_pg: HashSet<usize>,
}

static CENSUS: LazyLock<Mutex<Census>> = LazyLock::new(Mutex::default);

fn census() -> MutexGuard<'static, Census> {
    CENSUS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Adds `v` to a bounded set; whether it was dropped.
fn put(set: &mut HashSet<usize>, v: usize, cap: usize) -> bool {
    if set.len() >= cap && !set.contains(&v) {
        return true;
    }
    set.insert(v);
    false
}

thread_local! {
    /// The pages this thread's submission found written so far.
    static SUBMISSION: RefCell<Option<HashSet<usize>>> = const { RefCell::new(None) };
}

/// The kernel was asked about `[first, last)` (64 KiB pages) and reset its
/// bits: it found `pages` (64 KiB page, written 4 KiB parts).
pub(crate) fn asked(_first: usize, _last: usize, pages: &[(usize, u16)]) {
    if !on() {
        return;
    }
    let mut lost = 0;
    let _ = SUBMISSION.try_with(|s| {
        if let Some(set) = s.borrow_mut().as_mut() {
            for &(page, _) in pages {
                lost += u64::from(put(set, page, CAP));
            }
        }
    });
    let mut c = census();
    let c = &mut *c;
    c.frame_asks += 1;
    c.window.asks += 1;
    c.window.found_pg += pages.len() as u64;
    for &(page, parts) in pages {
        c.window.found_kp += u64::from(parts.count_ones());
        lost += u64::from(put(&mut c.frame_set, page, CAP));
        lost += u64::from(put(&mut c.window.cpu, page, CAP));
        for bit in 0..16 {
            if parts & (1 << bit) != 0 {
                let kp = page * (PAGE / KP) + bit;
                lost += u64::from(put(&mut c.window.cpu_kp, kp, CAP_KP));
                lost += u64::from(put(&mut c.frame_cpu_kp, kp, CAP_KP));
            }
        }
    }
    dropped(lost);
}

/// A write fault opened the guarded block (64 KiB index).
pub(crate) fn guard_opened(block: usize) {
    if !on() {
        return;
    }
    let mut c = census();
    let c = &mut *c;
    c.window.guard += 1;
    let lost = u64::from(put(&mut c.frame_set, block, CAP))
        + u64::from(put(&mut c.window.cpu, block, CAP))
        + u64::from(put(&mut c.window.guard_pg, block, CAP));
    dropped(lost);
}

/// A submission is being prepared on this thread.
pub(crate) fn submission_begins() {
    if !on() {
        return;
    }
    let _ = SUBMISSION.try_with(|s| *s.borrow_mut() = Some(HashSet::new()));
}

/// The submission on this thread is done.
pub(crate) fn submission_ends() {
    if !on() {
        return;
    }
    let Ok(Some(set)) = SUBMISSION.try_with(|s| s.borrow_mut().take()) else {
        return;
    };
    let n = set.len() as u64;
    let mut c = census();
    c.window.subs += 1;
    c.window.sub_sum += n;
    c.window.sub_max = c.window.sub_max.max(n);
}

/// The title presents: a frame is done.
pub(crate) fn frame() {
    if !on() {
        return;
    }
    let mut c = census();
    let c = &mut *c;
    let n = c.frame_set.len() as u64;
    c.window.frames += 1;
    c.window.dist_sum += n;
    c.window.dist_max = c.window.dist_max.max(n);
    c.window.asks_max = c.window.asks_max.max(c.frame_asks);
    c.frame_asks = 0;
    c.frame_set.clear();
    let both = c.frame_cpu_kp.intersection(&c.frame_card_kp).count() as u64;
    c.window.both_kp_frames += both;
    c.frame_cpu_kp.clear();
    c.frame_card_kp.clear();
}

/// Card results went into title memory `[at, at + len)`.
pub(crate) fn card_wrote(kind: CardKind, at: usize, len: usize) {
    {
        use crate::readtrap::Kind as K;
        let k = match kind {
            CardKind::CopyBack => K::CopyBack,
            CardKind::InPlace => K::InPlace,
            CardKind::Land | CardKind::CardMerge => K::CardMerge,
            CardKind::Value => K::Value,
            CardKind::Other => K::Other,
        };
        crate::readtrap::card_wrote(k, at, len);
    }
    if !on() {
        return;
    }
    let mut c = census();
    let c = &mut *c;
    note_card(&mut c.window, kind, at, len);
    note_frame_card(&mut c.frame_card_kp, at, len);
}

fn note_frame_card(set: &mut HashSet<usize>, at: usize, len: usize) {
    let end = at.saturating_add(len);
    for kp in at / KP..end.div_ceil(KP) {
        if put(set, kp, CAP_KP) {
            dropped(1);
            break;
        }
    }
}

fn note_card(w: &mut Window, kind: CardKind, at: usize, len: usize) {
    if len == 0 {
        return;
    }
    w.card_bytes[kind as usize] += len as u64;
    let end = at.saturating_add(len);
    let mut lost = 0;
    for kp in at / KP..end.div_ceil(KP) {
        if put(&mut w.card_kp, kp, CAP_KP) {
            // The rest of a stretch this big would be as little use.
            lost += 1;
            break;
        }
    }
    for pg in at / PAGE..end.div_ceil(PAGE) {
        if put(&mut w.card_pg, pg, CAP) {
            lost += 1;
            break;
        }
    }
    dropped(lost);
}

/// A bottom-of-pipe write of `bytes` went to `at` (title memory).
pub(crate) fn value_written(at: usize, bytes: usize) {
    crate::readtrap::card_wrote(crate::readtrap::Kind::Value, at, bytes);
    if !on() {
        return;
    }
    let mut c = census();
    let c = &mut *c;
    note_frame_card(&mut c.frame_card_kp, at, bytes);
    let w = &mut c.window;
    w.values += 1;
    note_card(w, CardKind::Value, at, bytes);
    if w.value_writes.len() < CAP {
        w.value_writes.push((at, bytes));
    } else {
        dropped(1);
    }
}

/// The runtime mapped (`mapped`) or is about to unmap title memory.
pub(crate) fn remapped(at: usize, len: usize, mapped: bool) {
    if !on() {
        return;
    }
    let mut c = census();
    if c.window.remaps.len() < CAP {
        c.window.remaps.push((at, len, mapped));
    } else {
        dropped(1);
    }
}

/// Sorted, merged `[start, end)` ranges.
fn merged(mut v: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    v.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(v.len());
    for (a, b) in v {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Bytes of `[at, at + len)` that lie in the merged ranges `m`.
fn overlap(m: &[(u64, u64)], at: u64, len: u64) -> u64 {
    let end = at.saturating_add(len);
    let mut n = 0;
    for &(a, b) in &m[m.partition_point(|e| e.1 <= at)..] {
        if a >= end {
            break;
        }
        n += b.min(end) - a.max(at);
    }
    n
}

/// 4 KiB pages (addresses) the kernel reported written at the last scan.
static PREVIOUS: LazyLock<Mutex<HashSet<usize>>> = LazyLock::new(Mutex::default);

/// The 4 KiB pages of `ranges` written since the kernel last reset them,
/// asked without resetting. Returns the pages (up to [`CAP_SCAN`]), how many
/// were found, and the bytes of ranges that are not write-watched.
fn scan(ranges: &[(u64, u64)]) -> (HashSet<usize>, u64, u64) {
    use windows_sys::Win32::System::Memory::GetWriteWatch;
    const CHUNK: usize = 1 << 30;
    let mut set = HashSet::new();
    let (mut found, mut unwatched) = (0u64, 0u64);
    let mut buf: Vec<usize> = vec![0; CHUNK / KP];
    for &(a, b) in ranges {
        let mut from = a as usize;
        while from < b as usize {
            let len = (b as usize - from).min(CHUNK);
            let mut count = len / KP;
            let mut granularity = 0;
            // SAFETY: the buffer holds `count` entries; flags 0 never reset.
            let failed = unsafe {
                GetWriteWatch(0, from as *const _, len, buf.as_mut_ptr().cast(), &mut count, &mut granularity)
            } != 0;
            if failed {
                unwatched += len as u64;
            } else {
                found += count as u64;
                for &at in &buf[..count] {
                    if set.len() < CAP_SCAN {
                        set.insert(at / KP);
                    } else {
                        dropped(1);
                    }
                }
            }
            from += len;
        }
    }
    (set, found, unwatched)
}

/// The once-a-second line (presenter thread). Call it before
/// `copystat::log`.
pub(crate) fn line(frames: f64) {
    if !on() {
        return;
    }
    let (w, ever_kp, ever_view) = {
        let mut c = census();
        let c = &mut *c;
        let w = std::mem::take(&mut c.window);
        for &kp in w.cpu_kp.intersection(&w.card_kp) {
            put(&mut c.ever_both_kp, kp, CAP_KP);
        }
        for &pg in w.guard_pg.intersection(&w.card_pg) {
            put(&mut c.ever_both_view_pg, pg, CAP);
        }
        (w, c.ever_both_kp.clone(), c.ever_both_view_pg.clone())
    };
    let n = if w.frames > 0 { w.frames as f64 } else { frames.max(1.0) };

    // Title buffers: all, and those with a host copy.
    let ext = crate::shadow::census_extents();
    let align = |&(a, b, _): &(u64, u64, bool)| (a & !(KP as u64 - 1), b.next_multiple_of(KP as u64));
    let all = merged(ext.iter().map(align).collect());
    let copies = merged(ext.iter().filter(|e| e.2).map(align).collect());
    let mb = |b: u64| b as f64 / 1e6;
    let sum = |m: &[(u64, u64)]| m.iter().map(|e| e.1 - e.0).sum::<u64>();

    let (mut remap, mut remap_buf, mut remap_view) = (0u64, 0u64, 0u64);
    for &(at, len, _) in &w.remaps {
        remap += (len / PAGE) as u64;
        remap_buf += overlap(&all, at as u64, len as u64) / PAGE as u64;
        remap_view += overlap(&copies, at as u64, len as u64) / PAGE as u64;
    }

    let addrs: HashSet<usize> = w.value_writes.iter().map(|v| v.0).collect();
    let (mut val_buf, mut val_inplace) = (0u64, 0u64);
    let mut val_pg = HashSet::new();
    let mut seen = HashSet::new();
    for &(at, bytes) in &w.value_writes {
        val_pg.insert(at / PAGE);
        if !seen.insert(at) {
            continue;
        }
        val_buf += u64::from(crate::shadow::peek(at as u64, bytes as u64).is_some());
        val_inplace += u64::from(crate::inplace::shown_bytes(at, bytes).is_some_and(|b| b > 0));
    }

    let both = w.cpu.intersection(&w.card_pg).count();
    let both_kp = w.cpu_kp.intersection(&w.card_kp).count();
    let both_view = w.guard_pg.intersection(&w.card_pg).count();
    // Title buffers holding a page of the in-place set (since the start):
    // an in-place move covers whole views, so this is its real extent.
    let held = {
        let mut kps: Vec<u64> = ever_kp.iter().map(|&k| (k * KP) as u64).collect();
        kps.extend(ever_view.iter().map(|&p| (p * PAGE) as u64));
        kps.sort_unstable();
        let mut hit = Vec::new();
        for &(a, b, _) in &ext {
            let i = kps.partition_point(|&k| k + (KP as u64) <= a);
            if i < kps.len() && kps[i] < b {
                hit.push((a, b));
            }
        }
        sum(&merged(hit))
    };

    let started = std::time::Instant::now();
    let (now, scan_dirty, unwatched) = scan(&all);
    let scan_ms = started.elapsed().as_secs_f64() * 1e3;
    let new = {
        let mut before = PREVIOUS.lock().unwrap_or_else(|e| e.into_inner());
        let new = now.iter().filter(|p| !before.contains(p)).count();
        *before = now;
        new
    };

    let per = |v: u64| v as f64 / n;
    let mut s = format!(
        "census: frames={:.0} subs={:.1} asks={:.1} asks_max={} found_kp={:.1} found_pg={:.1} \
         dist_pg={:.1} dist_pg_max={} sub_pg={:.1} sub_pg_max={} guard={:.1} card_kp={:.1} card_pg={:.1}",
        n,
        per(w.subs),
        per(w.asks),
        w.asks_max,
        per(w.found_kp),
        per(w.found_pg),
        per(w.dist_sum),
        w.dist_max,
        if w.subs > 0 { w.sub_sum as f64 / w.subs as f64 } else { 0.0 },
        w.sub_max,
        per(w.guard),
        per(w.card_kp.len() as u64),
        per(w.card_pg.len() as u64),
    );
    for (name, kind) in KINDS {
        s += &format!(" card_mb_{name}={:.1}", mb(w.card_bytes[kind as usize]) / n);
    }
    s += &format!(
        " both_pg={:.1} both_pg_win={both} cpu_pg_win={} card_pg_win={} remap_pg={:.1} remap_buf_pg={:.1} \
         remap_view_pg={:.1} val={:.1} val_addr={} val_buf={val_buf} val_inplace={val_inplace} val_pg={} \
         dropped={} scan_dirty_kp={scan_dirty} scan_dirty_mb={:.1} unwatched_mb={:.1} scan_new_kp={:.1} \
         scan_ms={scan_ms:.1} ext_mb={:.1} ext_copy_mb={:.1} both_kp_frame={:.1} both_kp_win={both_kp} \
         cpu_kp_win={} card_kp_win={} both_view_pg_win={both_view} guard_pg_win={} ever_both_kp={} \
         ever_both_view_pg={} ever_both_mb={:.1} ever_held_mb={:.1}",
        both as f64 / n,
        w.cpu.len(),
        w.card_pg.len(),
        per(remap),
        per(remap_buf),
        per(remap_view),
        per(w.values),
        addrs.len(),
        val_pg.len(),
        DROPPED.load(Relaxed),
        mb(scan_dirty * KP as u64),
        mb(unwatched),
        new as f64 / n,
        mb(sum(&all)),
        mb(sum(&copies)),
        per(w.both_kp_frames),
        w.cpu_kp.len(),
        w.card_kp.len(),
        w.guard_pg.len(),
        ever_kp.len(),
        ever_view.len(),
        mb(ever_kp.len() as u64 * KP as u64 + ever_view.len() as u64 * PAGE as u64),
        mb(held),
    );
    tracing::info!("{s}");
}
