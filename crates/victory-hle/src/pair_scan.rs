//! Diagnostics (`VICTORY_PAIR_SCAN`; off by default): at the given seconds
//! after start (`VICTORY_PAIR_SCAN=30,90,150`), and with `notes` in the list
//! each time a file `trigger` appears in the folder `VICTORY_PAIR_SCAN_DIR`
//! names (gamelab writes it on a note starting with `scan`; the file's text
//! is the pass's label, it is removed when taken, and the next presented
//! frame is captured with it; a label starting `poke` also writes each float
//! 3840x2160 pair outside the image as 2560x1440), one pass over the title's
//! writable memory for adjacent width/height pairs of the 4K output
//! (3840, 2160) and of the 1440p one (2560, 1440), as two 32-bit integers or
//! two 32-bit floats. Each hit is logged with where it is (an offset in the
//! title's image, or an address in a private read-write region with the
//! region's base and size) and the eight words around it, to tell which of
//! the title's sizes follow the output and which stay at 4K. Nothing runs
//! when the variable is unset.
//!
//! Read with `ReadProcessMemory` in blocks: a region that goes away while it
//! is read is skipped. Regions are private, committed and plain read-write
//! (no guard pages); larger than `REGION_LIMIT` or past `TOTAL_LIMIT` in all
//! are left out and counted. `VICTORY_PAIR_SCAN_ALL=1` lifts both limits
//! (the title's large pools too, up to `ALL_LIMIT`).

use std::time::{Duration, Instant};

const REGION_LIMIT: usize = 512 << 20;
const TOTAL_LIMIT: usize = 8 << 30;
const ALL_LIMIT: usize = 48 << 30;
const BLOCK: usize = 4 << 20;
/// Hits logged per pass: of the 4K pairs, of the 1440p ones (all are counted).
const LOGGED_4K: usize = 3000;
const LOGGED_1440: usize = 100;

/// The limits a pass keeps: per region, and in all.
fn limits(all: bool) -> (usize, usize) {
    if all { (ALL_LIMIT, ALL_LIMIT) } else { (REGION_LIMIT, TOTAL_LIMIT) }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Pair {
    Int4k,
    Float4k,
    Int1440,
    Float1440,
}

impl Pair {
    const ALL: [Pair; 4] = [Pair::Int4k, Pair::Float4k, Pair::Int1440, Pair::Float1440];

    fn bytes(self) -> [u8; 8] {
        let (w, h): ([u8; 4], [u8; 4]) = match self {
            Pair::Int4k => (3840u32.to_le_bytes(), 2160u32.to_le_bytes()),
            Pair::Float4k => (3840f32.to_le_bytes(), 2160f32.to_le_bytes()),
            Pair::Int1440 => (2560u32.to_le_bytes(), 1440u32.to_le_bytes()),
            Pair::Float1440 => (2560f32.to_le_bytes(), 1440f32.to_le_bytes()),
        };
        let mut out = [0; 8];
        out[..4].copy_from_slice(&w);
        out[4..].copy_from_slice(&h);
        out
    }

    fn name(self) -> &'static str {
        match self {
            Pair::Int4k => "int 3840x2160",
            Pair::Float4k => "float 3840x2160",
            Pair::Int1440 => "int 2560x1440",
            Pair::Float1440 => "float 2560x1440",
        }
    }
}

/// Offsets (4-byte aligned) in `bytes` where a pair starts, with its kind.
pub(crate) fn scan_slice(bytes: &[u8]) -> Vec<(usize, Pair)> {
    let pairs = Pair::ALL.map(|p| (p, p.bytes()));
    let mut hits = Vec::new();
    let mut at = 0;
    while at + 8 <= bytes.len() {
        let word = &bytes[at..at + 8];
        for (pair, b) in &pairs {
            if word == b {
                hits.push((at, *pair));
            }
        }
        at += 4;
    }
    hits
}

/// Eight 32-bit words around `at` in `bytes` (from 12 bytes before), as hex.
fn around(bytes: &[u8], at: usize) -> String {
    let start = at.saturating_sub(12) & !3;
    let end = (start + 32).min(bytes.len());
    bytes[start..end]
        .chunks_exact(4)
        .map(|w| format!("{:08x}", u32::from_le_bytes(w.try_into().unwrap())))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(windows)]
fn read(at: usize, out: &mut [u8]) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut done = 0usize;
    // SAFETY: the kernel copies at most `out.len()` bytes into `out`, and
    // fails where nothing is mapped.
    let ok = unsafe {
        ReadProcessMemory(GetCurrentProcess(), at as *const _, out.as_mut_ptr().cast(), out.len(), &mut done)
    };
    ok != 0 && done == out.len()
}

/// Writes `bytes` at `at`; false where it cannot be written.
#[cfg(windows)]
fn write(at: usize, bytes: &[u8]) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: `bytes.len()` bytes of read-write memory the scan just read;
    // the kernel fails where nothing is mapped.
    unsafe {
        WriteProcessMemory(GetCurrentProcess(), at as *const _, bytes.as_ptr().cast(), bytes.len(), std::ptr::null_mut()) != 0
    }
}

/// A range to scan: start, length, and whether it is the title's image.
#[derive(Debug)]
pub(crate) struct Range {
    pub start: usize,
    pub len: usize,
    pub image: bool,
}

/// The writable ranges: the image's writable sections (from its headers at
/// `base`), then private committed read-write regions outside the image.
#[cfg(windows)]
pub(crate) fn ranges(base: usize, all: bool) -> (Vec<Range>, usize, usize) {
    let (region_limit, total_limit) = limits(all);
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualQuery,
    };
    let mut out = Vec::new();
    let mut image_end = base;
    if base != 0 {
        let mut head = vec![0u8; 4096];
        if read(base, &mut head) {
            let e = u32::from_le_bytes(head[0x3c..0x40].try_into().unwrap()) as usize;
            if e + 24 <= head.len() && &head[e..e + 4] == b"PE\0\0" {
                let sections = u16::from_le_bytes(head[e + 6..e + 8].try_into().unwrap()) as usize;
                let optional = u16::from_le_bytes(head[e + 20..e + 22].try_into().unwrap()) as usize;
                let size_of_image = u32::from_le_bytes(head[e + 24 + 56..e + 24 + 60].try_into().unwrap()) as usize;
                image_end = base + size_of_image;
                let first = e + 24 + optional;
                for i in 0..sections {
                    let s = first + i * 40;
                    if s + 40 > head.len() {
                        break;
                    }
                    let vsize = u32::from_le_bytes(head[s + 8..s + 12].try_into().unwrap()) as usize;
                    let va = u32::from_le_bytes(head[s + 12..s + 16].try_into().unwrap()) as usize;
                    let flags = u32::from_le_bytes(head[s + 36..s + 40].try_into().unwrap());
                    if flags & 0x8000_0000 != 0 && vsize != 0 {
                        out.push(Range { start: base + va, len: vsize, image: true });
                    }
                }
            }
        }
    }
    let (mut skipped, mut total) = (0usize, 0usize);
    let mut at = 0usize;
    loop {
        let mut info = std::mem::MaybeUninit::<MEMORY_BASIC_INFORMATION>::zeroed();
        // SAFETY: `info` is a buffer of the size passed.
        let got = unsafe { VirtualQuery(at as *const _, info.as_mut_ptr(), size_of::<MEMORY_BASIC_INFORMATION>()) };
        if got == 0 {
            break;
        }
        // SAFETY: VirtualQuery filled it.
        let info = unsafe { info.assume_init() };
        let start = info.BaseAddress as usize;
        let len = info.RegionSize;
        let inside_image = start < image_end && start + len > base;
        if info.State == MEM_COMMIT && info.Type == MEM_PRIVATE && info.Protect == PAGE_READWRITE && !inside_image {
            if len > region_limit || total + len > total_limit {
                skipped += len;
            } else {
                total += len;
                out.push(Range { start, len, image: false });
            }
        }
        match start.checked_add(len) {
            Some(next) if next > at => at = next,
            _ => break,
        }
    }
    (out, total, skipped)
}

/// One pass over `ranges`; returns the count of each kind.
#[cfg(windows)]
pub(crate) fn pass(base: usize, ranges: &[Range], mut found: impl FnMut(&Range, usize, Pair, &str)) -> [usize; 4] {
    let mut counts = [0usize; 4];
    let mut block = vec![0u8; BLOCK + 8];
    for range in ranges {
        let mut off = 0;
        while off < range.len {
            // Blocks overlap by 8 bytes so a pair across a seam is seen once.
            let len = (range.len - off).min(BLOCK + 8);
            let buf = &mut block[..len];
            if read(range.start + off, buf) {
                for (at, pair) in scan_slice(buf) {
                    if at >= BLOCK {
                        continue;
                    }
                    let i = Pair::ALL.iter().position(|p| *p == pair).unwrap();
                    counts[i] += 1;
                    let logged = if i < 2 { LOGGED_4K } else { LOGGED_1440 };
                    if counts[i] <= logged {
                        found(range, range.start + off + at, pair, &around(buf, at));
                    }
                }
            }
            off += BLOCK;
        }
    }
    let _ = base;
    counts
}

/// What asks for a pass: the seconds after start, and whether notes do.
fn schedule(text: &str) -> (Vec<u64>, bool) {
    let mut times: Vec<u64> = text.split(',').filter_map(|t| t.trim().parse().ok()).collect();
    times.sort_unstable();
    let notes = text.split(',').any(|t| t.trim().eq_ignore_ascii_case("notes"));
    (times, notes)
}

/// The label of a trigger waiting in `folder`, taking it (the file is
/// removed); `None` if there is none.
fn take_trigger(folder: &std::path::Path) -> Option<String> {
    let path = folder.join("trigger");
    let text = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    let label = text.trim();
    Some(if label.is_empty() { "scan".to_owned() } else { label.chars().take(60).collect() })
}

/// One pass, logged with `label`.
#[cfg(windows)]
fn run_pass(base: usize, label: &str) {
    // `poke`: float 3840x2160 pairs outside the image are written 2560x1440
    // (a test of whether the interface follows them; diagnostics only).
    let poke = label.starts_with("poke");
    let mut poked = 0usize;
    let t = Instant::now();
    let all = std::env::var("VICTORY_PAIR_SCAN_ALL").as_deref() == Ok("1");
    let (ranges, total, skipped) = ranges(base, all);
    let counts = pass(base, &ranges, |range, address, pair, words| {
        if poke && !range.image && pair == Pair::Float4k {
            let wrote = write(address, &Pair::Float1440.bytes());
            poked += usize::from(wrote);
            tracing::info!("pair scan {label}: float 3840x2160 at {address:#x} written 2560x1440: {wrote}");
        }
        if range.image {
            tracing::info!("pair scan {label}: {} in the image at +{:#x}: {words}", pair.name(), address - base);
        } else {
            tracing::info!(
                "pair scan {label}: {} at {address:#x} (region {:#x}, {} KB, +{:#x}): {words}",
                pair.name(),
                range.start,
                range.len >> 10,
                address - range.start
            );
        }
    });
    if poke {
        tracing::info!("pair scan {label}: {poked} float 3840x2160 pairs written 2560x1440");
    }
    tracing::info!(
        "pair scan {label}: {} ranges, {} MB private read-write scanned, {} MB left out; \
         {} {}, {} {}, {} {}, {} {}; {:.1} s",
        ranges.len(),
        total >> 20,
        skipped >> 20,
        counts[0],
        Pair::ALL[0].name(),
        counts[1],
        Pair::ALL[1].name(),
        counts[2],
        Pair::ALL[2].name(),
        counts[3],
        Pair::ALL[3].name(),
        t.elapsed().as_secs_f32()
    );
}

/// Starts the scans `VICTORY_PAIR_SCAN` asks for, if set.
#[cfg(windows)]
pub(crate) fn start(base: usize) {
    let Ok(text) = std::env::var("VICTORY_PAIR_SCAN") else {
        return;
    };
    let (mut times, notes) = schedule(&text);
    let folder = std::env::var_os("VICTORY_PAIR_SCAN_DIR").map(std::path::PathBuf::from).filter(|_| notes);
    if base == 0 || (times.is_empty() && folder.is_none()) {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let began = Instant::now();
        if let Some(folder) = &folder {
            // A trigger left by an earlier run is not this run's.
            let _ = std::fs::remove_file(folder.join("trigger"));
        }
        let _ = std::thread::Builder::new().name("victory-pair-scan".into()).spawn(move || {
            times.reverse();
            loop {
                let now = began.elapsed().as_secs();
                if times.last().is_some_and(|&at| at <= now) {
                    let at = times.pop().unwrap();
                    run_pass(base, &format!("at {at} s"));
                } else if let Some(label) = folder.as_deref().and_then(take_trigger) {
                    #[cfg(feature = "diagnostics")]
                    victory_gpu::capture_next_frame();
                    run_pass(base, &format!("{label} ({:.0} s after start)", began.elapsed().as_secs_f32()));
                } else if times.is_empty() && folder.is_none() {
                    return;
                } else {
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_and_seconds_are_read_from_the_variable() {
        assert_eq!(schedule("90, 30,notes"), (vec![30, 90], true));
        assert_eq!(schedule("NOTES"), (vec![], true));
        assert_eq!(schedule("30"), (vec![30], false));
    }

    /// A trigger is taken once (its file removed) with its label; an empty
    /// one is labelled `scan`; none waiting reads as none.
    #[test]
    fn a_trigger_is_taken_once_with_its_label() {
        let folder = std::env::temp_dir().join(format!("pair-scan-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        assert_eq!(take_trigger(&folder), None);
        std::fs::write(folder.join("trigger"), "scan-t42\n").unwrap();
        assert_eq!(take_trigger(&folder).as_deref(), Some("scan-t42"));
        assert_eq!(take_trigger(&folder), None);
        std::fs::write(folder.join("trigger"), "").unwrap();
        assert_eq!(take_trigger(&folder).as_deref(), Some("scan"));
        let _ = std::fs::remove_dir_all(&folder);
    }

    fn plant(buf: &mut [u8], at: usize, pair: Pair) {
        buf[at..at + 8].copy_from_slice(&pair.bytes());
    }

    #[test]
    fn pairs_are_found_where_planted_and_only_aligned() {
        let mut buf = vec![0u8; 256];
        plant(&mut buf, 16, Pair::Int4k);
        plant(&mut buf, 40, Pair::Float1440);
        plant(&mut buf, 100, Pair::Float4k);
        plant(&mut buf, 130, Pair::Int1440); // not 4-byte aligned: left out
        // Width alone, or the pair the other way round: not a hit.
        buf[200..204].copy_from_slice(&3840u32.to_le_bytes());
        buf[208..212].copy_from_slice(&2160u32.to_le_bytes());
        buf[212..216].copy_from_slice(&3840u32.to_le_bytes());
        assert_eq!(scan_slice(&buf), [(16, Pair::Int4k), (40, Pair::Float1440), (100, Pair::Float4k)]);
        assert_eq!(&around(&buf, 16)[27..44], "00000f00 00000870");
    }

    /// A pair planted in this process's own heap is found by a real pass,
    /// also across the seam between two blocks.
    #[cfg(windows)]
    #[test]
    fn a_pass_finds_a_pair_in_the_heap() {
        let mut buf = vec![0u8; BLOCK + 64];
        let seam = BLOCK - 4;
        plant(&mut buf, 8, Pair::Float4k);
        plant(&mut buf, seam, Pair::Int1440);
        let start = buf.as_ptr() as usize;
        let range = Range { start, len: buf.len(), image: false };
        let mut seen = Vec::new();
        let counts = pass(0, std::slice::from_ref(&range), |_, address, pair, _| seen.push((address - start, pair)));
        assert_eq!(seen, [(8, Pair::Float4k), (seam, Pair::Int1440)]);
        assert!(write(buf.as_mut_ptr() as usize + 8, &Pair::Float1440.bytes()));
        assert_eq!(buf[8..16], Pair::Float1440.bytes());
        assert_eq!(counts, [0, 1, 1, 0]);
        // The region walk lists the heap block that holds `buf`.
        let (all, _, _) = ranges(0, false);
        assert_eq!(limits(true), (ALL_LIMIT, ALL_LIMIT));
        assert_eq!(limits(false), (REGION_LIMIT, TOTAL_LIMIT));
        assert!(all.iter().any(|r| r.start <= start && start < r.start + r.len) || buf.len() > REGION_LIMIT);
    }
}
