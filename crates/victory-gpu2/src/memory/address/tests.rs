//! Title memory by address (M3): the old core's rule, natively. Each test
//! names the old core's code it follows (`victory-gpu/src/memory.rs`).

use std::collections::{HashMap, HashSet};

use super::*;

const G: u64 = 1 << 30;

// ---------------------------------------------------------------- entries

#[test]
fn a_page_s_entry_is_its_window_and_the_offset_in_it() {
    // Window 0 is copy 1 (slot base + 1); the offset is in the window.
    assert_eq!(entry(0x2_0000, 32, false), Some([1, 0x2_0000]));
    assert_eq!(entry(WINDOW + 0x5_0000, 32, false), Some([2, 0x5_0000]));
    assert_eq!(entry(31 * WINDOW + WINDOW - PAGE, 32, false), Some([32, (WINDOW - PAGE) as u32]));
    // Past the run's windows: none (the page reads 0, as a page with no copy).
    assert_eq!(entry(32 * WINDOW, 32, false), None);
    // Closed: the number carries the mark, and the shader's mask takes it off.
    let [n, at] = entry(WINDOW + PAGE, 32, true).unwrap();
    assert_eq!((n & !MEMORY_READ_ONLY, n & MEMORY_READ_ONLY != 0, at), (2, true, PAGE as u32));
    assert!((n as i32) < 0, "the shader takes a closed page by the sign");
}

#[test]
fn the_run_is_a_null_view_and_one_view_a_window() {
    // (512 MiB windows: a 4 GiB view reads zeros on this stack.)
    assert_eq!(WINDOW, 512 << 20);
    assert_eq!(run(128 * G), 257);
    assert_eq!(run(4 * G), 9);
    assert_eq!(run(4 * G + 1), 10, "a part window is a window");
    assert_eq!(run_in(4 * G, 4 * G), 2);
}

#[test]
fn pages_below_4_gib_and_the_last_entry_are_never_given_one() {
    assert!(!possible(0));
    assert!(!possible(0xFFFF));
    assert!(possible(0x1_0000));
    assert!(possible(u64::from(MEMORY_PAGES) - 2));
    assert!(!possible(u64::from(MEMORY_PAGES) - 1), "addresses past the directory read the last entry");
    assert!(!possible(u64::from(MEMORY_PAGES)));
}

#[test]
fn faults_are_taken_out_sorted_and_the_sink_is_left() {
    let mut words = vec![0u32; 8];
    words[0] = 77; // the sink: lanes that do not run write there
    words[2] = 0x3_0005;
    words[5] = 0x1_0002;
    assert_eq!(take_faults(&mut words), vec![0x1_0002, 0x3_0005]);
    assert_eq!(words, vec![77, 0, 0, 0, 0, 0, 0, 0]);
    assert!(take_faults(&mut words).is_empty());
}

#[test]
fn structures_named_in_upload_memory_are_their_first_pages_once() {
    let a = 5 << 32 | 0x12_3400; // on 256 bytes, in [4 GiB, 128 GiB)
    let words = [
        a,
        a + 0x100, // the same page: once
        a + 4,     // not on 256 bytes
        (6 << 32) + 0x40, // not on 256 bytes (on 16)
        1 << 37,   // past 2^37
        0xFFFF_FF00,
        (3 << 32) + 7 * PAGE,
    ];
    assert_eq!(structures_named(&words), vec![a / PAGE, ((3 << 32) + 7 * PAGE) / PAGE]);
}

// ---------------------------------------------------------------- title buffers

#[test]
fn a_range_is_in_a_buffer_only_wholly() {
    let mut b = Buffers::default();
    b.add(1, 0x10_0000, 0x2_0000);
    assert_eq!(b.in_buffer(0x10_0000, 0x2_0000), Some((0x10_0000, 0x2_0000)));
    assert_eq!(b.in_buffer(0x11_ffff, 1), Some((0x10_0000, 0x2_0000)));
    assert_eq!(b.in_buffer(0x11_ffff, 2), None, "past its end");
    assert_eq!(b.in_buffer(0xF_ffff, 1), None, "before it");
    // Two at one place (aliases): either holds it.
    b.add(2, 0x10_0000, 0x1000);
    assert!(b.in_buffer(0x10_0800, 1).is_some());
    assert_eq!(b.in_buffer(0x10_8000, 1), Some((0x10_0000, 0x2_0000)), "the one that reaches");
    b.remove(1, 0x10_0000);
    assert_eq!(b.in_buffer(0x10_8000, 1), None);
    assert_eq!(b.in_buffer(0x10_0800, 1), Some((0x10_0000, 0x1000)));
}

#[test]
fn only_the_64_nearest_starts_are_looked_at_as_in_the_old_core() {
    let mut b = Buffers::default();
    b.add(0, 0, 1 << 40);
    for i in 1..=64 {
        b.add(i, i as u64 * 16, 8);
    }
    assert_eq!(b.in_buffer(64 * 16 + 12, 1), None, "the big one is 65 starts away");
    b.remove(64, 64 * 16);
    assert_eq!(b.in_buffer(64 * 16 + 12, 1), Some((0, 1 << 40)));
}

// ---------------------------------------------------------------- plan

/// `plan` with a fresh list (every key first) and the given buffers.
fn plan_of(constants: &[u32], addresses: &[u64], written: &[u64], use_: Use, buffers: &Buffers) -> Vec<Ask> {
    let mut seen = HashSet::new();
    plan(constants, addresses, written, use_, |k, key| seen.insert((k, key)), |at| buffers.in_buffer(at, 1))
}

#[test]
fn a_reader_makes_ready_constant_addresses_and_one_page_of_each_view_it_takes() {
    let b = Buffers::default();
    // (low, high): a title address in two constants; high in 1..=0x1F.
    let asks = plan_of(&[0x2345_6780, 0x3, 0x0200_0000], &[0x7_0000_0000, 0, 0x1234], &[], Use::Reads, &b);
    assert_eq!(
        asks,
        vec![
            Ask::Ready(0x3_2345_6780, 1),
            // (0x0200_0000 in 256-byte units is a storing program's alone;
            // addresses below 4 GiB are not looked at.)
            Ask::Ready(0x7_0000_0000, PAGE),
        ]
    );
    // A high dword of 0 or past 0x1F, or a low dword below 64 KiB: no address.
    assert!(plan_of(&[0x2345_6780, 0, 0x2345_6780, 0x20, 0xFFFF, 1], &[], &[], Use::Reads, &b).is_empty());
    // The low dword's floor is 64 KiB, itself included.
    assert_eq!(plan_of(&[0x1_0000, 1], &[], &[], Use::Reads, &b), vec![Ask::Ready(0x1_0001_0000, 1)]);
}

#[test]
fn a_view_in_a_buffer_brings_its_page_and_what_upload_memory_names() {
    let mut b = Buffers::default();
    b.add(1, 0x5_0000_0000, 0x1000);
    let asks = plan_of(&[], &[0x5_0000_0010], &[], Use::Reads, &b);
    assert_eq!(asks, vec![Ask::Ready(0x5_0000_0010, 1), Ask::Upload(0x5_0000_0010)]);
}

#[test]
fn each_page_and_address_is_made_ready_once_a_list() {
    let b = Buffers::default();
    let mut seen = HashSet::new();
    let mut go = |c: &[u32], a: &[u64]| plan(c, a, &[], Use::Reads, |k, key| seen.insert((k, key)), |at| b.in_buffer(at, 1));
    assert_eq!(go(&[0x10_0000, 2], &[0x6_0000_0000]).len(), 2);
    // The same pages again (another place in them): nothing.
    assert!(go(&[0x10_0100, 2], &[0x6_0000_8000]).is_empty());
    // A constant's page and a view's page are kept apart (kinds 1 and 2).
    assert_eq!(go(&[0, 6], &[0x2_0010_0000]), vec![Ask::Ready(0x2_0010_0000, PAGE)]);
}

#[test]
fn a_storing_program_brings_its_root_views_and_its_256_byte_constants() {
    let b = Buffers::default();
    let asks = plan_of(&[0x0300_0000], &[0x8_0000_0000], &[], Use::Builds { back: true }, &b);
    assert_eq!(asks, vec![Ask::Ready(0x3_0000_0000, 1), Ask::Ready(0x8_0000_0000, VIEW)]);
}

#[test]
fn a_written_view_outside_buffers_brings_4_mib_and_opens() {
    let b = Buffers::default();
    let at = 0x9_0000_0000;
    let asks = plan_of(&[], &[at], &[at], Use::Builds { back: true }, &b);
    assert_eq!(asks, vec![Ask::Open(at), Ask::Ready(at, BUILT), Ask::Ready(at, VIEW)]);
}

#[test]
fn only_small_buffers_a_storing_program_writes_come_back() {
    let mut b = Buffers::default();
    let (small, big) = (0x9_0000_0000, 0xA_0000_0000);
    b.add(1, small, BACK);
    b.add(2, big, BACK + 1);
    let asks = plan_of(&[], &[small + 8, big], &[small + 8, big], Use::Builds { back: true }, &b);
    assert_eq!(
        asks,
        vec![
            Ask::Back(small, BACK),
            Ask::Open(small + 8),
            Ask::Ready(small + 8, 1),
            Ask::Upload(small + 8),
            // Too big: opened, not brought back.
            Ask::Open(big),
            Ask::Ready(big, 1),
            Ask::Upload(big),
        ]
    );
    // Declared again at every draw of the list (a piece's written ranges;
    // duplicates merge), while the rest is made ready once.
    let mut seen = HashSet::new();
    let mut go = || plan(&[], &[small + 8], &[small + 8], Use::Builds { back: true }, |k, key| seen.insert((k, key)), |at| b.in_buffer(at, 1));
    assert_eq!(go().len(), 4);
    assert_eq!(go(), vec![Ask::Back(small, BACK)]);
    // A program that stores by address but not otherwise: nothing comes back.
    let asks = plan_of(&[], &[small + 8], &[small + 8], Use::Builds { back: false }, &b);
    assert!(!asks.iter().any(|a| matches!(a, Ask::Back(..))));
    // A reader's root views are not its addresses (its written views are
    // never looked at).
    assert!(plan_of(&[], &[], &[small + 8], Use::Reads, &b).is_empty());
}

// ---------------------------------------------------------------- pages

/// A mirror where title address `a` is at mirror byte `a - BASE`, bound
/// where `bound` says, and every place may be refused.
struct Fake {
    bound: Box<dyn Fn(u64) -> bool>,
    entries: HashMap<u64, [u32; 2]>,
    places: usize,
    /// Added to every mirror place.
    shift: u64,
}

const BASE: u64 = 1 << 34;

impl Fake {
    fn all() -> Fake {
        Fake { bound: Box::new(|_| true), entries: HashMap::new(), places: 0, shift: 0 }
    }
}

impl Mirror for Fake {
    fn place(&mut self, address: u64, len: u64) -> Vec<Option<u64>> {
        self.places += 1;
        (0..len.div_ceil(PAGE)).map(|i| address + i * PAGE).map(|a| (self.bound)(a).then(|| a - BASE + self.shift)).collect()
    }
    fn write(&mut self, page: u64, entry: [u32; 2]) {
        self.entries.insert(page, entry);
    }
    fn windows(&self) -> u32 {
        32
    }
}

#[test]
fn a_page_outside_buffers_gets_an_open_entry_at_its_mirror_place() {
    let (mut p, mut m, b) = (Pages::default(), Fake::all(), Buffers::default());
    let page = (BASE + 5 * WINDOW + 3 * PAGE) / PAGE;
    assert!(p.map(&mut m, &b, page));
    assert_eq!(m.entries[&page], [6, (3 * PAGE) as u32]);
    assert_eq!(p.outside, 1);
    // Once: asked again, nothing is placed or written.
    let places = m.places;
    assert!(p.map(&mut m, &b, page));
    assert_eq!(m.places, places);
}

#[test]
fn a_page_in_a_buffer_brings_the_buffer_s_whole_pages_closed() {
    let (mut p, mut m, mut b) = (Pages::default(), Fake::all(), Buffers::default());
    // A buffer from mid-page to mid-page: its whole pages are 1..=3.
    let start = BASE + PAGE / 2;
    b.add(1, start, 4 * PAGE);
    assert!(p.map(&mut m, &b, BASE / PAGE + 2));
    let mut got: Vec<_> = m.entries.keys().map(|&k| k - BASE / PAGE).collect();
    got.sort_unstable();
    assert_eq!(got, vec![1, 2, 3]);
    assert!(m.entries.values().all(|e| e[0] & MEMORY_READ_ONLY != 0));
    assert_eq!(p.outside, 0);
    // The page it only starts in is no page of it: open, outside buffers.
    assert!(p.map(&mut m, &b, BASE / PAGE));
    assert_eq!(m.entries[&(BASE / PAGE)][0] & MEMORY_READ_ONLY, 0);
}

#[test]
fn opening_a_buffer_opens_its_entries_and_later_ones() {
    let (mut p, mut m, mut b) = (Pages::default(), Fake::all(), Buffers::default());
    b.add(1, BASE, 3 * PAGE);
    p.open(&mut m, &b, BASE + PAGE + 8);
    assert_eq!(m.entries.len(), 3);
    assert!(m.entries.values().all(|e| e[0] & MEMORY_READ_ONLY == 0), "{:?}", m.entries);
    assert!(p.have.values().all(|closed| !closed));
    // Opened once: a second open writes nothing.
    m.entries.clear();
    p.open(&mut m, &b, BASE);
    assert!(m.entries.is_empty());
}

#[test]
fn a_page_that_cannot_be_placed_is_refused_for_the_frame() {
    let (mut p, mut m, b) = (Pages::default(), Fake { bound: Box::new(|_| false), entries: HashMap::new(), places: 0, shift: 0 }, Buffers::default());
    let page = BASE / PAGE + 9;
    assert!(!p.map(&mut m, &b, page));
    assert!(!p.map(&mut m, &b, page));
    assert_eq!((m.places, p.refusals), (1, 1), "not placed again this frame");
    p.refused.clear();
    assert!(!p.map(&mut m, &b, page));
    assert_eq!(m.places, 2);
    assert!(m.entries.is_empty());
}

#[test]
fn ready_stops_at_the_first_page_that_cannot_have_one() {
    let unbound = BASE + 2 * PAGE;
    let (mut p, mut m, b) = (Pages::default(), Fake { bound: Box::new(move |a| a != unbound), entries: HashMap::new(), places: 0, shift: 0 }, Buffers::default());
    assert_eq!(p.ready(&mut m, &b, BASE + 8, 5 * PAGE), 2);
    assert!(!p.have.contains_key(&(BASE / PAGE + 3)), "pages after the refused one are not taken");
    // One byte into a page: that page.
    assert_eq!(p.ready(&mut m, &b, BASE + 3 * PAGE, 1), 1);
}

#[test]
fn pages_outside_buffers_stop_at_the_old_core_s_3_gib() {
    let (mut p, mut m, b) = (Pages::default(), Fake::all(), Buffers::default());
    p.outside = MOST - 1;
    assert!(p.map(&mut m, &b, BASE / PAGE));
    assert!(!p.map(&mut m, &b, BASE / PAGE + 1));
    assert_eq!(p.refusals, 0, "held to the cap, not refused");
    // Buffers' pages are not held to it.
    let mut b = Buffers::default();
    b.add(1, BASE + 4 * PAGE, PAGE);
    assert!(p.map(&mut m, &b, BASE / PAGE + 4));
}

#[test]
fn a_page_past_the_run_s_windows_gets_no_entry() {
    // A mirror placing the page at byte 32 * WINDOW: past the 32 windows.
    let (mut p, mut m, b) = (Pages::default(), Fake { shift: 32 * WINDOW, ..Fake::all() }, Buffers::default());
    assert!(!p.map(&mut m, &b, BASE / PAGE));
    assert!(m.entries.is_empty());
    assert_eq!(p.outside, 0);
}
