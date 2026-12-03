//! The host side of the line (session 2.3): the host D3D12 device, its one
//! queue and fence, the window and the swap chain. The line
//! (`line::order::Card`) sends through it; nothing else submits to the host
//! queue.
//!
//! A present shows the title's scene plane (and on Series S composes the
//! interface plane over it, [`crate::compose`]) from its host copy
//! (`texture::presentable`, session 2.5): black until lists draw (2.8). A
//! scene of the swap chain's shape is copied; one of another size or format
//! family is drawn scaled by the composer with no interface plane (C6).
//! The swap chain takes the display size the console reports
//! (`dxgi::display_size`).
//!
//! Forked in part from the old core (`victory-gpu/src/host.rs`: device
//! creation, the window, the presenter); the old core's submission,
//! settling and copy machinery is not.

use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR, w};

use crate::line::PresentJob;
use crate::line::order::Card;

/// Swap chain buffers.
const BUFFERS: u32 = 3;
/// The swap chain's format.
const FORMAT: DXGI_FORMAT = DXGI_FORMAT_R8G8B8A8_UNORM;

pub(crate) struct Host {
    pub(crate) device: ID3D12Device,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    /// The last value signalled (only the submit thread signals).
    signalled: AtomicU64,
    /// Set by the fence ([`Card::wait`]) and by [`Card::interrupt`].
    reached: HANDLE,
    woken: HANDLE,
    presenter: Mutex<Option<Presenter>>,
    /// Diagnostics (`VICTORY_CARD_STAMPS=1`): the card's time over every send.
    stamps: Option<Mutex<Stamper>>,
}

/// Diagnostics only (`VICTORY_CARD_STAMPS=1`, a measurement branch): a card
/// timestamp before and after the lists of every send, each in a small list
/// of its own, so the sum of (after - before) is the time the card spent on
/// everything the line sent (the title's lists and our own alike; idle gaps
/// between sends are not in it). Read when the send's host value is reached,
/// at a later send; printed as running totals on the `cardtime:` line about
/// once a second. Not in it: the present's own list and first-touch fetches.
struct Stamper {
    heap: ID3D12QueryHeap,
    read: ID3D12Resource,
    at: usize,
    frequency: u64,
    slots: Vec<StampSlot>,
    /// Slots whose send is on the card, oldest first; free ones.
    flying: std::collections::VecDeque<usize>,
    free: Vec<usize>,
    ticks: u64,
    sends: u64,
    skipped: u64,
    started: std::time::Instant,
    said: std::time::Instant,
}

struct StampSlot {
    allocator: ID3D12CommandAllocator,
    before: ID3D12GraphicsCommandList,
    after: ID3D12GraphicsCommandList,
    flown: u64,
}

const STAMP_SLOTS: usize = 2048;

impl Stamper {
    fn new(device: &ID3D12Device, queue: &ID3D12CommandQueue) -> windows::core::Result<Stamper> {
        // SAFETY: plain object creation with valid descriptions; the buffer
        // stays mapped (a readback heap).
        unsafe {
            let mut heap: Option<ID3D12QueryHeap> = None;
            device.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: (2 * STAMP_SLOTS) as u32, NodeMask: 0 },
                &mut heap,
            )?;
            let mut read: Option<ID3D12Resource> = None;
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: (16 * STAMP_SLOTS) as u64,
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
            let now = std::time::Instant::now();
            Ok(Stamper {
                heap: heap.ok_or_else(windows::core::Error::empty)?,
                read,
                at: at as usize,
                frequency: queue.GetTimestampFrequency()?.max(1),
                slots: Vec::new(),
                flying: std::collections::VecDeque::new(),
                free: Vec::new(),
                ticks: 0,
                sends: 0,
                skipped: 0,
                started: now,
                said: now,
            })
        }
    }

    /// Puts a stamp list before and after `lists`; the slot to hand to
    /// [`flown`](Self::flown) with the send's host value. None (the send
    /// goes unstamped, counted) when every slot is still on the card.
    fn wrap(&mut self, host: &Host, lists: &mut Vec<Option<ID3D12CommandList>>) -> Option<usize> {
        let done = host.done();
        while let Some(&k) = self.flying.front() {
            if self.slots[k].flown > done {
                break;
            }
            self.flying.pop_front();
            // SAFETY: the mapped readback buffer holds 16 bytes a slot; the
            // card finished writing this slot's (its host value is reached).
            let (a, b) = unsafe {
                let p = (self.at + 16 * k) as *const u64;
                (p.read_volatile(), p.add(1).read_volatile())
            };
            let d = b.saturating_sub(a);
            // A wrapped or unwritten pair is left out (over 10 s).
            if d < 10 * self.frequency {
                self.ticks += d;
            }
            self.free.push(k);
        }
        if self.said.elapsed().as_millis() >= 1000 {
            self.said = std::time::Instant::now();
            let busy_ms = self.ticks as f64 * 1000.0 / self.frequency as f64;
            tracing::info!(
                target: "cardtime",
                "cardtime: t {:.2} s busy_ms {:.1} sends {} skipped {} slots {} frames {}",
                self.started.elapsed().as_secs_f64(),
                busy_ms,
                self.sends,
                self.skipped,
                self.slots.len(),
                crate::frame::current(),
            );
        }
        let k = match self.free.pop() {
            Some(k) => k,
            None if self.slots.len() < STAMP_SLOTS => {
                // SAFETY: plain object creation; the lists are closed at once.
                let made = unsafe {
                    (|| -> windows::core::Result<StampSlot> {
                        let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                        let before: ID3D12GraphicsCommandList =
                            host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                        before.Close()?;
                        let after: ID3D12GraphicsCommandList =
                            host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                        after.Close()?;
                        Ok(StampSlot { allocator, before, after, flown: 0 })
                    })()
                };
                match made {
                    Ok(s) => {
                        self.slots.push(s);
                        self.slots.len() - 1
                    }
                    Err(_) => {
                        self.skipped += 1;
                        return None;
                    }
                }
            }
            None => {
                self.skipped += 1;
                return None;
            }
        };
        let s = &self.slots[k];
        // SAFETY: the slot's last send is done (or it never flew), so its
        // allocator may be reset; one list of the two records at a time.
        let recorded = unsafe {
            (|| -> windows::core::Result<(ID3D12CommandList, ID3D12CommandList)> {
                s.allocator.Reset()?;
                s.before.Reset(&s.allocator, None)?;
                s.before.EndQuery(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, (2 * k) as u32);
                s.before.Close()?;
                s.after.Reset(&s.allocator, None)?;
                s.after.EndQuery(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, (2 * k + 1) as u32);
                s.after.ResolveQueryData(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, (2 * k) as u32, 2, &self.read, (16 * k) as u64);
                s.after.Close()?;
                Ok((s.before.cast()?, s.after.cast()?))
            })()
        };
        match recorded {
            Ok((before, after)) => {
                lists.insert(0, Some(before));
                lists.push(Some(after));
                self.sends += 1;
                Some(k)
            }
            Err(_) => {
                self.free.push(k);
                self.skipped += 1;
                None
            }
        }
    }

    fn flown(&mut self, k: usize, value: u64) {
        self.slots[k].flown = value;
        self.flying.push_back(k);
    }
}

// SAFETY: D3D12 devices, queues and fences are free-threaded; the events
// are kernel handles.
unsafe impl Send for Host {}
// SAFETY: as above.
unsafe impl Sync for Host {}

static HOST: OnceLock<Host> = OnceLock::new();

/// The host GPU, made on first use (device creation); a run without one
/// ends with the runtime's crash report.
pub(crate) fn host() -> &'static Host {
    HOST.get_or_init(|| match create() {
        Ok(host) => host,
        Err(e) => crate::failed(&format!("no host D3D12 device: {e}")),
    })
}

/// The host device's removal reason, if it was made and is removed.
pub(crate) fn removed() -> Option<windows::core::Error> {
    // SAFETY: a plain query.
    HOST.get().and_then(|h| unsafe { h.device.GetDeviceRemovedReason() }.err())
}

fn create() -> windows::core::Result<Host> {
    // SAFETY: plain D3D12 object creation with valid descriptions.
    unsafe {
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device)?;
        crate::tdr::log();
        let device = device.ok_or_else(windows::core::Error::empty)?;
        let queue: ID3D12CommandQueue =
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        // Before the line starts and before anything is translated: the host's
        // waves, then how constants are read (the probe is translated).
        crate::pipeline::host::tell_translator(&device);
        crate::constants::decide(&device, &queue);
        // The memory spine's card side: the mirror, the upload ring, sync
        // lists and readback staging, on the line's one queue (2.4's stand-in
        // waited for this). `VICTORY_MIRROR_ROOM_MB` (default 4096): card
        // bytes the mirror may bind (2.11's residency policy sets it later).
        let room_mb = std::env::var("VICTORY_MIRROR_ROOM_MB").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(4096);
        match crate::memory::card::init(&device, &queue, room_mb << 20) {
            Ok(_) => tracing::info!(room_mb, "mirror ready (new core)"),
            Err(e) => tracing::error!(error = %e, "no mirror: title buffers are not on the card"),
        }
        let reached = CreateEventW(None, false, false, None)?;
        let woken = CreateEventW(None, false, false, None)?;
        tracing::info!("host D3D12 device ready (new core)");
        crate::capture::init();
        // Diagnostics (a measurement branch): card timestamps around every send.
        let stamps = if std::env::var("VICTORY_CARD_STAMPS").is_ok_and(|v| v.trim() == "1") {
            match Stamper::new(&device, &queue) {
                Ok(s) => {
                    tracing::info!(target: "cardtime", "cardtime: stamps on (VICTORY_CARD_STAMPS=1), frequency {}", s.frequency);
                    Some(Mutex::new(s))
                }
                Err(e) => {
                    tracing::warn!(error = %e, "cardtime: no stamps");
                    None
                }
            }
        } else {
            None
        };
        Ok(Host { device, queue, fence, signalled: AtomicU64::new(0), reached, woken, presenter: Mutex::new(None), stamps })
    }
}

impl Host {
    fn signal(&self) -> u64 {
        let value = self.signalled.fetch_add(1, Ordering::AcqRel) + 1;
        // SAFETY: our queue and fence.
        if let Err(e) = unsafe { self.queue.Signal(&self.fence, value) } {
            self.lost("signal", &e);
        }
        value
    }

    /// The host fence's value now.
    fn done(&self) -> u64 {
        // SAFETY: a plain query.
        let value = unsafe { self.fence.GetCompletedValue() };
        if value == u64::MAX {
            self.lost("fence read", &windows::core::Error::empty());
        }
        value
    }

    fn lost(&self, what: &str, e: &windows::core::Error) -> ! {
        // SAFETY: a plain query.
        let reason = unsafe { self.device.GetDeviceRemovedReason() };
        crate::failed(&format!("host {what} failed: {e}; device: {reason:?}"))
    }
}

impl Card for &'static Host {
    fn send(&self, lists: &[&crate::line::HostList]) -> u64 {
        let mut stamped = None;
        if !lists.is_empty() {
            let mut lists: Vec<Option<ID3D12CommandList>> = lists
                .iter()
                .map(|l| match l.list.cast::<ID3D12CommandList>() {
                    Ok(x) => Some(x),
                    Err(e) => self.lost("list cast", &e),
                })
                .collect();
            if let Some(s) = &self.stamps {
                let mut s = s.lock().unwrap_or_else(|e| e.into_inner());
                stamped = s.wrap(self, &mut lists);
            }
            // SAFETY: closed lists recorded on our device, sent on our queue.
            unsafe { self.queue.ExecuteCommandLists(&lists) };
        }
        let value = self.signal();
        if let (Some(slot), Some(s)) = (stamped, &self.stamps) {
            s.lock().unwrap_or_else(|e| e.into_inner()).flown(slot, value);
        }
        value
    }

    fn present(&self, job: &PresentJob) -> u64 {
        let mut presenter = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        if presenter.is_none() {
            match Presenter::new(self) {
                Ok(p) => *presenter = Some(p),
                Err(e) => {
                    static ONCE: std::sync::Once = std::sync::Once::new();
                    ONCE.call_once(|| tracing::warn!(error = %e, "no swap chain: presents show nothing"));
                    return self.signal();
                }
            }
        }
        let p = presenter.as_mut().expect("made above");
        if let Err(e) = p.show(self, job) {
            self.lost("present", &e);
        }
        let value = self.signal();
        p.flown(value);
        // The player's hook (`bench::take_presents`): the frame read back.
        // A wait for the card here, the player's only (a game run sets no
        // hook): not counted as a sync point of the line.
        if let Some(hook) = crate::bench::present_hook()
            && let Some((buffer, footprint)) = p.read.take()
        {
            while self.done() < value {
                self.wait(value);
            }
            let fp = footprint.Footprint;
            let len = fp.RowPitch as usize * fp.Height as usize;
            let mut at = std::ptr::null_mut();
            // SAFETY: our readback buffer; the card finished writing it.
            if unsafe { buffer.Map(0, None, Some(&mut at)) }.is_ok() && !at.is_null() {
                // SAFETY: mapped, `len` bytes (the footprint's).
                let bytes = unsafe { std::slice::from_raw_parts(at.cast::<u8>(), len) };
                hook(job.frame, fp.Width, fp.Height, fp.Format.0 as u32, fp.RowPitch as usize, bytes);
                // SAFETY: mapped above.
                unsafe { buffer.Unmap(0, None) };
            }
        }
        value
    }

    fn completed(&self) -> u64 {
        self.done()
    }

    fn wait(&self, value: u64) -> bool {
        if self.completed() >= value {
            return true;
        }
        // SAFETY: our fence and events.
        unsafe {
            if let Err(e) = self.fence.SetEventOnCompletion(value, self.reached) {
                self.lost("fence wait", &e);
            }
            WaitForMultipleObjects(&[self.reached, self.woken], false, INFINITE);
        }
        self.completed() >= value
    }

    fn interrupt(&self) {
        // SAFETY: our event.
        let _ = unsafe { SetEvent(self.woken) };
    }
}

/// What a frame's present records into.
struct Slot {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    /// The host value it last flew with (free again once that is reached).
    flown: u64,
}

struct Presenter {
    swap_chain: IDXGISwapChain3,
    width: u32,
    height: u32,
    rtvs: ID3D12DescriptorHeap,
    rtv_size: u32,
    slots: Vec<Slot>,
    /// The slot of the present being made.
    current: usize,
    composer: Option<crate::compose::Composer>,
    /// The present being made, read back for the player's hook: readback
    /// buffer and its footprint.
    read: Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)>,
}

impl Presenter {
    fn new(host: &Host) -> windows::core::Result<Presenter> {
        let (width, height) = crate::dxgi::display_size();
        let hwnd = match title_window() {
            Some(hwnd) => hwnd,
            None => window(width, height)?,
        };
        // SAFETY: plain object creation for our window and device.
        unsafe {
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: FORMAT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: BUFFERS,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let swap_chain = factory.CreateSwapChainForHwnd(&host.queue, hwnd, &desc, None, None)?.cast::<IDXGISwapChain3>()?;
            let rtvs: ID3D12DescriptorHeap = host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: BUFFERS,
                ..Default::default()
            })?;
            let rtv_size = host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
            tracing::info!(width, height, "presenting to a window (new core)");
            Ok(Presenter {
                swap_chain,
                width,
                height,
                rtvs,
                rtv_size,
                slots: Vec::new(),
                current: 0,
                composer: None,
                read: None,
            })
        }
    }

    /// A slot whose last flight has landed, or a new one.
    fn slot(&mut self, host: &Host) -> windows::core::Result<usize> {
        let done = host.done();
        if let Some(i) = self.slots.iter().position(|s| s.flown <= done) {
            return Ok(i);
        }
        // SAFETY: plain object creation.
        unsafe {
            let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList =
                host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            list.Close()?;
            self.slots.push(Slot { allocator, list, flown: 0 });
        }
        Ok(self.slots.len() - 1)
    }

    /// Records and sends what shows `job`, and presents it.
    fn show(&mut self, host: &Host, job: &PresentJob) -> windows::core::Result<()> {
        let i = self.slot(host)?;
        self.current = i;
        let base = job.base.and_then(crate::texture::presentable);
        let overlay = job.overlay.and_then(crate::texture::presentable);
        // SAFETY: our swap chain, lists and live textures.
        unsafe {
            let index = self.swap_chain.GetCurrentBackBufferIndex();
            let back: ID3D12Resource = self.swap_chain.GetBuffer(index)?;
            let rtv = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: self.rtvs.GetCPUDescriptorHandleForHeapStart().ptr + (index * self.rtv_size) as usize,
            };
            host.device.CreateRenderTargetView(&back, None, rtv);
            let slot = &self.slots[i];
            slot.allocator.Reset()?;
            slot.list.Reset(&slot.allocator, None)?;
            let list = &slot.list;
            match (&base, &overlay) {
                (Some((scene, scene_state)), Some((over, over_state))) => {
                    let composer = match self.composer.take() {
                        Some(c) => c,
                        None => crate::compose::Composer::new(&host.device, FORMAT)?,
                    };
                    let mut composer = composer;
                    let read = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
                    let (ss, os) = (D3D12_RESOURCE_STATES(*scene_state as i32), D3D12_RESOURCE_STATES(*over_state as i32));
                    list.ResourceBarrier(&[
                        transition(scene, ss, read),
                        transition(over, os, read),
                        transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET),
                    ]);
                    let planes = [
                        (Some(scene), crate::compose::view(&scene.GetDesc()).unwrap_or(FORMAT)),
                        (Some(over), crate::compose::view(&over.GetDesc()).unwrap_or(FORMAT)),
                    ];
                    composer.record(&host.device, i, list, planes, rtv, (self.width, self.height))?;
                    list.ResourceBarrier(&[
                        transition(scene, read, ss),
                        transition(over, read, os),
                        transition(&back, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT),
                    ]);
                    self.composer = Some(composer);
                }
                (Some((scene, scene_state)), None) if same_shape(scene, &back) => {
                    let ss = D3D12_RESOURCE_STATES(*scene_state as i32);
                    let src = D3D12_RESOURCE_STATE_COPY_SOURCE;
                    list.ResourceBarrier(&[
                        transition(scene, ss, src),
                        transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_DEST),
                    ]);
                    list.CopyResource(&back, scene);
                    list.ResourceBarrier(&[
                        transition(scene, src, ss),
                        transition(&back, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PRESENT),
                    ]);
                }
                // Another shape: drawn scaled, alone (C6).
                (Some((scene, scene_state)), None) if crate::compose::view(&scene.GetDesc()).is_some() => {
                    once_scaled(scene, &back);
                    let format = crate::compose::view(&scene.GetDesc()).unwrap_or(FORMAT);
                    let mut composer = match self.composer.take() {
                        Some(c) => c,
                        None => crate::compose::Composer::new(&host.device, FORMAT)?,
                    };
                    let read = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
                    let ss = D3D12_RESOURCE_STATES(*scene_state as i32);
                    list.ResourceBarrier(&[
                        transition(scene, ss, read),
                        transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET),
                    ]);
                    let planes = [(Some(scene), format), (None, DXGI_FORMAT_R8G8B8A8_UNORM)];
                    composer.record(&host.device, i, list, planes, rtv, (self.width, self.height))?;
                    list.ResourceBarrier(&[
                        transition(scene, read, ss),
                        transition(&back, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT),
                    ]);
                    self.composer = Some(composer);
                }
                _ => {
                    list.ResourceBarrier(&[transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                    list.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0], None);
                    list.ResourceBarrier(&[transition(&back, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT)]);
                }
            }
            if crate::bench::present_hook().is_some() {
                self.read = read_back(host, list, &back).ok();
            }
            list.Close()?;
            host.queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>()?)]);
            let _ = self.swap_chain.Present(0, DXGI_PRESENT(0));
        }
        Ok(())
    }

    /// The present being made flew with host value `value`.
    fn flown(&mut self, value: u64) {
        if let Some(s) = self.slots.get_mut(self.current) {
            s.flown = value;
        }
    }
}

/// Records a copy of the swap chain's buffer `back` (in the present state)
/// into a new readback buffer (the player's hook only: one a present).
fn read_back(
    host: &Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
) -> windows::core::Result<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
    // SAFETY: plain queries and creation; an open list; live resources.
    unsafe {
        let desc = back.GetDesc();
        let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut total = 0u64;
        host.device.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut footprint), None, None, Some(&mut total));
        let mut buffer: Option<ID3D12Resource> = None;
        host.device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: total,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut buffer,
        )?;
        let buffer = buffer.ok_or_else(windows::core::Error::empty)?;
        list.ResourceBarrier(&[transition(back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        let dst = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let src = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(back),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
        list.ResourceBarrier(&[transition(back, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_PRESENT)]);
        Ok((buffer, footprint))
    }
}

/// Whether `scene` can be copied whole into the swap chain's buffer `back`
/// (same size, same format family). One that cannot is drawn scaled by the
/// composer (C6), or shown black when no view of its format can be sampled.
fn same_shape(scene: &ID3D12Resource, back: &ID3D12Resource) -> bool {
    // SAFETY: plain queries on live resources.
    let (a, b) = unsafe { (scene.GetDesc(), back.GetDesc()) };
    let same = a.Width == b.Width
        && a.Height == b.Height
        && a.SampleDesc.Count == 1
        && a.MipLevels == 1
        && a.DepthOrArraySize == 1
        && crate::texture::desc::family(a.Format.0 as u32) == crate::texture::desc::family(b.Format.0 as u32);
    if !same && crate::compose::view(&a).is_none() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                scene = ?(a.Width, a.Height, a.Format.0, a.MipLevels),
                swap_chain = ?(b.Width, b.Height, b.Format.0),
                "present: the scene plane is not the swap chain's shape and its format cannot be sampled; presents stay black"
            );
        });
    }
    same
}

/// Says once that a scene plane of another shape is drawn scaled.
fn once_scaled(scene: &ID3D12Resource, back: &ID3D12Resource) {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        // SAFETY: plain queries on live resources.
        let (a, b) = unsafe { (scene.GetDesc(), back.GetDesc()) };
        tracing::info!(
            scene = ?(a.Width, a.Height, a.Format.0),
            swap_chain = ?(b.Width, b.Height, b.Format.0),
            "present: the scene plane is not the swap chain's shape: drawn scaled"
        );
    });
}

pub(crate) fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed interface pointer, not released by the
                // barrier (ManuallyDrop).
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// A visible top-level window of this process: the one the title made, if
/// it made one. Nothing here may send that window a message: its thread is
/// the title's, which can be waiting in `PresentX` for the submit thread
/// (a caption update there deadlocked the line in session 2.3's first runs).
fn title_window() -> Option<HWND> {
    extern "system" fn visit(hwnd: HWND, found: LPARAM) -> windows::core::BOOL {
        let mut process = 0;
        // SAFETY: a window handle from the enumeration; `found` is ours.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut process));
            if process == windows::Win32::System::Threading::GetCurrentProcessId() && IsWindowVisible(hwnd).as_bool() {
                *(found.0 as *mut Option<HWND>) = Some(hwnd);
                return false.into();
            }
        }
        true.into()
    }
    let mut found: Option<HWND> = None;
    // SAFETY: the callback only writes `found`, which outlives the call.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut found as isize)) };
    found
}

/// A window of the given client size, owned by its own message thread.
fn window(width: u32, height: u32) -> windows::core::Result<HWND> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("victory-window".into())
        .spawn(move || {
            let made = make_window(width, height);
            let ok = made.is_ok();
            let _ = sender.send(made.map(|h| h.0 as usize));
            if ok {
                pump();
            }
        })
        .map_err(|_| windows::core::Error::empty())?;
    let hwnd = receiver.recv().map_err(|_| windows::core::Error::empty())??;
    Ok(HWND(hwnd as *mut _))
}

extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: the default handling for our window.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn make_window(width: u32, height: u32) -> windows::core::Result<HWND> {
    const CLASS: PCWSTR = w!("VIctory");
    // SAFETY: registers our class once and creates a window of it.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassExW(&class);
        let mut rect = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
        AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false)?;
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("VIctory"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

fn pump() {
    let mut message = MSG::default();
    // SAFETY: the standard message loop of this thread's window.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}
