//! Two host queues (`--exp queues2`): the title's compute-queue submissions go
//! to a second host queue, with waits where the title's queues waited for
//! each other (`queues.txt` of the capture, written by the recorder).
//!
//! The game sends every title queue's work to one host queue, in the order
//! of its line (`queue::behind`); the console runs its compute queues next to
//! drawing. This sizes what running them side by side would give the card.
//!
//! What a submission on one host queue waits for on the other:
//! - the submission before it of the same title queue (a title queue runs in
//!   order);
//! - a title fence wait: the first signal of that fence reaching the value,
//!   earlier in the line (none in the frame: met before it);
//! - a title memory value wait: the last value written there at the end of a
//!   submission earlier in the line that meets it (none: met before it);
//! - a submission of our own outside the title's (`ours`): everything before
//!   it, and everything after it waits for it;
//! - copies of what the CPU wrote before it (the capture's deltas): the last
//!   submission on the other queue that names one of those buffers directly,
//!   and later ones that name them wait for it (`queues2-deltas-all`: every
//!   submission with copies waits for all before it).
//!
//! Experiments: `queues2` (a compute queue; submissions whose commands a
//! compute list cannot take stay on the drawing queue), `queues2-direct` (a
//! second drawing queue), `queues2-same` (the same plan, waits and signals
//! included, on the one queue: must give the single queue's times and
//! picture), `queues2-loose` (with `queues2`: also submissions whose
//! barriers name states only drawing has), `queues2-deltas-all`,
//! `queues2-touch` (also any two submissions naming the same buffer directly),
//! `queues2-title-only` (a bound: no waits for the copies of what the CPU
//! wrote; the picture may break).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Direct3D12::*;

use super::super::wire::{Barrier, Cmd, Delta, Frame, Loc, Part, Va};

/// Which host queue: 0 drawing, 1 the second.
pub(super) type Host = usize;

/// The plan for one frame.
#[derive(Debug, Default)]
pub(super) struct Plan {
    /// The host queue of each submission.
    pub host: Vec<Host>,
    /// For each submission, the submissions on the other host queue it waits
    /// for (only the last per queue matters; all are listed).
    pub waits: Vec<Vec<usize>>,
    /// Submissions some other-queue submission waits for: signalled after.
    pub signalled: Vec<bool>,
    pub notes: Vec<String>,
}

/// What a line of `queues.txt` names.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Tag {
    Title { queue: u32, kind: u32 },
    Ours,
}

struct Parsed {
    tags: Vec<Tag>,
    /// For each submission, others it must follow by the title's waits
    /// (any queue), and the reasons counted.
    deps: Vec<Vec<usize>>,
    counts: HashMap<&'static str, u64>,
}

fn word<'a>(w: &[&'a str], key: &str) -> Option<&'a str> {
    w.iter().position(|x| *x == key).and_then(|i| w.get(i + 1)).copied()
}

fn num<T: std::str::FromStr>(s: Option<&str>) -> Option<T> {
    s.and_then(|s| s.trim_start_matches(['q', 'f']).parse().ok())
}

fn hex(s: Option<&str>) -> Option<u64> {
    s.and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
}

/// `comparison: N, reference: R` of a value wait's text: whether `v` meets it
/// (the comparison functions' numbering, 1 never .. 8 always).
fn meets(text: &str, v: u64) -> bool {
    let field = |k: &str| {
        text.split(k)
            .nth(1)
            .and_then(|r| r.trim_start_matches([':', ' ']).split([',', ' ', '}']).next())
            .and_then(|n| n.parse::<u64>().ok())
    };
    let (Some(c), Some(r)) = (field("comparison"), field("reference")) else {
        return true;
    };
    match c {
        1 => false,
        2 => v < r,
        3 => v == r,
        4 => v <= r,
        5 => v > r,
        6 => v != r,
        7 => v >= r,
        _ => true,
    }
}

fn parse(text: &str, submits: usize, whole_runs: bool) -> Result<Parsed> {
    // Submissions of each run, in order of the runs.
    let mut sizes: Vec<usize> = Vec::new();
    for line in text.lines() {
        if line.starts_with("run ") {
            sizes.push(0);
        } else if line.starts_with("submit ") && !line.contains(" ours ") {
            if let Some(n) = sizes.last_mut() {
                *n += 1;
            }
        }
    }
    let mut tags = vec![Tag::Ours; submits];
    let mut deps: Vec<Vec<usize>> = vec![Vec::new(); submits];
    let mut counts: HashMap<&'static str, u64> = HashMap::new();
    // Per title queue: its last submission so far; what its next run waits
    // for.
    let mut last: HashMap<u32, usize> = HashMap::new();
    let mut pending: HashMap<u32, Vec<usize>> = HashMap::new();
    // Waits taken along by a run (`how joined`): they stand before one of
    // its later parts, so they hold its second submission on (or its first,
    // if it has one).
    let mut joined: HashMap<u32, Vec<usize>> = HashMap::new();
    // Submissions of the current run so far.
    let mut in_run = 0usize;
    // Signals: (fence, value, submission after which, or None: before the
    // frame's first of that queue).
    let mut signals: Vec<(u32, u64, Option<usize>)> = Vec::new();
    // End-of-list writes by address: (value, the run they belong to: its
    // submissions are filled in as they come).
    let mut writes: Vec<(u64, u64, usize)> = Vec::new();
    let mut runs: Vec<Option<usize>> = Vec::new();
    // The run being sent: its queue and number.
    let mut run: Option<(u32, usize)> = None;
    let mut seen = 0usize;
    for line in text.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        let Some(&first) = w.first() else { continue };
        if first.starts_with('#') {
            continue;
        }
        let queue = w.get(1).and_then(|q| q.strip_prefix('q')).and_then(|q| q.parse::<u32>().ok());
        match first {
            "run" => {
                let q = queue.context("run without a queue")?;
                runs.push(None);
                run = Some((q, runs.len() - 1));
                in_run = 0;
                if sizes.get(runs.len() - 1).copied().unwrap_or(0) < 2 || whole_runs {
                    // Into the first submission with the others.
                    if let Some(j) = joined.remove(&q) {
                        pending.entry(q).or_default().extend(j);
                    }
                }
            }
            "write" => {
                let (Some(q), Some(at), Some(v)) = (queue, hex(word(&w, "at")), num::<u64>(word(&w, "value"))) else {
                    continue;
                };
                if let Some((rq, r)) = run
                    && rq == q
                {
                    writes.push((at, v, r));
                }
            }
            "submit" => {
                let n: usize = w.get(1).and_then(|n| n.parse().ok()).context("submit without a number")?;
                if n >= submits {
                    bail!("queues.txt names submission {n}, the capture has {submits}");
                }
                seen += 1;
                if w.get(2) == Some(&"ours") {
                    tags[n] = Tag::Ours;
                    run = None;
                    continue;
                }
                let q = w.get(2).and_then(|q| q.strip_prefix('q')).and_then(|q| q.parse().ok()).context("queue")?;
                let kind = num::<u32>(word(&w, "kind")).context("kind")?;
                tags[n] = Tag::Title { queue: q, kind };
                if let Some(&before) = last.get(&q) {
                    deps[n].push(before);
                }
                if let Some(p) = pending.remove(&q) {
                    deps[n].extend(p);
                }
                if in_run == 1
                    && let Some(j) = joined.remove(&q)
                {
                    deps[n].extend(j);
                }
                in_run += 1;
                last.insert(q, n);
                if let Some((rq, r)) = run
                    && rq == q
                {
                    runs[r] = Some(n);
                }
            }
            "signal" => {
                let (Some(q), Some(f), Some(v)) = (queue, num::<u32>(word(&w, "fence")), num::<u64>(word(&w, "value"))) else {
                    continue;
                };
                signals.push((f, v, last.get(&q).copied()));
            }
            "wait" => {
                let (Some(q), Some(f), Some(v)) = (queue, num::<u32>(word(&w, "fence")), num::<u64>(word(&w, "value"))) else {
                    continue;
                };
                let to = if word(&w, "how") == Some("joined") { &mut joined } else { &mut pending };
                match signals.iter().find(|s| s.0 == f && s.1 >= v) {
                    Some(&(_, _, Some(after))) => {
                        to.entry(q).or_default().push(after);
                        *counts.entry("fence waits matched to a signal in the frame").or_default() += 1;
                    }
                    Some(&(_, _, None)) => {
                        *counts.entry("fence waits for a signal before the queue's first submission").or_default() += 1;
                    }
                    None => *counts.entry("fence waits met before the frame").or_default() += 1,
                }
            }
            "value-wait" => {
                let (Some(q), Some(at)) = (queue, hex(word(&w, "at"))) else { continue };
                let found = writes
                    .iter()
                    .rev()
                    .find(|(a, v, _)| *a == at && meets(line, *v))
                    .map(|&(_, _, r)| r);
                let to = if word(&w, "how") == Some("joined") { &mut joined } else { &mut pending };
                match found.map(|r| runs[r]) {
                    Some(Some(after)) => {
                        to.entry(q).or_default().push(after);
                        *counts.entry("value waits matched to a write in the frame").or_default() += 1;
                    }
                    Some(None) => *counts.entry("value waits matched to a run without submissions").or_default() += 1,
                    None => *counts.entry("value waits met before the frame").or_default() += 1,
                }
            }
            _ => {}
        }
    }
    if seen != submits {
        bail!("queues.txt names {seen} submissions, the capture has {submits}");
    }
    Ok(Parsed { tags, deps, counts })
}

/// Pipelines that are not compute pipelines.
fn graphics_pipelines(frame: &Frame) -> HashSet<u32> {
    frame
        .pipelines
        .iter()
        .filter(|p| {
            p.parts.iter().any(|part| {
                matches!(part, Part::Code { kind, .. } if *kind != D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS.0)
            })
        })
        .map(|p| p.id)
        .collect()
}

/// States a compute list cannot name in a barrier.
const DRAWING_STATES: i32 = 0x2 | 0x4 | 0x10 | 0x20 | 0x80 | 0x100 | 0x1000 | 0x2000 | 0x100_0000;

/// Why a compute list cannot take the commands, or None.
fn not_compute(cmds: &[Cmd], graphics: &HashSet<u32>, dispatch_only: &HashSet<u32>, loose: bool) -> Option<&'static str> {
    for c in cmds {
        let why = match c {
            Cmd::Draw { .. } | Cmd::DrawIndexed { .. } | Cmd::DispatchMesh { .. } => "draws",
            Cmd::Resolve { .. } | Cmd::ResolveRegion { .. } => "resolves",
            Cmd::Topology { .. }
            | Cmd::Viewports { .. }
            | Cmd::Scissors { .. }
            | Cmd::BlendFactor { .. }
            | Cmd::StencilRef { .. }
            | Cmd::IndexBuffer { .. }
            | Cmd::VertexBuffers { .. }
            | Cmd::Targets { .. }
            | Cmd::DepthBounds { .. } => "drawing state",
            Cmd::ClearDepth { .. } | Cmd::ClearTarget { .. } | Cmd::Discard { .. } => "clears",
            Cmd::RootSignature { graphics: true, .. }
            | Cmd::Table { graphics: true, .. }
            | Cmd::Constants { graphics: true, .. }
            | Cmd::RootView { graphics: true, .. } => "drawing root arguments",
            Cmd::Pipeline { pso } if graphics.contains(pso) => "a drawing pipeline",
            Cmd::Indirect { signature, .. } if !dispatch_only.contains(signature) => "indirect draws",
            Cmd::BeginQuery { kind, .. } | Cmd::EndQuery { kind, .. }
                if *kind != D3D12_QUERY_TYPE_TIMESTAMP.0 =>
            {
                "queries"
            }
            Cmd::Barriers { all } if !loose => {
                let drawing = all.iter().any(|b| {
                    matches!(b, Barrier::Transition { before, after, .. }
                        if (before | after) & DRAWING_STATES != 0)
                });
                if drawing { "barriers naming drawing states" } else { continue }
            }
            _ => continue,
        };
        return Some(why);
    }
    None
}

/// Buffers a command names directly (not through views).
fn named(c: &Cmd, out: &mut HashSet<u32>) {
    let mut va = |v: &Va| {
        if let Va::At { res, .. } = v {
            out.insert(*res);
        }
    };
    match c {
        Cmd::RootView { va: v, .. } => va(v),
        Cmd::IndexBuffer { view: Some((v, _, _)) } => va(v),
        Cmd::VertexBuffers { views: Some(views), .. } => views.iter().for_each(|(v, _, _)| va(v)),
        Cmd::WriteImmediate { all } => all.iter().for_each(|(v, _, _)| va(v)),
        Cmd::Indirect { args, count, .. } => {
            out.insert(*args);
            out.insert(*count);
        }
        Cmd::CopyBuffer { dst, src, .. } | Cmd::CopyResource { dst, src } => {
            out.insert(*dst);
            out.insert(*src);
        }
        Cmd::CopyTexture { dst, src, .. } => {
            for l in [dst, src] {
                match l {
                    Loc::Sub { res, .. } | Loc::Placed { res, .. } => out.insert(*res),
                };
            }
        }
        Cmd::ResolveQuery { dst, .. } => {
            out.insert(*dst);
        }
        _ => {}
    }
}

/// The plan for `submits` (each submission's lists' commands), from the
/// capture's `queues.txt`.
pub(super) fn plan(
    folder: &Path,
    frame: &Frame,
    submits: &[Vec<Vec<Cmd>>],
    deltas: &[Vec<(Delta, u64)>],
    exps: &[String],
) -> Result<Plan> {
    let has = |n: &str| exps.iter().any(|e| e == n);
    let text = std::fs::read_to_string(folder.join("queues.txt"))
        .context("queues2 needs the capture's queues.txt (a recorder with title queue notes)")?;
    let parsed = parse(&text, submits.len(), has("queues2-whole-runs"))?;
    let graphics = graphics_pipelines(frame);
    let dispatch_only: HashSet<u32> = frame
        .signatures
        .iter()
        .filter(|s| {
            s.args.iter().any(|a| a[0] == D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH.0 as u32)
                && s.args.iter().all(|a| {
                    ![
                        D3D12_INDIRECT_ARGUMENT_TYPE_DRAW.0,
                        D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED.0,
                        D3D12_INDIRECT_ARGUMENT_TYPE_VERTEX_BUFFER_VIEW.0,
                        D3D12_INDIRECT_ARGUMENT_TYPE_INDEX_BUFFER_VIEW.0,
                        D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH.0,
                    ]
                    .contains(&(a[0] as i32))
                })
        })
        .map(|s| s.id)
        .collect();
    let compute_list = !has("queues2-direct") && !has("queues2-same");
    let loose = has("queues2-loose");
    let n = submits.len();
    let mut host = vec![0; n];
    let mut kept: HashMap<&'static str, u64> = HashMap::new();
    let mut moved = 0;
    for (i, lists) in submits.iter().enumerate() {
        let Tag::Title { kind, .. } = parsed.tags[i] else { continue };
        if kind != D3D12_COMMAND_LIST_TYPE_COMPUTE.0 as u32 {
            continue;
        }
        if compute_list
            && let Some(why) = lists.iter().find_map(|cmds| not_compute(cmds, &graphics, &dispatch_only, loose))
        {
            *kept.entry(why).or_default() += 1;
            continue;
        }
        host[i] = 1;
        moved += 1;
    }
    // Dependencies of any kind; the ones across host queues are the waits.
    let mut deps = parsed.deps.clone();
    // Ours: after everything before, before everything after.
    let mut last_ours: Option<usize> = None;
    for i in 0..n {
        if parsed.tags[i] == Tag::Ours {
            deps[i].extend(0..i);
            last_ours = Some(i);
        } else if let Some(o) = last_ours {
            deps[i].push(o);
        }
    }
    // Copies of what the CPU wrote, against buffers named directly.
    let names: Vec<HashSet<u32>> = submits
        .iter()
        .map(|lists| {
            let mut s = HashSet::new();
            lists.iter().flatten().for_each(|c| named(c, &mut s));
            s
        })
        .collect();
    let written: Vec<HashSet<u32>> = (0..n)
        .map(|i| deltas.get(i).map(|d| d.iter().map(|(d, _)| d.res).collect()).unwrap_or_default())
        .collect();
    let mut delta_deps = 0u64;
    for i in 0..n {
        for j in 0..i {
            if host[i] == host[j] {
                continue;
            }
            let conflict = if has("queues2-title-only") {
                // A bound: the title's own waits only.
                false
            } else if has("queues2-deltas-all") {
                !written[i].is_empty()
            } else {
                !written[i].is_disjoint(&names[j])
                    || !written[i].is_disjoint(&written[j])
                    || !written[j].is_disjoint(&names[i])
                    || (has("queues2-touch") && !names[i].is_disjoint(&names[j]))
            };
            if conflict {
                deps[i].push(j);
                delta_deps += 1;
            }
        }
    }
    let title_cross = (0..n)
        .filter(|&i| parsed.deps[i].iter().any(|&j| host[j] != host[i]))
        .count();
    let mut waits = vec![Vec::new(); n];
    let mut signalled = vec![false; n];
    let mut cross = 0;
    for i in 0..n {
        // Only the last on the other queue matters (it runs in order).
        if let Some(&j) = deps[i].iter().filter(|&&j| j < i && host[j] != host[i]).max() {
            waits[i].push(j);
            signalled[j] = true;
            cross += 1;
        }
        if deps[i].iter().any(|&j| j >= i) {
            bail!("submission {i} would wait for a later one: the line's order is broken");
        }
    }
    let mut notes = vec![format!(
        "queues2: {moved} of {n} submissions to the second queue ({}); {cross} waits across queues; {} signals",
        if compute_list { "a compute queue" } else if has("queues2-same") { "the same queue: a check" } else { "a second drawing queue" },
        signalled.iter().filter(|s| **s).count()
    )];
    let mut c: Vec<_> = parsed.counts.iter().collect();
    c.sort();
    notes.push(format!(
        "queues2: title waits: {c:?}; submissions waiting across queues by the title's order alone {title_cross}; buffer conflicts of CPU-written copies {delta_deps}"
    ));
    let line: Vec<String> = (0..n)
        .map(|i| format!("{i}{}{}", if host[i] == 1 { "c" } else { "" }, waits[i].first().map(|j| format!("<{j}")).unwrap_or_default()))
        .collect();
    notes.push(format!("queues2: plan (c = second queue, <j = waits for j): {}", line.join(" ")));
    if !kept.is_empty() {
        let mut k: Vec<_> = kept.iter().collect();
        k.sort();
        notes.push(format!("queues2: compute-queue submissions kept on the drawing queue: {k:?}"));
    }
    Ok(Plan { host, waits, signalled, notes })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "# x
queues 2
signal q1 kind 0 fence f1 value 5 how line
run q1 kind 0 parts 1 lists 2
write q1 at 0x100 bytes 8 value 7
submit 0 q1 kind 0 lists 1
submit 1 q1 kind 0 lists 1
signal q1 kind 0 fence f1 value 6 how joined
value-wait q2 kind 2 at 0x100 bytes 8 how line (ValueWait { address: 256, comparison: 7, reference: 7, wide: true })
wait q2 kind 2 fence f1 value 6 how joined
run q2 kind 2 parts 1 lists 1
submit 2 q2 kind 2 lists 1
signal q2 kind 2 fence f2 value 1 how joined
wait q1 kind 0 fence f2 value 1 how line
run q1 kind 0 parts 1 lists 1
submit 3 q1 kind 0 lists 1
submit 4 ours lists 1
";

    #[test]
    fn waits_are_found() {
        let p = parse(TEXT, 5, false).unwrap();
        assert_eq!(p.tags[2], Tag::Title { queue: 2, kind: 2 });
        assert_eq!(p.tags[4], Tag::Ours);
        // The value write and the fence signal both come after submission 1.
        assert!(p.deps[2].contains(&1));
        assert!(p.deps[3].contains(&2) && p.deps[3].contains(&1));
        assert!(meets("comparison: 7, reference: 7", 7));
        assert!(!meets("comparison: 7, reference: 8,", 7));
        assert!(parse(TEXT, 6, false).is_err());
    }
}
