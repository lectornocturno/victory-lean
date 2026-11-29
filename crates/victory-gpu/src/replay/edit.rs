//! Experiments on a list's commands: the same list with something left out
//! or put otherwise.

use std::collections::{HashMap, HashSet};

use super::wire::{ALL, Barrier, Cmd, NONE, Va, slot};

/// The buffer the clamped arguments of all clamp passes lie in, in lists
/// edited by [`clamps`].
pub const RESULTS: u32 = u32::MAX - 1;
/// The buffer texels are read back through (`play::pixel`).
pub const PROBE: u32 = u32::MAX - 2;
/// A buffer of the card's that depth goes through on the way there.
pub const SCRATCH: u32 = u32::MAX - 3;

const INDIRECT_ARGUMENT: i32 = 0x200;
const UNORDERED_ACCESS: i32 = 0x8;
const COPY_SOURCE: i32 = 0x800;

/// Drops what runs a pipeline of `psos`; how many commands that were.
pub fn skip_pipelines(cmds: Vec<Cmd>, psos: &HashSet<u32>) -> (Vec<Cmd>, u32) {
    let mut bound = NONE;
    let mut dropped = 0;
    let out = cmds
        .into_iter()
        .filter(|c| {
            if let Cmd::Pipeline { pso } = c {
                bound = *pso;
            }
            let drop = c.runs_shaders() && psos.contains(&bound);
            dropped += u32::from(drop);
            !drop
        })
        .collect();
    (out, dropped)
}

/// Drops unordered-access barriers; how many.
pub fn no_uav_barriers(cmds: Vec<Cmd>) -> (Vec<Cmd>, u32) {
    let mut dropped = 0;
    let out = cmds
        .into_iter()
        .filter_map(|c| match c {
            Cmd::Barriers { mut all } => {
                let n = all.len();
                all.retain(|b| !matches!(b, Barrier::Uav { .. }));
                dropped += (n - all.len()) as u32;
                (!all.is_empty()).then_some(Cmd::Barriers { all })
            }
            c => Some(c),
        })
        .collect();
    (out, dropped)
}

/// Barriers only: what a list left out still does to the states of
/// resources.
pub fn barriers_only(cmds: Vec<Cmd>) -> Vec<Cmd> {
    cmds.into_iter()
        .filter(|c| matches!(c, Cmd::Barriers { .. }))
        .collect()
}

/// Joins the barrier calls with no work between them into one; how many
/// calls that saved.
pub fn merge_barriers(cmds: Vec<Cmd>) -> (Vec<Cmd>, u32) {
    let mut out: Vec<Cmd> = Vec::with_capacity(cmds.len());
    let mut open: Option<usize> = None;
    let mut saved = 0;
    for c in cmds {
        match c {
            Cmd::Barriers { all } => {
                if let Some(i) = open
                    && let Cmd::Barriers { all: have } = &mut out[i]
                {
                    for b in all {
                        join(have, b);
                    }
                    saved += 1;
                } else {
                    open = Some(out.len());
                    let mut have = Vec::new();
                    for b in all {
                        join(&mut have, b);
                    }
                    out.push(Cmd::Barriers { all: have });
                }
            }
            c => {
                if c.works() || matches!(c, Cmd::BeginQuery { .. } | Cmd::EndQuery { .. }) {
                    open = None;
                }
                out.push(c);
            }
        }
    }
    out.retain(|c| !matches!(c, Cmd::Barriers { all } if all.is_empty()));
    (out, saved)
}

/// Adds a barrier to a call's.
fn join(have: &mut Vec<Barrier>, b: Barrier) {
    match b {
        Barrier::Uav { res, .. } => {
            let covered = have
                .iter()
                .any(|h| matches!(h, Barrier::Uav { res: r, .. } if *r == res || *r == NONE));
            if covered {
                return;
            }
            if res == NONE {
                have.retain(|h| !matches!(h, Barrier::Uav { .. }));
            }
            have.push(b);
        }
        Barrier::Transition {
            flags: 0,
            res,
            sub,
            before,
            after,
        } => {
            // The last one of this resource, if it is of the same part of it.
            let last = have
                .iter()
                .rposition(|h| matches!(h, Barrier::Transition { res: r, .. } if *r == res));
            if let Some(i) = last
                && let Barrier::Transition {
                    flags: 0,
                    sub: s,
                    before: first,
                    after: until,
                    ..
                } = have[i]
                && s == sub
                && until == before
            {
                if first != after {
                    have[i] = Barrier::Transition {
                        flags: 0,
                        res,
                        sub,
                        before: first,
                        after,
                    };
                } else {
                    have.remove(i);
                    if after == UNORDERED_ACCESS {
                        // Still a wait for the writes before.
                        join(have, Barrier::Uav { flags: 0, res });
                    }
                }
                return;
            }
            have.push(b);
        }
        b => have.push(b),
    }
}

/// A clamp pass of ours found in a list.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clamp {
    /// The command that dispatches it.
    pub at: usize,
    /// The scratch buffer it writes the arguments to, from its start.
    pub scratch: u32,
    pub bytes: u64,
    /// Where its arguments are in [`RESULTS`].
    pub result: u64,
}

/// The clamp passes of a list (`psos`: the clamp's pipelines), given places
/// in the results from `next` on.
pub fn find_clamps(cmds: &[Cmd], psos: &HashSet<u32>, next: &mut u64) -> Vec<Clamp> {
    let (mut bound, mut constants, mut to) = (NONE, [0u32; 6], None);
    let mut found = Vec::new();
    for (at, c) in cmds.iter().enumerate() {
        match c {
            Cmd::Pipeline { pso } => bound = *pso,
            Cmd::Constants {
                graphics: false,
                param: 0,
                offset,
                values,
            } => {
                for (i, v) in values.iter().enumerate() {
                    if let Some(c) = constants.get_mut(*offset as usize + i) {
                        *c = *v;
                    }
                }
            }
            // The clamp's parameters: constants (kind, stride, records,
            // ...), arguments, count, then where it writes.
            Cmd::RootView {
                graphics: false,
                param: 3,
                va: Va::At { res, offset: 0 },
                ..
            } => to = Some(*res),
            Cmd::Dispatch { .. } if psos.contains(&bound) => {
                if let Some(scratch) = to {
                    let bytes = u64::from(constants[1]) * u64::from(constants[2]);
                    found.push(Clamp {
                        at,
                        scratch,
                        bytes,
                        result: *next,
                    });
                    *next += bytes.next_multiple_of(256);
                }
            }
            _ => {}
        }
    }
    found
}

/// The list with a copy of what each clamp wrote into the results.
pub fn keep_clamped(cmds: Vec<Cmd>, clamps: &[Clamp]) -> Vec<Cmd> {
    let mut out = Vec::with_capacity(cmds.len() + 3 * clamps.len());
    let mut open: Option<Clamp> = None;
    for (at, c) in cmds.into_iter().enumerate() {
        if let Some(clamp) = clamps.iter().find(|c| c.at == at) {
            open = Some(*clamp);
        }
        let readable = |b: &Barrier, scratch: u32| matches!(b, Barrier::Transition { res, after: INDIRECT_ARGUMENT, .. } if *res == scratch);
        let done = match (&c, open) {
            (Cmd::Barriers { all }, Some(clamp)) => all.iter().any(|b| readable(b, clamp.scratch)),
            _ => false,
        };
        out.push(c);
        if done && let Some(clamp) = open.take() {
            let moved = |before, after| Cmd::Barriers {
                all: vec![Barrier::Transition {
                    flags: 0,
                    res: clamp.scratch,
                    sub: ALL,
                    before,
                    after,
                }],
            };
            out.push(moved(INDIRECT_ARGUMENT, COPY_SOURCE));
            out.push(Cmd::CopyBuffer {
                dst: RESULTS,
                dst_at: clamp.result,
                src: clamp.scratch,
                src_at: 0,
                len: clamp.bytes,
            });
            out.push(moved(COPY_SOURCE, INDIRECT_ARGUMENT));
        }
    }
    out
}

/// The list without its clamp passes and the barriers of their scratch
/// buffers; what they bounded is read from the results instead.
pub fn skip_clamps(cmds: Vec<Cmd>, clamps: &[Clamp]) -> Vec<Cmd> {
    let scratches: HashSet<u32> = clamps.iter().map(|c| c.scratch).collect();
    let by_at: HashMap<usize, &Clamp> = clamps.iter().map(|c| (c.at, c)).collect();
    let mut last: HashMap<u32, u64> = HashMap::new();
    let mut out = Vec::with_capacity(cmds.len());
    for (at, c) in cmds.into_iter().enumerate() {
        if let Some(clamp) = by_at.get(&at) {
            last.insert(clamp.scratch, clamp.result);
            continue;
        }
        match c {
            Cmd::Barriers { mut all } => {
                let of_scratch = |b: &Barrier| matches!(b, Barrier::Transition { res, .. } if scratches.contains(res));
                if all.iter().any(of_scratch) {
                    // The waits made with the scratch buffer's moves are the
                    // clamp's too.
                    all.retain(|b| !of_scratch(b) && !matches!(b, Barrier::Uav { res: NONE, .. }));
                }
                if !all.is_empty() {
                    out.push(Cmd::Barriers { all });
                }
            }
            Cmd::Indirect {
                signature,
                most,
                args,
                at,
                count,
                count_at,
            } if last.contains_key(&args) => {
                let result = last.get(&args).copied().unwrap_or(0);
                out.push(Cmd::Indirect {
                    signature,
                    most,
                    args: RESULTS,
                    at: result + at,
                    count,
                    count_at,
                });
            }
            c => out.push(c),
        }
    }
    out
}

/// The root signature, pipeline and table of the batched clamp
/// (`crate::indirect::batch`), and the scratch buffer it writes in the
/// first list of the frame (the next lists' are the ids before it), in lists
/// edited by [`batch_clamps`].
pub const BATCH_ROOT: u32 = u32::MAX - 2;
pub const BATCH: u32 = u32::MAX - 3;
pub const BATCH_JOBS: u32 = u32::MAX - 4;
pub const BATCH_SCRATCH: u32 = u32::MAX - 16;

/// What [`batch_clamps`] did to a list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Batched {
    /// Clamp passes before; after; the records the latter clamp.
    pub clamps: u32,
    pub batches: u32,
    pub jobs: u32,
    /// The bytes of the scratch buffer.
    pub scratch: u64,
}

/// A clamp batch being filled by [`batch_clamps`].
struct Batch {
    /// Where its table is in the jobs, and its root views in the list.
    table: usize,
    at: usize,
    sources: Vec<u32>,
    /// By source, offset and kind: the job, and how often it is read.
    known: HashMap<(u32, u64, u32), (u32, u32)>,
    n: u32,
    base: u64,
}

/// The list with its clamps done in batches, as `crate::draw` does: one pass at the first execution after a
/// point where arguments may have changed (a wait for shader writes, with
/// dispatches since the batch before it; or a draw, with dispatches since
/// the last wait). `careful`: before indirect dispatches too, with
/// dispatches since the last wait. `compute`: the pipelines that are compute
/// ones. The tables go to `jobs` (the contents of [`BATCH_JOBS`]).
pub fn batch_clamps(
    cmds: Vec<Cmd>,
    psos: &HashSet<u32>,
    compute: &HashSet<u32>,
    scratch: u32,
    careful: bool,
    jobs: &mut Vec<u8>,
) -> (Vec<Cmd>, Batched) {
    use crate::indirect::batch::{JOBS, SLOT, SOURCES, TIMES, job};
    const DISPATCH: u32 = 2;
    let mut done = Batched::default();
    let scratches: HashSet<u32> = {
        let mut next = 0;
        let found = find_clamps(&cmds, psos, &mut next);
        found.iter().map(|c| c.scratch).collect()
    };
    if scratches.is_empty() {
        return (cmds, done);
    }
    let of_clamp =
        |b: &Barrier| matches!(b, Barrier::Transition { res, .. } if scratches.contains(res));
    let moved = |before, after| Barrier::Transition {
        flags: 0,
        res: scratch,
        sub: ALL,
        before,
        after,
    };
    // What the last clamp into a scratch buffer clamped: source, offset,
    // kind.
    let mut clamps: HashMap<u32, (u32, u64, u32)> = HashMap::new();
    let (mut bound, mut constants, mut views) = (NONE, [0u32; 6], [(NONE, 0u64); 5]);
    let mut out: Vec<Cmd> = Vec::with_capacity(cmds.len());
    let mut open: Option<Batch> = None;
    let (mut written, mut dirty, mut readable) = (true, true, false);
    let mut cmds = cmds.into_iter().peekable();
    while let Some(c) = cmds.next() {
        match &c {
            // A clamp's own commands: its root signature and all it sets.
            Cmd::RootSignature {
                graphics: false, ..
            } if matches!(cmds.peek(), Some(Cmd::Pipeline { pso }) if psos.contains(pso)) => {}
            Cmd::Pipeline { pso } => {
                bound = *pso;
                if !psos.contains(pso) {
                    out.push(c);
                }
            }
            Cmd::Constants {
                graphics: false,
                values,
                offset,
                ..
            } if psos.contains(&bound) => {
                for (i, v) in values.iter().enumerate() {
                    if let Some(c) = constants.get_mut(*offset as usize + i) {
                        *c = *v;
                    }
                }
            }
            Cmd::RootView {
                graphics: false,
                param,
                va: Va::At { res, offset },
                ..
            } if psos.contains(&bound) => {
                if let Some(v) = views.get_mut(*param as usize) {
                    *v = (*res, *offset);
                }
            }
            Cmd::Dispatch { .. } if psos.contains(&bound) => {
                done.clamps += 1;
                let (source, offset) = views[1];
                clamps.insert(
                    views[3].0,
                    (source, offset + u64::from(constants[3]), constants[0]),
                );
                // What it was clamped for follows: a batch is open by then.
                let full =
                    |o: &Batch| !o.sources.contains(&source) && o.sources.len() == SOURCES;
                if dirty && (constants[0] != DISPATCH || careful) || open.as_ref().is_some_and(full)
                {
                    open = None;
                }
                if open.is_some() {
                    continue;
                }
                done.batches += 1;
                let table = jobs.len();
                jobs.resize(table + 16 + 16 * 2048, 0);
                out.push(Cmd::Barriers {
                    all: vec![
                        Barrier::Uav {
                            flags: 0,
                            res: NONE,
                        },
                        moved(if readable { INDIRECT_ARGUMENT } else { 0 }, UNORDERED_ACCESS),
                    ],
                });
                readable = true;
                out.push(Cmd::RootSignature {
                    graphics: false,
                    root: BATCH_ROOT,
                });
                out.push(Cmd::Pipeline { pso: BATCH });
                let at = out.len();
                let mut view = |kind, param: usize, res, offset| {
                    out.push(Cmd::RootView {
                        graphics: false,
                        kind,
                        param: param as u32,
                        va: Va::At { res, offset },
                    });
                };
                for i in 0..SOURCES {
                    view(slot::SRV, i, source, 0);
                }
                view(slot::SRV, SOURCES, BATCH_JOBS, table as u64);
                view(slot::UAV, SOURCES + 1, scratch, 0);
                view(slot::UAV, SOURCES + 2, views[4].0, views[4].1);
                out.push(Cmd::Dispatch {
                    groups: [JOBS.div_ceil(64), 1, 1],
                });
                out.push(Cmd::Barriers {
                    all: vec![moved(UNORDERED_ACCESS, INDIRECT_ARGUMENT)],
                });
                open = Some(Batch {
                    table,
                    at,
                    sources: Vec::new(),
                    known: HashMap::new(),
                    n: 0,
                    base: done.scratch,
                });
                (written, dirty) = (false, false);
            }
            Cmd::Barriers { all } => {
                if all.iter().any(of_clamp) {
                    continue;
                }
                let waits = |b: &Barrier| matches!(b, Barrier::Uav { res: NONE, .. });
                if all.iter().any(waits) {
                    if written {
                        open = None;
                    }
                    dirty = false;
                }
                out.push(c);
            }
            Cmd::Indirect {
                signature,
                most,
                args,
                at,
                count,
                count_at,
            } if clamps.contains_key(args) => {
                let (source, offset, kind) = clamps.get(args).copied().unwrap_or_default();
                let Some(o) = &mut open else {
                    // Not clamped by any batch: left out, which shows.
                    continue;
                };
                let slot = match o.sources.iter().position(|&s| s == source) {
                    Some(i) => i,
                    None => {
                        o.sources.push(source);
                        let i = o.sources.len() - 1;
                        if let Some(Cmd::RootView {
                            va: Va::At { res, .. },
                            ..
                        }) = out.get_mut(o.at + i)
                        {
                            *res = source;
                        }
                        i
                    }
                };
                let offset = offset + at;
                let entry = o.known.entry((source, offset, kind)).or_insert((o.n, 0));
                entry.1 += 1;
                let (i, times) = *entry;
                if i == o.n {
                    o.n += 1;
                    done.jobs += 1;
                    done.scratch = o.base + u64::from(o.n * SLOT);
                    // Wider than the live pass where its table is longer.
                    if let Some(Cmd::Dispatch { groups }) = out.get_mut(o.at + SOURCES + 3) {
                        groups[0] = groups[0].max(o.n.div_ceil(64));
                    }
                }
                let place = o.base + u64::from(i * SLOT);
                let words = [
                    job(slot as u32, kind, times.min(TIMES)),
                    offset as u32,
                    place as u32,
                    0,
                ];
                let mut put = |at: usize, w: u32| {
                    jobs[o.table + at..o.table + at + 4].copy_from_slice(&w.to_le_bytes());
                };
                for (k, w) in words.into_iter().enumerate() {
                    put(16 + 16 * i as usize + 4 * k, w);
                }
                put(0, o.n);
                out.push(Cmd::Indirect {
                    signature: *signature,
                    most: *most,
                    args: scratch,
                    at: place,
                    count: *count,
                    count_at: *count_at,
                });
                if compute.contains(&bound) {
                    (written, dirty) = (true, true);
                }
            }
            Cmd::Dispatch { .. } => {
                (written, dirty) = (true, true);
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    if readable {
        out.push(Cmd::Barriers {
            all: vec![moved(INDIRECT_ARGUMENT, 0)],
        });
    }
    (out, done)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pso(pso: u32) -> Cmd {
        Cmd::Pipeline { pso }
    }
    fn go() -> Cmd {
        Cmd::Dispatch { groups: [1, 1, 1] }
    }
    fn uav(res: u32) -> Barrier {
        Barrier::Uav { flags: 0, res }
    }
    fn moved(res: u32, before: i32, after: i32) -> Barrier {
        Barrier::Transition {
            flags: 0,
            res,
            sub: ALL,
            before,
            after,
        }
    }
    fn barriers(all: &[Barrier]) -> Cmd {
        Cmd::Barriers { all: all.to_vec() }
    }

    #[test]
    fn pipelines_are_skipped() {
        let list = vec![
            pso(1),
            go(),
            pso(2),
            go(),
            go(),
            Cmd::CopyResource { dst: 1, src: 2 },
            pso(1),
            go(),
        ];
        let (out, n) = skip_pipelines(list.clone(), &HashSet::from([2]));
        assert_eq!(n, 2);
        assert_eq!(
            out,
            vec![
                pso(1),
                go(),
                pso(2),
                Cmd::CopyResource { dst: 1, src: 2 },
                pso(1),
                go()
            ]
        );
        assert_eq!(skip_pipelines(list.clone(), &HashSet::new()), (list, 0));
    }

    #[test]
    fn uav_barriers_are_dropped() {
        let list = vec![
            barriers(&[uav(0)]),
            go(),
            barriers(&[uav(1), moved(1, 8, 4)]),
        ];
        assert_eq!(
            no_uav_barriers(list.clone()),
            (vec![go(), barriers(&[moved(1, 8, 4)])], 2)
        );
        assert_eq!(
            barriers_only(list.clone()),
            vec![list[0].clone(), list[2].clone()]
        );
    }

    #[test]
    fn barriers_are_merged() {
        let list = vec![
            barriers(&[moved(1, 0, 8)]),
            pso(1),
            barriers(&[uav(2), moved(1, 8, 64)]),
            barriers(&[uav(0), uav(3)]),
            go(),
            // There and back again: nothing is left but the wait.
            barriers(&[moved(1, 8, 64)]),
            barriers(&[moved(1, 64, 8)]),
            go(),
            barriers(&[moved(4, 4, 128)]),
            barriers(&[moved(4, 128, 4)]),
        ];
        let (out, saved) = merge_barriers(list);
        assert_eq!(saved, 4);
        assert_eq!(
            out,
            vec![
                barriers(&[moved(1, 0, 64), uav(0)]),
                pso(1),
                go(),
                barriers(&[uav(1)]),
                go()
            ]
        );
        // Parts of a resource are not mixed up.
        let part = |sub, before, after| Barrier::Transition {
            flags: 0,
            res: 1,
            sub,
            before,
            after,
        };
        let list = vec![
            barriers(&[part(0, 4, 8)]),
            barriers(&[part(1, 4, 8)]),
            barriers(&[part(ALL, 8, 64)]),
        ];
        assert_eq!(
            merge_barriers(list).0,
            vec![barriers(&[part(0, 4, 8), part(1, 4, 8), part(ALL, 8, 64)])]
        );
    }

    #[test]
    fn clamps_are_found_kept_and_skipped() {
        let clamp = |scratch, stride, records| {
            vec![
                barriers(&[uav(0), moved(scratch, 0, 8)]),
                pso(9),
                Cmd::Constants {
                    graphics: false,
                    param: 0,
                    offset: 0,
                    values: vec![10, stride, records, 0, 0, 0],
                },
                Cmd::RootView {
                    graphics: false,
                    kind: 3,
                    param: 3,
                    va: Va::At {
                        res: scratch,
                        offset: 0,
                    },
                },
                go(),
                barriers(&[uav(0), moved(scratch, 8, 0x200)]),
            ]
        };
        let run = |args, at| Cmd::Indirect {
            signature: 1,
            most: 1,
            args,
            at,
            count: 0,
            count_at: 0,
        };
        let mut list = clamp(5, 12, 2);
        list.extend([pso(1), run(5, 12), run(5, 0), run(6, 0)]);
        list.extend(clamp(5, 12, 100));
        list.extend([pso(1), run(5, 24), barriers(&[moved(5, 0x200, 0)])]);
        let mut next = 0;
        let found = find_clamps(&list, &HashSet::from([9]), &mut next);
        assert_eq!(
            found
                .iter()
                .map(|c| (c.scratch, c.bytes, c.result))
                .collect::<Vec<_>>(),
            [(5, 24, 0), (5, 1200, 256)]
        );
        assert_eq!(next, 256 + 1280);
        let kept = keep_clamped(list.clone(), &found);
        assert_eq!(kept.len(), list.len() + 6);
        assert_eq!(
            kept[7],
            Cmd::CopyBuffer {
                dst: RESULTS,
                dst_at: 0,
                src: 5,
                src_at: 0,
                len: 24
            }
        );
        assert_eq!(
            kept.iter()
                .filter(|c| matches!(c, Cmd::CopyBuffer { .. }))
                .count(),
            2
        );
        let skipped = skip_clamps(list, &found);
        assert!(
            !skipped
                .iter()
                .any(|c| matches!(c, Cmd::Dispatch { .. } | Cmd::Barriers { .. }))
        );
        let runs: Vec<(u32, u64)> = skipped
            .iter()
            .filter_map(|c| {
                if let Cmd::Indirect { args, at, .. } = c {
                    Some((*args, *at))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            runs,
            [(RESULTS, 12), (RESULTS, 0), (6, 0), (RESULTS, 256 + 24)]
        );
    }

    #[test]
    fn clamps_are_batched() {
        use crate::indirect::batch::job;
        let clamp = |kind, offset, records, source| {
            let view = |param, res| Cmd::RootView {
                graphics: false,
                kind: 2,
                param,
                va: Va::At { res, offset: 0 },
            };
            vec![
                barriers(&[uav(0), moved(5, 0x200, 8)]),
                Cmd::RootSignature {
                    graphics: false,
                    root: 8,
                },
                pso(9),
                Cmd::Constants {
                    graphics: false,
                    param: 0,
                    offset: 0,
                    values: vec![kind, 32, records, offset, 0, 0],
                },
                view(1, source),
                view(2, source),
                view(3, 5),
                view(4, 6),
                go(),
                barriers(&[uav(0), moved(5, 8, 0x200)]),
            ]
        };
        let run = |at| Cmd::Indirect {
            signature: 1,
            most: 1,
            args: 5,
            at,
            count: 0,
            count_at: 0,
        };
        // A dispatch, two indirect ones with a wait of the title's between
        // them, then draws: a window of two and another buffer's.
        let mut list = vec![pso(1), go()];
        list.extend(clamp(2, 0, 1, 70));
        list.extend([pso(1), run(0)]);
        list.extend(clamp(2, 64, 1, 70));
        list.extend([pso(1), run(0), barriers(&[uav(0)])]);
        list.extend(clamp(2, 64, 1, 70));
        list.extend([pso(1), run(0)]);
        list.extend(clamp(10, 128, 2, 70));
        list.extend([pso(2), run(0), run(32), run(32)]);
        list.extend(clamp(10, 256, 1, 71));
        list.extend([pso(2), run(0)]);
        let (clamps, compute) = (HashSet::from([9]), HashSet::from([1]));
        let table = 16 + 16 * 2048;
        for (careful, batches) in [(false, 3), (true, 4)] {
            let mut jobs = Vec::new();
            let (out, done) = batch_clamps(list.clone(), &clamps, &compute, 99, careful, &mut jobs);
            assert_eq!((done.clamps, done.batches, done.jobs), (5, batches, 6), "careful {careful}");
            assert_eq!(jobs.len(), table * batches as usize);
            let passes = out.iter().filter(|c| matches!(c, Cmd::Pipeline { pso: BATCH })).count();
            assert_eq!(passes, batches as usize);
            // Nothing of the clamps is left; the title's wait is.
            assert!(!out.contains(&pso(9)) && out.contains(&barriers(&[uav(0)])));
            let names_5 = |c: &Cmd| matches!(c, Cmd::Barriers { all } if all.iter().any(|b| matches!(b, Barrier::Transition { res: 5, .. })));
            assert!(!out.iter().any(names_5));
            let places: Vec<u64> = out
                .iter()
                .filter_map(|c| match c {
                    Cmd::Indirect { args: 99, at, .. } => Some(*at),
                    _ => None,
                })
                .collect();
            assert_eq!(places, [0, 32, 64, 96, 128, 128, 160]);
            // The last table: two records, one read twice, then one of the
            // other buffer.
            let word = |i: usize| {
                let at = jobs.len() - table + 4 * i;
                u32::from_le_bytes(jobs[at..at + 4].try_into().unwrap())
            };
            assert_eq!(word(0), 3);
            let all: Vec<u32> = (4..16).map(word).collect();
            assert_eq!(
                all,
                [
                    [job(0, 10, 1), 128, 96, 0],
                    [job(0, 10, 2), 160, 128, 0],
                    [job(1, 10, 1), 256, 160, 0]
                ]
                .concat()
            );
            let sources: Vec<u32> = out
                .iter()
                .filter_map(|c| match c {
                    Cmd::RootView { param: 1, va: Va::At { res, .. }, .. } => Some(*res),
                    _ => None,
                })
                .collect();
            assert_eq!(sources.last(), Some(&71));
            // It ends common, as it began.
            assert_eq!(out.last(), Some(&barriers(&[moved(99, 0x200, 0)])));
        }
        // A list without clamps is left as it is.
        let plain = vec![pso(1), go(), barriers(&[uav(0)])];
        let (out, done) = batch_clamps(plain.clone(), &clamps, &compute, 99, false, &mut Vec::new());
        assert_eq!((out, done), (plain, Batched::default()));
    }
}

/// A buffer of zeros that `--exp zero-ei` points indirect arguments at.
pub const ZEROS: u32 = u32::MAX - 4;

/// What [`experiment`] needs to know of the frame.
pub struct ExpCtx<'a> {
    /// Pipelines of ours (clamps, compares): left alone.
    pub ours: &'a HashSet<u32>,
    /// Pipelines with a mesh shader.
    pub mesh: &'a HashSet<u32>,
    /// Signatures that dispatch.
    pub dispatch_sigs: &'a HashSet<u32>,
}

/// Card-time experiments (`--exp <name>`, repeatable): each leaves out or
/// empties one kind of work, to size what it costs. Counts what was changed
/// by name.
pub fn experiment(
    cmds: Vec<Cmd>,
    exps: &[String],
    ctx: &ExpCtx,
    counts: &mut HashMap<String, u64>,
) -> Vec<Cmd> {
    let has = |n: &str| exps.iter().any(|e| e == n);
    let every = |prefix: &str| {
        exps.iter()
            .find_map(|e| e.strip_prefix(prefix).and_then(|n| n.parse::<u64>().ok()))
            .unwrap_or(0)
    };
    let (uavc, uavg) = (every("uavc-"), every("uavg-"));
    let (newc, newg) = (has("uavnew-c"), has("uavnew-g"));
    // For each command: whether the next work or barrier command after it is a barrier.
    let mut next_is_barrier = vec![false; cmds.len()];
    {
        let mut nb = true; // end of list: counts as synced
        for i in (0..cmds.len()).rev() {
            next_is_barrier[i] = nb;
            if matches!(cmds[i], Cmd::Barriers { .. }) {
                nb = true;
            } else if cmds[i].works() {
                nb = false;
            }
        }
    }
    let mut index = 0usize;
    let (mut nc, mut ng) = (0u64, 0u64);
    let mut bound = NONE;
    let mut out = Vec::with_capacity(cmds.len());
    let mut bump = |n: &str| *counts.entry(n.to_string()).or_default() += 1;
    for c in cmds {
        let here = index;
        index += 1;
        if let Cmd::Pipeline { pso } = &c {
            bound = *pso;
        }
        let ours = ctx.ours.contains(&bound);
        let c = match c {
            Cmd::Barriers { mut all } => {
                if has("bar-all") {
                    bump("bar-all calls");
                    continue;
                }
                let n = all.len();
                if has("bar-trans") {
                    all.retain(|b| !matches!(b, Barrier::Transition { .. }));
                }
                if has("bar-alias") {
                    all.retain(|b| !matches!(b, Barrier::Alias { .. }));
                }
                for _ in all.len()..n {
                    bump("barriers left out");
                }
                if all.is_empty() {
                    continue;
                }
                Cmd::Barriers { all }
            }
            Cmd::Indirect { signature, most, args, at, count, count_at } => {
                let kind = if ctx.dispatch_sigs.contains(&signature) {
                    "dispatch"
                } else if ctx.mesh.contains(&bound) {
                    "mesh"
                } else {
                    "draw"
                };
                if has("drop-ei") || has(&format!("drop-ei-{kind}")) {
                    bump(&format!("dropped indirect {kind}"));
                    continue;
                }
                let mut c = Cmd::Indirect { signature, most, args, at, count, count_at };
                if has("zero-ei") || has(&format!("zero-ei-{kind}")) {
                    bump(&format!("zeroed indirect {kind}"));
                    c = Cmd::Indirect { signature, most, args: ZEROS, at: 0, count, count_at };
                } else if has("most1") {
                    bump("most1");
                    c = Cmd::Indirect { signature, most: most.min(1), args, at, count, count_at };
                }
                c
            }
            Cmd::Dispatch { groups } if !ours => {
                if has("drop-dispatch") {
                    bump("dropped dispatch");
                    continue;
                }
                if has("zero-direct") || has("zero-dispatch") {
                    bump("zeroed dispatch");
                    Cmd::Dispatch { groups: [0; 3] }
                } else {
                    Cmd::Dispatch { groups }
                }
            }
            c @ (Cmd::Draw { .. } | Cmd::DrawIndexed { .. } | Cmd::DispatchMesh { .. }) => {
                if has("drop-draw") {
                    bump("dropped draw");
                    continue;
                }
                if has("zero-direct") || has("zero-draw") {
                    bump("zeroed draw");
                    match c {
                        Cmd::Draw { first, first_instance, .. } => {
                            Cmd::Draw { vertices: 0, instances: 0, first, first_instance }
                        }
                        Cmd::DrawIndexed { first, base, first_instance, .. } => {
                            Cmd::DrawIndexed { indices: 0, instances: 0, first, base, first_instance }
                        }
                        _ => Cmd::DispatchMesh { groups: [0; 3] },
                    }
                } else {
                    c
                }
            }
            c => c,
        };
        let compute_work = matches!(c, Cmd::Dispatch { .. })
            || matches!(&c, Cmd::Indirect { signature, .. } if ctx.dispatch_sigs.contains(signature));
        let graphics_work = c.runs_shaders() && !compute_work;
        if graphics_work && has("dup-g") {
            bump("duplicated graphics work");
            out.push(c.clone());
        }
        if !ours && compute_work && (has("dup-c") || has("dup-c-bar")) {
            bump("duplicated compute work");
            out.push(c.clone());
            if has("dup-c-bar") {
                out.push(Cmd::Barriers { all: vec![Barrier::Uav { flags: 0, res: NONE }] });
            }
        }
        out.push(c);
        if !ours && compute_work && uavc > 0 {
            nc += 1;
            if nc % uavc == 0 {
                bump("added barriers after compute");
                out.push(Cmd::Barriers { all: vec![Barrier::Uav { flags: 0, res: NONE }] });
            }
        }
        if !ours && ((compute_work && newc) || (graphics_work && newg)) && !next_is_barrier[here] {
            bump("added new sync points");
            out.push(Cmd::Barriers { all: vec![Barrier::Uav { flags: 0, res: NONE }] });
        }
        if graphics_work && uavg > 0 {
            ng += 1;
            if ng % uavg == 0 {
                bump("added barriers after graphics");
                out.push(Cmd::Barriers { all: vec![Barrier::Uav { flags: 0, res: NONE }] });
            }
        }
    }
    out
}

/// What the frame's lists hold, for `--exp census`: lines for the report.
pub fn census(
    lists: &[&Vec<Cmd>],
    ctx: &ExpCtx,
    sig_shape: &HashMap<u32, String>,
    is_buffer: &dyn Fn(u32) -> bool,
) -> Vec<String> {
    let mut kinds: HashMap<&'static str, u64> = HashMap::new();
    // shape, count buffer? -> calls, sum of most, max most
    let mut ei: HashMap<(String, bool, &'static str), (u64, u64, u32)> = HashMap::new();
    let (mut bcalls, mut tb, mut tt, mut uav, mut uav_all, mut alias) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut per_call: HashMap<usize, u64> = HashMap::new();
    let mut states: HashMap<(i32, i32), u64> = HashMap::new();
    let mut most_hist: HashMap<u32, u64> = HashMap::new();
    // work commands between barrier calls (runs of work with no barrier)
    let mut run = 0u64;
    let mut runs: HashMap<u64, u64> = HashMap::new();
    let mut pipeline_changes_between = 0u64;
    // sync points: runs of barrier calls with no work between; graphics<->compute switches
    let (mut syncs, mut switches, mut switch_at_sync) = (0u64, 0u64, 0u64);
    let mut seg: HashMap<u64, u64> = HashMap::new();
    let mut kinds_of_lists = Vec::new();
    for cmds in lists {
        let mut bound = NONE;
        let mut last_side = 0u8; // 1 compute, 2 graphics
        let mut in_sync = false;
        let mut since = 0u64; // work since the last sync point or switch
        let (mut has_c, mut has_g) = (false, false);
        for c in cmds.iter() {
            let side = match c {
                Cmd::Dispatch { .. } => 1,
                Cmd::Indirect { signature, .. } if ctx.dispatch_sigs.contains(signature) => 1,
                c if c.runs_shaders() => 2,
                _ => 0,
            };
            if matches!(c, Cmd::Barriers { .. }) {
                if !in_sync {
                    syncs += 1;
                    *seg.entry(since.min(64)).or_default() += 1;
                    since = 0;
                }
                in_sync = true;
            } else if side != 0 {
                if last_side != 0 && side != last_side {
                    switches += 1;
                    if in_sync {
                        switch_at_sync += 1;
                    } else {
                        *seg.entry(since.min(64)).or_default() += 1;
                        since = 0;
                    }
                }
                in_sync = false;
                last_side = side;
                since += 1;
                has_c |= side == 1;
                has_g |= side == 2;
            }
        }
        kinds_of_lists.push(match (has_c, has_g) {
            (true, false) => 1u8,
            (false, true) => 2,
            (true, true) => 3,
            _ => 0,
        });
    }
    let n_lists = kinds_of_lists.len();
    let count_kind = |k: u8| kinds_of_lists.iter().filter(|&&x| x == k).count();
    let mut sg: Vec<_> = seg.into_iter().collect();
    sg.sort();
    let sync_lines = vec![
        format!("census: sync points (runs of barrier calls) {syncs}; graphics/compute switches {switches} ({switch_at_sync} at a sync point)"),
        format!("census: work commands between sync points or switches (64 = 64 or more): {sg:?}"),
        format!("census: lists {n_lists}: compute only {}, graphics only {}, both {}, no shader work {}", count_kind(1), count_kind(2), count_kind(3), count_kind(0)),
        format!("census: list kinds in order (1 compute, 2 graphics, 3 both, 0 none): {}", kinds_of_lists.iter().map(|k| char::from(b'0' + k)).collect::<String>()),
    ];
    for cmds in lists {
        let mut bound = NONE;
        for c in cmds.iter() {
            let name: &'static str = match c {
                Cmd::Draw { .. } => "Draw",
                Cmd::DrawIndexed { .. } => "DrawIndexed",
                Cmd::Dispatch { .. } => "Dispatch",
                Cmd::DispatchMesh { .. } => "DispatchMesh",
                Cmd::CopyBuffer { .. } => "CopyBuffer",
                Cmd::CopyTexture { .. } => "CopyTexture",
                Cmd::CopyResource { .. } => "CopyResource",
                Cmd::Resolve { .. } | Cmd::ResolveRegion { .. } => "Resolve",
                Cmd::Topology { .. } => "Topology",
                Cmd::Viewports { .. } => "Viewports",
                Cmd::Scissors { .. } => "Scissors",
                Cmd::BlendFactor { .. } => "BlendFactor",
                Cmd::StencilRef { .. } => "StencilRef",
                Cmd::Pipeline { .. } => "Pipeline",
                Cmd::Barriers { .. } => "Barriers",
                Cmd::Heaps { .. } => "Heaps",
                Cmd::RootSignature { .. } => "RootSignature",
                Cmd::Table { .. } => "Table",
                Cmd::Constants { .. } => "Constants",
                Cmd::RootView { .. } => "RootView",
                Cmd::IndexBuffer { .. } => "IndexBuffer",
                Cmd::VertexBuffers { .. } => "VertexBuffers",
                Cmd::Targets { .. } => "Targets",
                Cmd::ClearDepth { .. } | Cmd::ClearTarget { .. } => "Clear",
                Cmd::Discard { .. } => "Discard",
                Cmd::BeginQuery { .. } | Cmd::EndQuery { .. } => "Query",
                Cmd::ResolveQuery { .. } => "ResolveQuery",
                Cmd::Indirect { .. } => "Indirect",
                Cmd::WriteImmediate { .. } => "WriteImmediate",
                Cmd::DepthBounds { .. } => "DepthBounds",
            };
            *kinds.entry(name).or_default() += 1;
            match c {
                Cmd::Pipeline { pso } => {
                    bound = *pso;
                    pipeline_changes_between += 1;
                }
                Cmd::Barriers { all } => {
                    bcalls += 1;
                    *per_call.entry(all.len().min(16)).or_default() += 1;
                    *runs.entry(run.min(64)).or_default() += 1;
                    run = 0;
                    for b in all {
                        match b {
                            Barrier::Transition { res, before, after, .. } => {
                                if is_buffer(*res) {
                                    tb += 1
                                } else {
                                    tt += 1
                                }
                                *states.entry((*before, *after)).or_default() += 1;
                            }
                            Barrier::Uav { res, .. } => {
                                uav += 1;
                                uav_all += u64::from(*res == NONE);
                            }
                            Barrier::Alias { .. } => alias += 1,
                        }
                    }
                }
                Cmd::Indirect { signature, most, count, .. } => {
                    run += 1;
                    let kind = if ctx.dispatch_sigs.contains(signature) {
                        "dispatch"
                    } else if ctx.mesh.contains(&bound) {
                        "mesh"
                    } else {
                        "draw"
                    };
                    let shape = sig_shape.get(signature).cloned().unwrap_or_default();
                    let e = ei.entry((shape, *count != NONE, kind)).or_default();
                    e.0 += 1;
                    e.1 += u64::from(*most);
                    e.2 = e.2.max(*most);
                    *most_hist.entry(most.next_power_of_two()).or_default() += 1;
                }
                c if c.works() => run += 1,
                _ => {}
            }
        }
    }
    let mut lines = Vec::new();
    let mut k: Vec<_> = kinds.into_iter().collect();
    k.sort_by(|a, b| b.1.cmp(&a.1));
    lines.push(format!("census: commands by kind: {k:?}"));
    lines.push(format!(
        "census: barrier calls {bcalls}: transitions of buffers {tb}, of textures {tt}; unordered-access {uav} (of all resources {uav_all}); aliasing {alias}"
    ));
    let mut p: Vec<_> = per_call.into_iter().collect();
    p.sort();
    lines.push(format!("census: barriers per call (16 = 16 or more): {p:?}"));
    let mut r: Vec<_> = runs.into_iter().collect();
    r.sort();
    lines.push(format!("census: work commands between barrier calls (64 = 64 or more): {r:?}"));
    let mut s: Vec<_> = states.into_iter().collect();
    s.sort_by(|a, b| b.1.cmp(&a.1));
    s.truncate(12);
    lines.push(format!("census: transitions by (before, after) state, top 12: {s:?}"));
    let mut e: Vec<_> = ei.into_iter().collect();
    e.sort_by(|a, b| b.1.0.cmp(&a.1.0));
    for ((shape, counted, kind), (n, sum, max)) in e {
        lines.push(format!(
            "census: indirect {kind} signature [{shape}] count buffer {counted}: {n} calls, most summed {sum}, largest {max}"
        ));
    }
    let mut m: Vec<_> = most_hist.into_iter().collect();
    m.sort();
    lines.push(format!("census: indirect calls by most (rounded up to a power of two): {m:?}"));
    lines.push(format!("census: pipeline binds {pipeline_changes_between}"));
    let mut dsz: HashMap<u64, u64> = HashMap::new();
    let mut msz: HashMap<u64, u64> = HashMap::new();
    for cmds in lists {
        let mut bound = NONE;
        for c in cmds.iter() {
            match c {
                Cmd::Pipeline { pso } => bound = *pso,
                Cmd::Dispatch { groups } if !ctx.ours.contains(&bound) => {
                    let n = groups.iter().map(|&g| u64::from(g)).product::<u64>();
                    *dsz.entry(n.next_power_of_two()).or_default() += 1;
                }
                Cmd::DispatchMesh { groups } => {
                    let n = groups.iter().map(|&g| u64::from(g)).product::<u64>();
                    *msz.entry(n.next_power_of_two()).or_default() += 1;
                }
                _ => {}
            }
        }
    }
    // Sync points by the side of the work before and after them, and what their barriers are.
    let mut sides: HashMap<String, u64> = HashMap::new();
    for cmds in lists {
        let mut prev = '-';
        let mut open: Option<(char, Vec<String>)> = None;
        for c in cmds.iter() {
            match c {
                Cmd::Barriers { all } => {
                    let o = open.get_or_insert((prev, Vec::new()));
                    for b in all {
                        let k = match b {
                            Barrier::Transition { res, before, after, .. } => format!("{}{:x}>{:x}", if is_buffer(*res) { "b" } else { "t" }, before, after),
                            Barrier::Uav { .. } => "uav".to_string(),
                            Barrier::Alias { .. } => "alias".to_string(),
                        };
                        o.1.push(k);
                    }
                }
                c if c.runs_shaders() || c.works() => {
                    let side = match c {
                        Cmd::Dispatch { .. } => 'C',
                        Cmd::Indirect { signature, .. } if ctx.dispatch_sigs.contains(signature) => 'C',
                        c if c.runs_shaders() => 'G',
                        _ => 'X',
                    };
                    if let Some((p, mut bs)) = open.take() {
                        bs.sort();
                        bs.dedup();
                        let kinds: Vec<String> = bs.iter().map(|b| if b.starts_with('t') { "tex".into() } else if b.starts_with('b') { "buf".into() } else { b.clone() }).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
                        *sides.entry(format!("{p}|{side} {}", kinds.join("+"))).or_default() += 1;
                    }
                    prev = side;
                }
                _ => {}
            }
        }
    }
    let mut sd: Vec<_> = sides.into_iter().collect();
    sd.sort_by(|a, b| b.1.cmp(&a.1));
    sd.truncate(20);
    lines.push(format!("census: sync points by work before|after (C compute, G graphics, X copy/clear) and barrier kinds, top 20: {sd:?}"));
    let mut d: Vec<_> = dsz.into_iter().collect();
    d.sort();
    let mut m: Vec<_> = msz.into_iter().collect();
    m.sort();
    lines.push(format!("census: title direct dispatches by thread groups (rounded up to a power of two): {d:?}"));
    lines.push(format!("census: direct mesh draws by groups (rounded up to a power of two): {m:?}"));
    lines.extend(sync_lines);
    // What lies between one indirect call and the next one in a list.
    let mut between: HashMap<String, u64> = HashMap::new();
    let mut contiguous = 0u64;
    for cmds in lists {
        let mut last: Option<(u32, u32, u64, u32)> = None; // signature, args, end of args, pso
        let mut seen: Vec<&'static str> = Vec::new();
        let mut bound = NONE;
        for c in cmds.iter() {
            match c {
                Cmd::Indirect { signature, most, args, at, .. } => {
                    if let Some((s, a, end, p)) = last {
                        let mut k: Vec<&str> = seen.clone();
                        k.dedup();
                        let key = format!("{}{}", k.join("+"), if s == *signature && a == *args && p == bound { " same-sig-buf-pso" } else { "" });
                        *between.entry(key).or_default() += 1;
                        if seen.is_empty() && s == *signature && a == *args && end == *at {
                            contiguous += 1;
                        }
                    }
                    let stride = 0; // filled below by caller's shapes is not needed: end compares the next at
                    let _ = stride;
                    last = Some((*signature, *args, *at + u64::from(*most) * 0, bound));
                    seen.clear();
                }
                Cmd::Pipeline { pso } => {
                    bound = *pso;
                    seen.push("Pipeline");
                }
                Cmd::Constants { .. } => seen.push("Constants"),
                Cmd::RootView { .. } => seen.push("RootView"),
                Cmd::Table { .. } => seen.push("Table"),
                Cmd::RootSignature { .. } => seen.push("RootSignature"),
                Cmd::IndexBuffer { .. } => seen.push("IndexBuffer"),
                Cmd::Barriers { .. } => seen.push("Barriers"),
                c if c.works() => seen.push("Work"),
                _ => seen.push("State"),
            }
        }
    }
    let mut b: Vec<_> = between.into_iter().collect();
    b.sort_by(|x, y| y.1.cmp(&x.1));
    b.truncate(14);
    lines.push(format!("census: between consecutive indirect calls (top 14): {b:?}"));
    lines.push(format!("census: indirect calls right after one of the same signature and buffer with nothing between: {contiguous}"));
    lines
}
