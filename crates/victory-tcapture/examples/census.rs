//! `cargo run --release -p victory-tcapture --example census -- <capture folder>`: a call census of a
//! title-side capture, natively (no core, no Wine). Prints methods by call count (whole file, the journal
//! outside windows, the windows, the pre-roll), and for every list submitted in a window: how often, its
//! resets, and the calls recorded on it in the capture, so that a list submitted without being recorded
//! again shows up. Prints counts and method names only (object addresses are numbered, not shown), so its
//! output carries no title data beyond public API names. Fence it: `scripts/heavy.sh tool -- ...`.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use victory_tcapture::read::{self, Record};
use victory_tcapture::schema::{FLAG_PREROLL, FLAG_WINDOW};
use victory_tcapture::{KIND_LIST, MARK_PRESENT, MARK_START};

#[derive(Default)]
struct ListSeen {
    /// Number in order of first sight (for the report, instead of its address).
    n: usize,
    resets: u64,
    resets_in_window: u64,
    /// Calls recorded on it since its last reset, by method (or since first sight).
    since_reset: BTreeMap<String, u64>,
    /// Submissions in a window: (frame, calls recorded since its last reset at that moment).
    submitted: Vec<(u32, u64)>,
    /// What it held at its first submission in a window.
    first_contents: BTreeMap<String, u64>,
    /// Calls recorded on it in the pre-roll and the windows, all.
    recorded: u64,
    /// Where it was submitted in a window: (queue number, place in the call, lists in the call, method).
    places: Vec<(usize, usize, usize, String)>,
}

fn main() {
    let dir = std::env::args().nth(1).expect("usage: census <capture folder>");
    let mut rd = read::open(&Path::new(&dir).join("calls.bin")).expect("open calls.bin");
    let mut all: BTreeMap<String, u64> = BTreeMap::new();
    let mut journal: BTreeMap<String, u64> = BTreeMap::new();
    let mut window: BTreeMap<String, u64> = BTreeMap::new();
    let mut preroll: BTreeMap<String, u64> = BTreeMap::new();
    let mut lists: HashMap<u64, ListSeen> = HashMap::new();
    let mut queues: HashMap<u64, usize> = HashMap::new();
    let mut frame = 0u32;
    let mut in_window = false;
    let (mut records, mut bad) = (0u64, 0u64);
    while let Some((_, rec)) = rd.next() {
        records += 1;
        let rec = match rec {
            Ok(r) => r,
            Err(_) => {
                bad += 1;
                continue;
            }
        };
        match rec {
            Record::Mark(m) if m.kind == MARK_START => {
                in_window = true;
                frame = 1;
            }
            Record::Mark(m) if m.kind == MARK_PRESENT => frame += 1,
            Record::Call(c) => {
                let name = rd.name(&c);
                *all.entry(name.clone()).or_default() += 1;
                if c.flags & FLAG_PREROLL != 0 {
                    *preroll.entry(name.clone()).or_default() += 1;
                } else if c.flags & FLAG_WINDOW != 0 {
                    *window.entry(name.clone()).or_default() += 1;
                } else {
                    *journal.entry(name.clone()).or_default() += 1;
                }
                let kind = rd.tables.get(c.table as usize).map(|t| t.kind);
                let next = lists.len();
                if kind == Some(KIND_LIST) {
                    let l = lists.entry(c.args[0]).or_insert_with(|| ListSeen { n: next, ..Default::default() });
                    l.recorded += 1;
                    if name.ends_with(" Reset") || name.ends_with(" ResetX") {
                        l.resets += 1;
                        l.resets_in_window += u64::from(c.flags & FLAG_WINDOW != 0);
                        l.since_reset.clear();
                    } else {
                        *l.since_reset.entry(name.clone()).or_default() += 1;
                    }
                } else if name.contains("ExecuteCommandLists") && c.flags & (FLAG_WINDOW | FLAG_PREROLL) != 0 {
                    let count = c.args.get(1).copied().unwrap_or(0) as usize;
                    let ptrs = c.blob(2).unwrap_or(&[]);
                    for i in 0..count.min(ptrs.len() / 8) {
                        let at = u64::from_le_bytes(ptrs[i * 8..i * 8 + 8].try_into().unwrap());
                        let next = lists.len();
                        let l = lists.entry(at).or_insert_with(|| ListSeen { n: next, ..Default::default() });
                        let held: u64 = l.since_reset.values().sum();
                        if c.flags & FLAG_WINDOW != 0 {
                            let qn = queues.len();
                            let q = *queues.entry(c.args[0]).or_insert(qn);
                            l.places.push((q, i, count, name.clone()));
                            if l.submitted.is_empty() {
                                l.first_contents = l.since_reset.clone();
                            }
                            l.submitted.push((frame, held));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let _ = in_window;
    println!("records {records}, unreadable {bad}, frames seen in windows {frame}");
    for (title, counts) in [("whole file", &all), ("journal (outside windows)", &journal), ("windows", &window), ("pre-roll", &preroll)] {
        let mut v: Vec<_> = counts.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        println!("\n== calls by method, {title}: {} calls, {} methods", v.iter().map(|x| *x.1).sum::<u64>(), v.len());
        for (k, n) in v {
            println!("{n:>10}  {k}");
        }
    }
    let mut sub: Vec<&ListSeen> = lists.values().filter(|l| !l.submitted.is_empty()).collect();
    sub.sort_by_key(|l| l.n);
    println!("\n== lists submitted in windows: {}", sub.len());
    println!("   (list #, submissions in windows, frames, resets in capture (in windows), calls recorded in capture, calls held at each submission)");
    for l in &sub {
        let frames: Vec<u32> = l.submitted.iter().map(|s| s.0).collect();
        let held: Vec<u64> = l.submitted.iter().map(|s| s.1).collect();
        println!("   #{:<5} {:>3} {:?} resets {} ({}) recorded {} held {:?}", l.n, l.submitted.len(), frames, l.resets, l.resets_in_window, l.recorded, held);
    }
    let again: Vec<&&ListSeen> = sub.iter().filter(|l| l.submitted.len() > 1 && l.resets_in_window == 0).collect();
    println!("\n== submitted more than once in the windows with no reset in them: {}", again.len());
    for l in again {
        println!("   #{}: {} submissions, recorded in capture {}, submitted at (queue #, place, of, method) {:?}, held at first submission:", l.n, l.submitted.len(), l.recorded, l.places);
        for (k, n) in &l.first_contents {
            println!("      {n:>6}  {k}");
        }
    }
}
