//! Chain probes (session C9, diagnostics builds only, `VICTORY_CHAIN_PROBE=1`):
//! what the hanging compute chain is fed. At translation, every dispatch of
//! the chain (`translate::host::HANG_CHAIN`) keeps its root constants and,
//! for each buffer it reads or writes (root CBV/SRV/UAV, buffer views of its
//! tables), the address, the mirror offset, how far the view reaches before
//! its directory region ends, and the title's bytes then (the first
//! [`SNAP`] bytes). Nothing is added to any list: the card's work and timing
//! are those of a run without probes.
//!
//! When the card is stuck ([`crate::line::landing`]), [`report`] takes the
//! probes of the stuck recordings, copies the same mirror ranges to PC
//! memory on a copy queue of its own (the host queue is the stuck one), and
//! prints, per view, the three copies side by side: title bytes at
//! translation, title bytes now, card bytes now. A count the card holds that
//! the title never wrote names the input and the layer that fed it.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::Interface;

/// Bytes kept and compared per view.
pub(crate) const SNAP: u64 = 1024;
/// Probes kept (~24 chain dispatches a frame: ~150 frames).
const KEPT: usize = 4096;
/// Views kept per dispatch.
const VIEWS: usize = 24;

pub(crate) struct View {
    /// `cbv`, `srv`, `uav` (root) or `t-srv`, `t-uav`, `t-cbv` (table).
    pub kind: &'static str,
    pub slot: u32,
    pub address: u64,
    /// Bytes to the end of its directory region (None: no region holds it).
    pub reach: Option<u64>,
    /// Bytes the view shows by its own description (tables; root views: 0).
    pub bytes: u64,
    /// Mirror offset of `address` (None: not located).
    pub mirror: Option<u64>,
    /// Title bytes at translation (up to [`SNAP`], cut at the region).
    pub title: Vec<u8>,
}

pub(crate) struct Probe {
    pub list: usize,
    pub recording: u64,
    pub index: u32,
    pub program: String,
    pub groups: [u32; 3],
    pub frame: u64,
    pub constants: Vec<u32>,
    pub views: Vec<View>,
}

static PROBES: Mutex<VecDeque<Probe>> = Mutex::new(VecDeque::new());

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_CHAIN_PROBE").is_ok_and(|v| v == "1");
        if on {
            tracing::warn!("chain probe: on (VICTORY_CHAIN_PROBE=1): the chain's inputs are kept for the card-stuck report");
        }
        on
    })
}

/// A view's entry: located in the mirror, its title bytes read now.
pub(crate) fn view(kind: &'static str, slot: u32, address: u64, bytes: u64) -> View {
    let reach = crate::memory::region_rest(address);
    let len = SNAP.min(reach.unwrap_or(0));
    let mirror = (len > 0).then(|| crate::memory::locate(address, len)).flatten().map(|r| r.offset);
    let mut title = vec![0u8; len as usize];
    if !title.is_empty() && !crate::memory::read_title_plain(address, &mut title) {
        title.clear();
    }
    View { kind, slot, address, reach, bytes, mirror, title }
}

pub(crate) fn note(mut p: Probe) {
    p.views.truncate(VIEWS);
    let mut q = PROBES.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() >= KEPT {
        q.pop_front();
    }
    q.push_back(p);
}

/// Said by the card-stuck report: the probes of `recordings`, compared with
/// the card's bytes, on a thread of its own (the copy waits for the card).
pub(crate) fn report(recordings: Vec<(usize, u64)>) {
    if !on() {
        return;
    }
    let _ = std::thread::Builder::new().name("chain-probe".into()).spawn(move || {
        if let Err(e) = say(&recordings) {
            tracing::error!("chain probe: {e}");
        }
    });
}

fn say(recordings: &[(usize, u64)]) -> Result<(), String> {
    // The probes of the stuck recordings (latest translation of each; a
    // recording sent again keeps its translation).
    let probes: Vec<(u64, u32, String, [u32; 3], u64, Vec<u32>, Vec<(&'static str, u32, u64, Option<u64>, u64, Option<u64>, Vec<u8>)>)> = {
        let q = PROBES.lock().unwrap_or_else(|e| e.into_inner());
        q.iter()
            .filter(|p| recordings.contains(&(p.list, p.recording)))
            .map(|p| {
                let views = p.views.iter().map(|v| (v.kind, v.slot, v.address, v.reach, v.bytes, v.mirror, v.title.clone())).collect();
                (p.recording, p.index, p.program.clone(), p.groups, p.frame, p.constants.clone(), views)
            })
            .collect()
    };
    tracing::error!(recordings = ?recordings, probes = probes.len(), "chain probe: the stuck recordings' chain dispatches follow");
    if probes.is_empty() {
        return Ok(());
    }
    // One read of every located range.
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    // Located again now: a view whose tiles moved or went since translation
    // is read where it is now, and flagged.
    let mut probes = probes;
    let mut moved = 0;
    for (.., views) in probes.iter_mut() {
        for v in views.iter_mut() {
            let len = SNAP.min(v.3.unwrap_or(0));
            let now = (len > 0).then(|| crate::memory::locate(v.2, len)).flatten().map(|r| r.offset);
            if now != v.5 {
                moved += 1;
                v.5 = now;
            }
        }
    }
    if moved != 0 {
        tracing::error!(moved, "chain probe: views whose mirror place changed since translation (read where they are now)");
    }
    for (.., views) in &probes {
        for v in views {
            if let Some(m) = v.5 {
                let len = SNAP.min(v.3.unwrap_or(0));
                if len > 0 && !ranges.contains(&(m, len)) {
                    ranges.push((m, len));
                }
            }
        }
    }
    let card = read_mirror(&ranges);
    let card = match card {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::error!("chain probe: the card's bytes could not be read ({e}); title bytes only");
            None
        }
    };
    for (rec, index, program, groups, frame, constants, views) in &probes {
        tracing::error!(
            recording = rec,
            dispatch = index,
            frame,
            groups = format_args!("{},{},{}", groups[0], groups[1], groups[2]),
            constants = format_args!("{constants:x?}"),
            "chain probe: dispatch of {program}"
        );
        for (kind, slot, address, reach, bytes, mirror, title) in views {
            let len = title.len();
            let mut now = vec![0u8; len];
            let now_ok = len > 0 && crate::memory::read_title_plain(*address, &mut now);
            let on_card = mirror.and_then(|m| card.as_ref().and_then(|c| c.iter().find(|(r, _)| r.0 == m && r.1 as usize >= len).map(|(_, b)| &b[..len])));
            let dw = |b: &[u8], i: usize| u32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
            let n = len / 4;
            let mut line = String::new();
            let (mut d_tc, mut d_nc, mut d_tn) = (0, 0, 0);
            let mut shown = 0;
            for i in 0..n {
                let t = dw(title, i);
                let w = if now_ok { Some(dw(&now, i)) } else { None };
                let c = on_card.map(|b| dw(b, i));
                let tc = c.is_some_and(|c| c != t);
                let nc = matches!((w, c), (Some(w), Some(c)) if w != c);
                let tn = w.is_some_and(|w| w != t);
                d_tc += usize::from(tc);
                d_nc += usize::from(nc);
                d_tn += usize::from(tn);
                if (tc || nc) && shown < 24 {
                    shown += 1;
                    let _ = write!(line, " +{:#x}:t{t:x}/n{}/c{}", i * 4, w.map_or("?".into(), |w| format!("{w:x}")), c.map_or("?".into(), |c| format!("{c:x}")));
                }
            }
            let head = |b: &[u8]| -> String { (0..n.min(16)).map(|i| format!("{:x}", dw(b, i))).collect::<Vec<_>>().join(",") };
            tracing::error!(
                recording = rec,
                dispatch = index,
                view = format_args!("{kind}{slot}"),
                address = format_args!("{address:#x}"),
                reach = ?reach,
                bytes,
                mirror = format_args!("{mirror:x?}"),
                dwords = n,
                title_vs_card = d_tc,
                now_vs_card = d_nc,
                title_vs_now = d_tn,
                card_read = on_card.is_some(),
                "chain probe: view; card head [{}]; title head [{}]; differing dwords (title at translation / title now / card):{}",
                on_card.map_or_else(|| "?".into(), head),
                head(title),
                line
            );
        }
    }
    Ok(())
}

/// The card's bytes of `ranges` (mirror offset, len), read on a copy queue
/// of its own; waits at most 5 s.
fn read_mirror(ranges: &[(u64, u64)]) -> Result<Vec<((u64, u64), Vec<u8>)>, String> {
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    let err = |e: windows::core::Error| e.to_string();
    let card = crate::memory::card::card().ok_or("no card side")?;
    let device = card.device();
    let total: u64 = ranges.iter().map(|r| r.1).sum();
    if total == 0 {
        return Ok(Vec::new());
    }
    let desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_COPY, ..Default::default() };
    // SAFETY: plain object creation on our device.
    let queue: ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&desc) }.map_err(err)?;
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator = unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY) }.map_err(err)?;
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList = unsafe { device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &alloc, None) }.map_err(err)?;
    let props = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
    let rdesc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: total,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: valid descriptions; the out pointer is ours.
    unsafe { device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &rdesc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut made) }.map_err(err)?;
    let staging = made.ok_or("no staging")?;
    let mut at = 0;
    for &(m, len) in ranges {
        if !crate::memory::inside(m, len, crate::memory::mirror_capacity()) {
            return Err("a range outside the mirror".into());
        }
        // SAFETY: ranges inside both buffers (checked above; staging is `total`).
        unsafe { list.CopyBufferRegion(&staging, at, card.mirror(), m, len) };
        at += len;
    }
    // SAFETY: an open list of ours.
    unsafe { list.Close() }.map_err(err)?;
    // SAFETY: plain object creation.
    let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.map_err(err)?;
    // SAFETY: an auto-reset event.
    let event = unsafe { CreateEventW(None, false, false, None) }.map_err(err)?;
    let l: ID3D12CommandList = list.cast().map_err(err)?;
    // SAFETY: a closed list of this device on its queue; our fence and event.
    unsafe {
        queue.ExecuteCommandLists(&[Some(l.clone())]);
        std::mem::forget(l);
        queue.Signal(&fence, 1).map_err(err)?;
        fence.SetEventOnCompletion(1, event).map_err(err)?;
        WaitForSingleObject(event, 5000);
    }
    // SAFETY: our event, not used after.
    let _ = unsafe { windows::Win32::Foundation::CloseHandle(event) };
    // SAFETY: our fence.
    let done = unsafe { fence.GetCompletedValue() };
    if done == u64::MAX {
        // A removed device reads every fence as done: the bytes are not the card's.
        // SAFETY: plain query.
        let why = unsafe { device.GetDeviceRemovedReason() };
        return Err(format!("the device is lost ({why:?}): no card bytes"));
    }
    if done < 1 {
        // Everything is leaked on purpose: the card may still copy.
        std::mem::forget((queue, alloc, list, staging, fence));
        return Err("the copy queue did not finish in 5 s".into());
    }
    let mut ptr = std::ptr::null_mut();
    // SAFETY: a readback buffer, mapped for reading.
    unsafe { staging.Map(0, None, Some(&mut ptr)) }.map_err(err)?;
    if ptr.is_null() {
        return Err("staging does not map".into());
    }
    let mut out = Vec::with_capacity(ranges.len());
    let mut at = 0usize;
    for &(m, len) in ranges {
        // SAFETY: inside the mapped staging (`total` bytes).
        let b = unsafe { std::slice::from_raw_parts((ptr as *const u8).add(at), len as usize) }.to_vec();
        out.push(((m, len), b));
        at += len as usize;
    }
    Ok(out)
}

// ---------------------------------------------------------------- view check

/// View-address check (C9 run 2, `VICTORY_VIEW_CHECK=1`): a shader that
/// takes a buffer view's address out of its descriptor gets it as a root
/// word (`USER_VIEW_ADDRESS`), read from the title's descriptor heap when
/// the list is translated (at its close). The console reads the descriptor
/// when the card runs the list; the old core read it at submission. Each
/// such word is kept with its slot, and at every send of its recording the
/// slot is read again: a differing address is a view address the card is
/// fed that the slot no longer (or not yet) holds.
pub(crate) fn view_check_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_VIEW_CHECK").is_ok_and(|v| v == "1");
        if on {
            tracing::warn!("view check: on (VICTORY_VIEW_CHECK=1): view addresses taken at translation are read again at every send");
        }
        on
    })
}

struct Kept {
    handle: u64,
    address: Option<u64>,
    chain: bool,
    program: String,
}

static KEPT_VIEWS: Mutex<Option<std::collections::HashMap<(usize, u64), Vec<Kept>>>> = Mutex::new(None);

/// At translation: recording `recording` fed the shader `address` (None:
/// the slot held no buffer view, the shader got 0) from slot `handle`.
/// A recording is translated: what an earlier recording of that list and
/// number kept goes (a list made again at a freed address counts from 1).
pub(crate) fn views_begin(list: usize, recording: u64) {
    let mut g = KEPT_VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(m) = g.as_mut() {
        m.remove(&(list, recording));
    }
}

pub(crate) fn view_taken(list: usize, recording: u64, handle: u64, address: Option<u64>, chain: bool, program: &str) {
    let mut g = KEPT_VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(Default::default);
    if m.len() > 50_000 {
        m.clear();
    }
    let v = m.entry((list, recording)).or_default();
    if !v.iter().any(|k| k.handle == handle && k.address == address) {
        v.push(Kept { handle, address, chain, program: program.to_owned() });
    }
    use std::sync::atomic::Ordering::Relaxed;
    COUNTS[usize::from(chain) * 4].fetch_add(1, Relaxed);
    if address.is_none() {
        COUNTS[usize::from(chain) * 4 + 1].fetch_add(1, Relaxed);
    }
}

/// [taken, taken with no view, sent and differing, sent and checked] for
/// other programs (0..4) and the chain (4..8).
static COUNTS: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// At a send of `recording` (the line unfolds its submission).
pub(crate) fn views_sent(list: usize, recording: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let g = KEPT_VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(v) = g.as_ref().and_then(|m| m.get(&(list, recording))) else { return };
    for k in v {
        let now = crate::descriptor::buffer_view(k.handle).map(|(a, _, _)| a);
        let c = usize::from(k.chain) * 4;
        COUNTS[c + 3].fetch_add(1, Relaxed);
        if now != k.address {
            let n = COUNTS[c + 2].fetch_add(1, Relaxed);
            if n < 20 || n.is_power_of_two() {
                tracing::error!(
                    recording,
                    chain = k.chain,
                    program = k.program,
                    slot = format_args!("{:#x}", k.handle),
                    taken = format_args!("{:x?}", k.address),
                    now = format_args!("{now:x?}"),
                    frame = crate::frame::current(),
                    differing = n + 1,
                    "view check: a view address taken at translation differs from the slot at send"
                );
            }
        }
    }
    drop(g);
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let f = crate::frame::current();
    let l = LAST.load(Relaxed);
    if f >= l + 300 && LAST.compare_exchange(l, f, Relaxed, Relaxed).is_ok() {
        let n: Vec<u64> = COUNTS.iter().map(|c| c.load(Relaxed)).collect();
        tracing::warn!(
            frame = f,
            "view check: others taken {} (no view {}) differing {} of {} sends; chain taken {} (no view {}) differing {} of {} sends",
            n[0], n[1], n[2], n[3], n[4], n[5], n[6], n[7]
        );
    }
}
