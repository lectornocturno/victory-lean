//! Title memory by address (Wave C, M3): the old core's rule
//! (`victory-gpu/src/memory.rs`, `draw.rs` `memory_ready`) on the new core's
//! mirror and threads.
//!
//! Some console programs read (and a few store) title memory through raw
//! 40-bit addresses they take from root constants, descriptors and memory
//! (`victory_shader::emit::SLOT_MEMORY`: the ray-tracing structure builder
//! and the programs that walk its structures). The translated shader finds a
//! page through a directory: per 64 KiB page of title address space the
//! number of the host copy holding it (0: none; with `MEMORY_READ_ONLY`:
//! stores there are dropped) and the page's byte offset in that copy; copy
//! `n` is the raw view at view-heap slot `base + n`, slot `base` a null view.
//! Pages it finds empty it notes in the faults buffer.
//!
//! **The old core's rule**, kept here:
//! - the structure builder never runs (`pipeline::is_builder`), and two
//!   programs are left out by name (`pipeline/make.rs` `left_out`); both
//!   carried over (ledger);
//! - every other user runs. Before it, translation makes ready what its root
//!   arguments name ([`plan`]): pages of title addresses in root constants,
//!   of the buffer views whose addresses it takes (and, in a buffer, the
//!   first page of every structure a list's upload memory names there),
//!   and, for a program that stores by address, of its root views (256 KiB
//!   outside buffers, 4 MiB from a written one);
//! - a page wholly inside a title buffer is closed to stores by address
//!   (`MEMORY_READ_ONLY`) unless a storing program was given that buffer as
//!   a root unordered view ([`State::open`]); its whole buffer's pages come
//!   with it;
//! - the faults are read once a frame: up to 128 pages a frame, 2,048 in
//!   all, are made ready for the frames after;
//! - **what comes back to title memory**: only what a storing program writes
//!   into title buffers of at most [`BACK`] bytes it was given as a root
//!   unordered view. Those buffers are named, so they are declared as the
//!   piece's written ranges like any other (`Recorder::writes`) and read back
//!   by the readback list. Every other store by address stays on the card.
//!
//! **What is new-core's** (no mandate item touched): the old core's copies
//! (a copy per title buffer, arenas for pages outside buffers, its own
//! directory copy) are all the mirror here. A page is made ready by binding
//! its mirror tile (`memory::make_resident`, as root views are at
//! translation) and writing its directory entry; the harvest brings its
//! contents up before the batch, as it does any title memory. Copy `n` is
//! the mirror's `n`-th window of [`WINDOW`] bytes (shader byte offsets are 32
//! bits), viewed from a fixed run of slots at the top of every host view
//! heap, made with the heap ([`run`]). The directory is 16 MiB of our own
//! write-watched memory, a mirror region of its own, so its entries go up
//! with the harvest too. The faults are a mapped buffer of ours the card
//! writes (the old core's), read on a translation worker once a frame.
//! Nothing is made per draw; no step runs at submission.
//!
//! shortcut: (carried over) faults at most 128 a frame and 2,048 in all;
//! pages outside title buffers at most 3 GiB; an entry is never changed or
//! taken away (ledger, "Memory by address").
//! shortcut: packed structures are not made ready; card-only stores land in
//! the shared mirror; open buffers are known by their start (ledger).
//!
//! Left out against the old core (ledger rows): packed structures (made
//! ready at submission, a step the mandate forbids, and only ever the
//! builder's); stores by address into pages outside the small named buffers
//! are card-only as in the old core, but a title write to the same 4 KiB
//! part later goes up whole over them (the old core merged changed dwords).

use std::collections::{BTreeMap, HashSet};

use victory_shader::emit::{MEMORY_FAULTS, MEMORY_PAGES, MEMORY_READ_ONLY};

/// A directory page.
pub(crate) const PAGE: u64 = 1 << 16;
/// A window of the mirror one heap slot views. Shader byte offsets are 32
/// bits, but a raw view of 4 GiB reads zeros on this stack (card proof
/// `address`, M3): 512 MiB, the host's usual limit of 2^27 elements.
pub(crate) const WINDOW: u64 = 512 << 20;
/// Bytes of the directory: two dwords a page.
pub(crate) const DIRECTORY_BYTES: u64 = MEMORY_PAGES as u64 * 8;
/// Bytes of the faults buffer.
pub(crate) const FAULTS_BYTES: u64 = MEMORY_FAULTS as u64 * 4;
/// The biggest title buffer whose by-address results come back.
pub(crate) const BACK: u64 = 256 << 10;
/// From a root view outside buffers of a storing program; from a written one.
pub(crate) const VIEW: u64 = 256 << 10;
pub(crate) const BUILT: u64 = 4 << 20;
/// Pages taken from the faults, of one frame and in all, at most (old core:
/// a ray in a structure that is not right goes anywhere).
pub(crate) const FAULTS: usize = 128;
pub(crate) const FAULTS_ALL: usize = 2048;
/// Pages outside title buffers held, at most (the old core's arenas: 3 GiB).
pub(crate) const MOST: usize = 3 << 14;

/// What a draw or dispatch does with title memory by address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Use {
    Reads,
    /// Stores by address; `back`: its results in small title buffers come
    /// back (the program stores at all).
    Builds { back: bool },
}

/// Slots of the run at the top of every host view heap: the null view and
/// one view per window of a mirror of `capacity` bytes.
pub(crate) fn run(capacity: u64) -> u32 {
    run_in(capacity, WINDOW)
}

/// [`run`] with windows of `window` bytes (the proof tries others).
pub(crate) fn run_in(capacity: u64, window: u64) -> u32 {
    1 + capacity.div_ceil(window) as u32
}

/// A directory entry (number, offset) for the page at mirror byte `mirror`;
/// `closed`: stores by address are dropped there. None past `windows`.
pub(crate) fn entry(mirror: u64, windows: u32, closed: bool) -> Option<[u32; 2]> {
    entry_in(mirror, WINDOW, windows, closed)
}

/// [`entry`] with windows of `window` bytes.
pub(crate) fn entry_in(mirror: u64, window: u64, windows: u32, closed: bool) -> Option<[u32; 2]> {
    let n = mirror / window;
    if n >= u64::from(windows) {
        return None;
    }
    let number = (n as u32 + 1) | if closed { MEMORY_READ_ONLY } else { 0 };
    Some([number, (mirror % window) as u32])
}

/// Whether `page` can have an entry: not the first 4 GiB of addresses (the
/// old core's floor) and not the last entry (addresses past the directory
/// read it, and it stays empty).
pub(crate) fn possible(page: u64) -> bool {
    page >= 0x1_0000 && page < u64::from(MEMORY_PAGES) - 1
}

/// The pages noted in a faults buffer (dword 0 a sink), each taken out
/// (zeroed), sorted. (The card may be writing: a number missed now is
/// written again next frame.)
pub(crate) fn take_faults(words: &mut [u32]) -> Vec<u64> {
    let mut pages = Vec::new();
    for w in words.iter_mut().skip(1) {
        if *w != 0 {
            pages.push(u64::from(*w));
            *w = 0;
        }
    }
    pages.sort_unstable();
    pages
}

/// The structures named in upload memory (instances of a top-level build:
/// a structure's address is their last 8 bytes): the first page of each, in
/// the order met, each once.
pub(crate) fn structures_named(words: &[u64]) -> Vec<u64> {
    let mut seen = HashSet::new();
    let mut pages = Vec::new();
    for &word in words {
        if word & 0xFF == 0 && (1 << 32..1 << 37).contains(&word) && seen.insert(word / PAGE) {
            pages.push(word / PAGE);
        }
    }
    pages
}

// ---------------------------------------------------------------- title buffers

/// Title buffers by (start address, resource) and their end (old core
/// `shadow::register`): written at creation and release, read at
/// translation.
#[derive(Default)]
pub(crate) struct Buffers {
    map: BTreeMap<(u64, usize), u64>,
}

impl Buffers {
    pub(crate) fn add(&mut self, resource: usize, start: u64, len: u64) {
        self.map.insert((start, resource), start.saturating_add(len));
    }

    pub(crate) fn remove(&mut self, resource: usize, start: u64) {
        self.map.remove(&(start, resource));
    }

    /// The title buffer `[address, address + len)` lies wholly in: (start,
    /// length). (Of the 64 nearest that start at or below it, as the old
    /// core.)
    pub(crate) fn in_buffer(&self, address: u64, len: u64) -> Option<(u64, u64)> {
        let end = address.checked_add(len)?;
        self.map.range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| **e >= end).map(|(k, e)| (k.0, e - k.0))
    }
}

// ---------------------------------------------------------------- what a draw makes ready

/// One thing [`plan`] asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ask {
    /// The pages of `[address, address + len)`, up to the first that cannot
    /// have one.
    Ready(u64, u64),
    /// The first page of every structure the upload memory at the address
    /// names.
    Upload(u64),
    /// The title buffer (start, length) is written by address and comes
    /// back: declared written.
    Back(u64, u64),
    /// Stores by address reach the title buffer holding the address.
    Open(u64),
}

/// What a draw or dispatch of `use_` makes ready, in the old core's order
/// (`memory::ready`): `constants` its root constants, `addresses` the
/// addresses it names (its root views if it stores, then the views whose
/// addresses it takes), `written` its root unordered views. `first` says
/// whether (kind, key) is met the first time in this list (once per list and
/// page or address, as the old core's `first_use`); `in_buffer` is
/// [`Buffers::in_buffer`] of one byte.
pub(crate) fn plan(
    constants: &[u32],
    addresses: &[u64],
    written: &[u64],
    use_: Use,
    mut first: impl FnMut(u8, u64) -> bool,
    in_buffer: impl Fn(u64) -> Option<(u64, u64)>,
) -> Vec<Ask> {
    let builds = use_ != Use::Reads;
    let mut asks = Vec::new();
    // A title address in two constants (low dword, then bits 32 to 39), or
    // in one in 256-byte units (a storing program's alone).
    for (i, &c) in constants.iter().enumerate() {
        if let Some(&high) = constants.get(i + 1)
            && (1..=0x1F).contains(&high)
            && c >= 0x1_0000
        {
            let at = u64::from(c) | u64::from(high) << 32;
            if first(1, at / PAGE) {
                asks.push(Ask::Ready(at, 1));
            }
        }
        if builds && (0x0100_0000..0x2000_0000).contains(&c) {
            let at = u64::from(c) << 8;
            if first(1, at / PAGE) {
                asks.push(Ask::Ready(at, 1));
            }
        }
    }
    for &at in addresses.iter().filter(|&&a| a >= 1 << 32) {
        let buffer = in_buffer(at);
        // (A small buffer that comes back is declared at every draw, not once
        // a list as the old core's `small`: written ranges are a piece's here,
        // and a draw left out after its plan declares nothing. Duplicates
        // merge.)
        if builds
            && written.contains(&at)
            && let Some((start, len)) = buffer
            && len <= BACK
            && use_ == (Use::Builds { back: true })
        {
            asks.push(Ask::Back(start, len));
        }
        if builds && written.contains(&at) && first(4, at >> 2) {
            asks.push(Ask::Open(at));
            if buffer.is_none() {
                asks.push(Ask::Ready(at, BUILT));
            }
        }
        if !first(2, at / PAGE) {
            continue;
        }
        match buffer {
            Some(_) => {
                asks.push(Ask::Ready(at, 1));
                asks.push(Ask::Upload(at));
            }
            None => asks.push(Ask::Ready(at, if builds { VIEW } else { PAGE })),
        }
    }
    asks
}

// ---------------------------------------------------------------- the directory's entries

/// The pages the directory has, and which are closed or open, as the old
/// core's `map` decides them (portable: the native tests drive it with a
/// made-up mirror).
#[derive(Default)]
pub(crate) struct Pages {
    /// Entries written, by page: closed (in a title buffer not open).
    pub(crate) have: std::collections::HashMap<u64, bool>,
    /// Title buffers stores by address may reach, by start.
    pub(crate) open: HashSet<u64>,
    /// Pages outside title buffers held (capped at [`MOST`]).
    pub(crate) outside: usize,
    /// Pages refused this frame (not the title's memory, or no room), and
    /// refusals in all.
    pub(crate) refused: HashSet<u64>,
    pub(crate) refusals: u64,
}

/// The mirror as [`Pages`] sees it.
pub(crate) trait Mirror {
    /// Binds `[address, address + len)` if it is not (false: not title
    /// memory, or no room) and gives the mirror byte of each 64 KiB page
    /// of it that is bound now (None for one that is not).
    fn place(&mut self, address: u64, len: u64) -> Vec<Option<u64>>;
    /// Writes a page's directory entry.
    fn write(&mut self, page: u64, entry: [u32; 2]);
    fn windows(&self) -> u32;
}

impl Pages {
    fn refuse(&mut self, page: u64) {
        self.refused.insert(page);
        self.refusals += 1;
    }

    fn fill(&mut self, m: &mut impl Mirror, page: u64, mirror: u64, closed: bool) -> bool {
        let Some(e) = entry(mirror, m.windows(), closed) else { return false };
        m.write(page, e);
        self.have.insert(page, closed);
        true
    }

    /// Gives `page` an entry if it has none and it can have one; whether it
    /// has one then (old core `Memory::map`). A page wholly in a title buffer
    /// brings every whole page of that buffer with it, closed unless the
    /// buffer is open.
    pub(crate) fn map(&mut self, m: &mut impl Mirror, buffers: &Buffers, page: u64) -> bool {
        if self.have.contains_key(&page) {
            return true;
        }
        if !possible(page) || self.refused.contains(&page) {
            return false;
        }
        let start = page * PAGE;
        if let Some((first, len)) = buffers.in_buffer(start, PAGE) {
            let closed = !self.open.contains(&first);
            let (from, to) = (first.next_multiple_of(PAGE), (first + len) / PAGE * PAGE);
            let places = m.place(from, to - from);
            for (i, place) in places.into_iter().enumerate() {
                let p = from / PAGE + i as u64;
                if let Some(at) = place
                    && possible(p)
                    && !self.have.contains_key(&p)
                {
                    self.fill(m, p, at, closed);
                }
            }
            if self.have.contains_key(&page) {
                return true;
            }
            self.refuse(page);
            return false;
        }
        if self.outside >= MOST {
            return false;
        }
        match m.place(start, PAGE).first().copied().flatten() {
            Some(at) if self.fill(m, page, at, false) => {
                self.outside += 1;
                true
            }
            _ => {
                self.refuse(page);
                false
            }
        }
    }

    /// The pages of `[address, address + len)`, up to the first that cannot
    /// have one (old core `Memory::ready`). How many pages it gave entries.
    pub(crate) fn ready(&mut self, m: &mut impl Mirror, buffers: &Buffers, address: u64, len: u64) -> usize {
        let before = self.have.len();
        let mut page = address / PAGE;
        while page * PAGE < address + len && self.map(m, buffers, page) {
            page += 1;
        }
        self.have.len() - before
    }

    /// Stores by address reach the title buffer holding `address` from
    /// here on (old core `Memory::opens`): its pages' entries are opened.
    pub(crate) fn open(&mut self, m: &mut impl Mirror, buffers: &Buffers, address: u64) {
        if !self.map(m, buffers, address / PAGE) {
            return;
        }
        let Some((first, len)) = buffers.in_buffer(address / PAGE * PAGE, PAGE) else { return };
        if !self.open.insert(first) {
            return;
        }
        tracing::info!(start = format_args!("{first:#x}"), len, "title memory by address: a program may store in a title buffer");
        let (from, to) = (first.next_multiple_of(PAGE), (first + len) / PAGE * PAGE);
        let places = m.place(from, to - from);
        for (i, place) in places.into_iter().enumerate() {
            let p = from / PAGE + i as u64;
            if let Some(at) = place
                && self.have.get(&p) == Some(&true)
            {
                self.fill(m, p, at, false);
            }
        }
    }
}

// ---------------------------------------------------------------- on the host

#[cfg(windows)]
pub(crate) use host::*;

#[cfg(windows)]
pub(crate) mod host {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    use windows::Win32::Graphics::Direct3D12::*;

    use super::*;

    static BUFFERS: std::sync::RwLock<Buffers> = std::sync::RwLock::new(Buffers { map: BTreeMap::new() });

    /// A title buffer was made (`resource.rs`).
    pub(crate) fn buffer_made(resource: usize, start: u64, len: u64) {
        BUFFERS.write().unwrap_or_else(|e| e.into_inner()).add(resource, start, len);
    }

    /// The title released it.
    pub(crate) fn buffer_gone(resource: usize, start: u64) {
        BUFFERS.write().unwrap_or_else(|e| e.into_inner()).remove(resource, start);
    }

    /// The title buffer holding `[address, address + len)`.
    pub(crate) fn in_buffer(address: u64, len: u64) -> Option<(u64, u64)> {
        BUFFERS.read().unwrap_or_else(|e| e.into_inner()).in_buffer(address, len)
    }

    /// Counts, since the start (the by-address line).
    #[derive(Clone, Copy)]
    #[repr(usize)]
    pub(crate) enum N {
        Reads,
        Builds,
        Faults,
        FaultsMade,
        Refused,
        Back,
        Pages,
    }
    pub(crate) static COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
    fn add(n: N, k: u64) {
        COUNTS[n as usize].fetch_add(k, Relaxed);
    }

    struct State {
        /// Our directory memory (a mirror region of its own) and its card
        /// address.
        entries: *mut u32,
        directory: u64,
        /// The faults buffer: kept alive, its mapping, its card address.
        _faults: ID3D12Resource,
        notes: *mut u32,
        faults: u64,
        windows: u32,
        pages: Pages,
        faulted: usize,
        frame: u64,
    }

    // SAFETY: the mappings are memory the state owns; all access is under
    // the mutex.
    unsafe impl Send for State {}

    static STATE: Mutex<Option<State>> = Mutex::new(None);
    /// Whether making the state failed (said once; draws are left out).
    static FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// The mirror and the directory's memory (used under the state's mutex).
    struct Card {
        entries: *mut u32,
        windows: u32,
    }

    impl Card {
        /// Whether `[address, address + len)` touches the directory's own
        /// memory (title memory to the mirror, but never a page by address:
        /// a store there would rewrite entries on the card).
        fn ours(&self, address: u64, len: u64) -> bool {
            let d = self.entries as u64;
            address < d + DIRECTORY_BYTES && d < address + len
        }
    }

    impl Mirror for Card {
        fn place(&mut self, address: u64, len: u64) -> Vec<Option<u64>> {
            let pages = len.div_ceil(PAGE) as usize;
            if self.ours(address, len) {
                return vec![None; pages];
            }
            // Bound now if it is not (a page at a time past a refusal: no
            // room for all of it may leave room for some).
            if !crate::memory::make_resident_as(address, len, crate::memory::asks::Asker::ByAddress) {
                for i in 0..pages as u64 {
                    crate::memory::make_resident_as(address + i * PAGE, PAGE, crate::memory::asks::Asker::ByAddress);
                }
            }
            (0..pages as u64).map(|i| crate::memory::locate(address + i * PAGE, PAGE).map(|r| r.offset)).collect()
        }

        fn write(&mut self, page: u64, entry: [u32; 2]) {
            // The offset first: a shader that sees the number sees it too.
            // SAFETY: an entry of the directory (`possible` pages only),
            // under the state's mutex.
            unsafe {
                self.entries.add(page as usize * 2 + 1).write_volatile(entry[1]);
                self.entries.add(page as usize * 2).write_volatile(entry[0]);
            }
        }

        fn windows(&self) -> u32 {
            self.windows
        }
    }

    impl State {
        fn new() -> Result<State, String> {
            let card = crate::memory::card::card().ok_or("no card side")?;
            let entries = crate::memory::upload::reserve(DIRECTORY_BYTES as usize).ok_or("no directory memory")?;
            crate::memory::spine()
                .dir
                .add(entries as u64, DIRECTORY_BYTES, crate::memory::directory::RegionKind::Watched)
                .map_err(|e| format!("directory region: {e:?}"))?;
            if !card.bind_as(entries as u64, DIRECTORY_BYTES, crate::memory::asks::Asker::Directory) {
                return Err("directory not bound".into());
            }
            let r = crate::memory::locate(entries as u64, DIRECTORY_BYTES).ok_or("directory not located")?;
            let device = &crate::host::host().device;
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: FAULTS_BYTES,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            };
            let mut faults: Option<ID3D12Resource> = None;
            let mut notes = std::ptr::null_mut();
            // SAFETY: plain creation and mapping of a CPU-visible buffer.
            unsafe {
                device
                    .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut faults)
                    .map_err(|e| format!("faults buffer: {e}"))?;
                let f = faults.as_ref().ok_or("no faults buffer")?;
                f.Map(0, None, Some(&mut notes)).map_err(|e| format!("faults map: {e}"))?;
                std::ptr::write_bytes(notes.cast::<u8>(), 0, FAULTS_BYTES as usize);
            }
            let faults = faults.ok_or("no faults buffer")?;
            // SAFETY: a live buffer.
            let faults_va = unsafe { faults.GetGPUVirtualAddress() };
            let windows = run(crate::memory::mirror_capacity()) - 1;
            tracing::info!(windows, directory = format_args!("{:#x}", entries), "title memory by address: directory and faults made (the old core's rule)");
            Ok(State {
                entries: entries as *mut u32,
                directory: card.address(r.offset),
                _faults: faults,
                notes: notes.cast(),
                faults: faults_va,
                windows,
                pages: Pages::default(),
                faulted: 0,
                frame: u64::MAX,
            })
        }

        fn card(&self) -> Card {
            Card { entries: self.entries, windows: self.windows }
        }

        /// Once a frame: the faults since, made ready (old core
        /// `take_faults`).
        fn frame(&mut self) {
            let frame = crate::frame::current();
            if self.frame == frame {
                return;
            }
            self.frame = frame;
            self.pages.refused.clear();
            let mut words = vec![0u32; MEMORY_FAULTS as usize];
            // SAFETY: the faults' mapping; the card may be writing (a page
            // missed now is noted again next frame). A dword taken is zeroed.
            unsafe {
                for (i, w) in words.iter_mut().enumerate().skip(1) {
                    let at = self.notes.add(i);
                    *w = at.read_volatile();
                    if *w != 0 {
                        at.write_volatile(0);
                    }
                }
            }
            let pages = take_faults(&mut words);
            if pages.is_empty() {
                return;
            }
            add(N::Faults, pages.len() as u64);
            let buffers = BUFFERS.read().unwrap_or_else(|e| e.into_inner());
            let mut card = self.card();
            let mut made = 0;
            for &page in &pages {
                if made < FAULTS && self.faulted < FAULTS_ALL && !self.pages.have.contains_key(&page) && self.pages.map(&mut card, &buffers, page) {
                    made += 1;
                    self.faulted += 1;
                }
            }
            add(N::FaultsMade, made as u64);
            static SAID: AtomicU64 = AtomicU64::new(0);
            let said = SAID.fetch_add(1, Relaxed);
            if said < 40 || said.is_multiple_of(100) {
                tracing::warn!(
                    frame,
                    pages = pages.len(),
                    made,
                    held = self.pages.have.len(),
                    "title memory by address: shaders touched pages that had no entry (those accesses read 0 or were dropped); those that are the title's have one now"
                );
            }
        }
    }

    /// What a by-address draw binds: the directory's and the faults' card
    /// addresses.
    #[derive(Clone, Copy)]
    pub(crate) struct Ready {
        pub(crate) directory: u64,
        pub(crate) faults: u64,
    }

    /// Before a draw or dispatch whose shader reads title memory by address,
    /// at translation: what `asks` ([`plan`]) names is made ready. Small
    /// buffers that come back are returned for the caller to declare
    /// written. None if there is no directory (the draw is left out).
    pub(crate) fn ready(asks: &[Ask], use_: Use, back: &mut Vec<(u64, u64)>) -> Option<Ready> {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            if FAILED.load(Relaxed) {
                return None;
            }
            match State::new() {
                Ok(s) => *guard = Some(s),
                Err(e) => {
                    FAILED.store(true, Relaxed);
                    tracing::warn!(%e, "title memory by address: no directory; its users are left out");
                    return None;
                }
            }
        }
        let s = guard.as_mut()?;
        s.frame();
        add(if use_ == Use::Reads { N::Reads } else { N::Builds }, 1);
        let buffers = BUFFERS.read().unwrap_or_else(|e| e.into_inner());
        let mut card = s.card();
        let (before, refusals) = (s.pages.have.len(), s.pages.refusals);
        for &ask in asks {
            match ask {
                Ask::Ready(at, len) => {
                    s.pages.ready(&mut card, &buffers, at, len);
                }
                Ask::Upload(at) => {
                    for page in upload_named(at) {
                        s.pages.map(&mut card, &buffers, page);
                    }
                }
                Ask::Back(start, len) => {
                    // Every page of it (old core `small`).
                    for page in start / PAGE..(start + len).div_ceil(PAGE) {
                        s.pages.map(&mut card, &buffers, page);
                    }
                    back.push((start, len));
                    add(N::Back, 1);
                }
                Ask::Open(at) => s.pages.open(&mut card, &buffers, at),
            }
        }
        add(N::Pages, (s.pages.have.len() - before) as u64);
        add(N::Refused, s.pages.refusals - refusals);
        Some(Ready { directory: s.directory, faults: s.faults })
    }

    /// The structures named in the upload memory holding `at` (old core
    /// `named_in_upload`): the first page of each.
    fn upload_named(at: u64) -> Vec<u64> {
        let Some((from, len)) = crate::memory::upload::block(at) else { return Vec::new() };
        // At most the old core's arena (4 MiB): its blocks never ran past one.
        let len = len.min(4 << 20);
        let mut bytes = vec![0u8; len as usize];
        crate::memory::read_title(from, &mut bytes);
        let words: Vec<u64> = bytes.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap_or([0; 8]))).collect();
        structures_named(&words)
    }

    /// The by-address line's numbers since the start: users that read,
    /// that store, faults noted and made, pages refused, small buffers
    /// declared back, entries made.
    pub(crate) fn counts() -> [u64; 7] {
        COUNTS.each_ref().map(|c| c.load(Relaxed))
    }

    /// Writes the run's views into the host view heap whose slot `base` is
    /// the run's first (`descriptor::host`, at the heap's making). False with
    /// no card side (the run stays null; by-address users are left out).
    pub(crate) fn write_run(device: &ID3D12Device, at: impl Fn(u32) -> D3D12_CPU_DESCRIPTOR_HANDLE, base: u32) -> bool {
        let Some(card) = crate::memory::card::card() else { return false };
        write_views(device, card.mirror(), crate::memory::mirror_capacity(), WINDOW, at, base);
        true
    }

    /// The run's views of `mirror` (`capacity` bytes) from slot `base`: a
    /// null raw view, then a raw view of each window (the harness's proof
    /// makes the same ones).
    pub fn write_views(device: &ID3D12Device, mirror: &ID3D12Resource, capacity: u64, window: u64, at: impl Fn(u32) -> D3D12_CPU_DESCRIPTOR_HANDLE, base: u32) {
        let raw = |first: u64, bytes: u64| D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: first / 4,
                    NumElements: (bytes / 4) as u32,
                    StructureByteStride: 0,
                    CounterOffsetInBytes: 0,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                },
            },
        };
        // SAFETY: slots of the run in a live heap; a null resource with a
        // description makes a null view.
        unsafe {
            device.CreateUnorderedAccessView(None, None, Some(&raw(0, 4)), at(base));
            for n in 0..run_in(capacity, window) - 1 {
                let first = u64::from(n) * window;
                let bytes = window.min(capacity - first);
                device.CreateUnorderedAccessView(mirror, None, Some(&raw(first, bytes)), at(base + 1 + n));
            }
        }
    }
}

#[cfg(test)]
mod tests;
