//! Two player outputs compared: per present exact hash, PSNR (RGB, 8-bit),
//! max abs diff and share of pixels differing; per checkpoint checksum; the
//! first difference named.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::play::Play;
use crate::png;

/// How far below the lowest PSNR of two plays of one capture the floor is
/// set. One pair of plays only samples the temporal noise; 1 dB lets the
/// noise energy (MSE) be ~26% above the worst seen in that pair before a
/// present fails. Real breakage is far larger: a zeroed channel or a black
/// region of 1% of a mid-grey picture lands below ~26 dB, well under any
/// floor set from noise.
pub const FLOOR_MARGIN_DB: f64 = 1.0;

/// The sanity threshold for a play against the capture's reference (the
/// live title run, whose timing differs from a play's): a present passes at
/// or above this PSNR. `<capture>/reference-db.txt` overrides it per
/// capture, `tbench --reference-db` for the whole run.
pub const REFERENCE_DB: f64 = 30.0;

#[derive(Clone, Debug)]
pub struct PresentCmp {
    pub n: u32,
    /// `None` when either side has no hash or the algorithms differ.
    pub hash_equal: Option<bool>,
    /// dB; infinite when the pixels are equal; `None` when no pixels could
    /// be compared (see `problem`).
    pub psnr: Option<f64>,
    pub max_diff: u8,
    /// Percent of pixels with any channel different.
    pub differing: f64,
    /// The first differing pixel, rows top to bottom.
    pub first_pixel: Option<(u32, u32)>,
    /// Missing on one side, size mismatch, unreadable PNG.
    pub problem: Option<String>,
}

impl PresentCmp {
    pub fn identical(&self) -> bool {
        self.problem.is_none() && self.psnr == Some(f64::INFINITY)
    }

    pub fn within(&self, floor: f64) -> bool {
        self.problem.is_none() && self.psnr.is_some_and(|p| p == f64::INFINITY || p >= floor)
    }
}

#[derive(Clone, Debug)]
pub struct ChecksumCmp {
    pub n: u32,
    pub submission: String,
    pub resource: String,
    pub a: Option<String>,
    pub b: Option<String>,
}

impl ChecksumCmp {
    pub fn equal(&self) -> bool {
        self.a.is_some() && self.a == self.b
    }
}

#[derive(Clone, Debug)]
pub struct Comparison {
    pub presents: Vec<PresentCmp>,
    /// `None` when one side has no `checksums.tsv`.
    pub checksums: Option<Vec<ChecksumCmp>>,
}

pub fn db(v: f64) -> String {
    if v == f64::INFINITY { "inf".into() } else { format!("{v:.2}") }
}

/// PSNR, max abs diff, percent differing and the first differing pixel of
/// two images of one size.
pub fn image_diff(a: &png::Rgb, b: &png::Rgb) -> (f64, u8, f64, Option<(u32, u32)>) {
    let mut sq = 0u64;
    let mut max = 0u8;
    let mut differing = 0u64;
    let mut first = None;
    for (i, (pa, pb)) in a.data.chunks_exact(3).zip(b.data.chunks_exact(3)).enumerate() {
        let mut any = false;
        for c in 0..3 {
            let d = pa[c].abs_diff(pb[c]);
            if d != 0 {
                any = true;
                max = max.max(d);
                sq += u64::from(d) * u64::from(d);
            }
        }
        if any {
            differing += 1;
            if first.is_none() {
                first = Some((i as u32 % a.w, i as u32 / a.w));
            }
        }
    }
    let pixels = (a.w as u64 * a.h as u64).max(1);
    let psnr = if sq == 0 {
        f64::INFINITY
    } else {
        let mse = sq as f64 / (pixels * 3) as f64;
        10.0 * (255.0f64 * 255.0 / mse).log10()
    };
    (psnr, max, differing as f64 * 100.0 / pixels as f64, first)
}

fn compare_present(a: &Play, b: &Play, n: u32) -> PresentCmp {
    let row = |p: &Play| p.presents.iter().find(|r| r.n == n).cloned();
    let (ra, rb) = (row(a), row(b));
    let mut cmp = PresentCmp {
        n,
        hash_equal: None,
        psnr: None,
        max_diff: 0,
        differing: 0.0,
        first_pixel: None,
        problem: None,
    };
    let (ra, rb) = match (ra, rb) {
        (Some(ra), Some(rb)) => (ra, rb),
        (None, _) => {
            cmp.problem = Some("missing in a".into());
            return cmp;
        }
        (_, None) => {
            cmp.problem = Some("missing in b".into());
            return cmp;
        }
    };
    if !ra.hash.is_empty() && !rb.hash.is_empty() && a.hash_algo == b.hash_algo {
        cmp.hash_equal = Some(ra.hash == rb.hash);
    }
    let (pa, pb) = (a.png(n), b.png(n));
    match (pa.exists(), pb.exists()) {
        (true, true) => match (png::read(&pa), png::read(&pb)) {
            (Ok(ia), Ok(ib)) if (ia.w, ia.h) == (ib.w, ib.h) => {
                let (psnr, max, differing, first) = image_diff(&ia, &ib);
                cmp.psnr = Some(psnr);
                cmp.max_diff = max;
                cmp.differing = differing;
                cmp.first_pixel = first;
            }
            (Ok(ia), Ok(ib)) => {
                cmp.problem = Some(format!("size {}x{} vs {}x{}", ia.w, ia.h, ib.w, ib.h));
            }
            (Err(e), _) | (_, Err(e)) => cmp.problem = Some(format!("{e:#}")),
        },
        // No pictures on either side: the hash is all there is.
        (false, false) => match cmp.hash_equal {
            Some(true) => cmp.psnr = Some(f64::INFINITY),
            Some(false) => cmp.problem = Some("hash differs, no PNGs to measure".into()),
            None => cmp.problem = Some("no PNGs and no comparable hash".into()),
        },
        (false, _) => cmp.problem = Some("PNG missing in a".into()),
        (_, false) => cmp.problem = Some("PNG missing in b".into()),
    }
    cmp
}

pub fn compare(a: &Play, b: &Play) -> Comparison {
    let mut ns: Vec<u32> = a.presents.iter().chain(&b.presents).map(|p| p.n).collect();
    ns.sort_unstable();
    ns.dedup();
    let presents = ns.into_iter().map(|n| compare_present(a, b, n)).collect();

    let checksums = match (&a.checksums, &b.checksums) {
        (Some(ca), Some(cb)) => {
            let key = |c: &crate::play::Checksum| (c.n, c.submission.clone(), c.resource.clone());
            let in_b: BTreeMap<_, _> = cb.iter().map(|c| (key(c), c.hash.clone())).collect();
            let in_a: BTreeMap<_, _> = ca.iter().map(|c| (key(c), c.hash.clone())).collect();
            // a's order first, then what only b has.
            let mut list: Vec<ChecksumCmp> = ca
                .iter()
                .map(|c| ChecksumCmp {
                    n: c.n,
                    submission: c.submission.clone(),
                    resource: c.resource.clone(),
                    a: Some(c.hash.clone()),
                    b: in_b.get(&key(c)).cloned(),
                })
                .collect();
            list.extend(cb.iter().filter(|c| !in_a.contains_key(&key(c))).map(|c| ChecksumCmp {
                n: c.n,
                submission: c.submission.clone(),
                resource: c.resource.clone(),
                a: None,
                b: Some(c.hash.clone()),
            }));
            Some(list)
        }
        _ => None,
    };
    Comparison { presents, checksums }
}

/// Reads and compares two folders.
pub fn compare_dirs(a: &Path, b: &Path) -> Result<Comparison> {
    Ok(compare(&Play::read(a)?, &Play::read(b)?))
}

impl Comparison {
    /// Drops the presents after `last` that the play (side a) did not
    /// produce, as a play asked for fewer frames than the reference holds;
    /// returns how many. One missing at or before `last` stays (a
    /// failure); `None`: every present was asked for, nothing is dropped.
    pub fn retain_asked(&mut self, last: Option<u32>) -> usize {
        let Some(last) = last else { return 0 };
        let before = self.presents.len();
        self.presents.retain(|p| p.n <= last || p.problem.as_deref() != Some("missing in a"));
        before - self.presents.len()
    }

    pub fn first_present_difference(&self) -> Option<&PresentCmp> {
        self.presents.iter().find(|p| !p.identical())
    }

    pub fn first_present_failure(&self, floor: f64) -> Option<&PresentCmp> {
        self.presents.iter().find(|p| !p.within(floor))
    }

    pub fn first_checksum_difference(&self) -> Option<&ChecksumCmp> {
        self.checksums.as_ref()?.iter().find(|c| !c.equal())
    }

    pub fn presents_pass(&self, floor: f64) -> bool {
        !self.presents.is_empty() && self.first_present_failure(floor).is_none()
    }

    /// Checksums pass when equal everywhere, or when there is nothing to
    /// compare (one side has none).
    pub fn checksums_pass(&self) -> bool {
        self.first_checksum_difference().is_none()
    }

    pub fn pass(&self, floor: f64) -> bool {
        self.presents_pass(floor) && self.checksums_pass()
    }

    /// The lowest PSNR over every present (infinite when all are equal);
    /// `None` when some present could not be measured.
    pub fn min_psnr(&self) -> Option<f64> {
        self.presents.iter().try_fold(f64::INFINITY, |m, p| {
            if p.problem.is_some() { None } else { p.psnr.map(|v| m.min(v)) }
        })
    }

    /// One line naming the first present difference.
    pub fn present_detail(&self, floor: f64) -> String {
        let equal = self.presents.iter().filter(|p| p.identical()).count();
        let min = self.min_psnr().map_or("n/a".into(), db);
        let mut s = format!("{equal}/{} equal, min PSNR {min} dB", self.presents.len());
        if self.presents.is_empty() {
            s += ", no presents";
        }
        if let Some(p) = self.first_present_failure(floor).or(self.first_present_difference()) {
            let _ = write!(s, "; first difference: present {}", p.n);
            if let Some(why) = &p.problem {
                let _ = write!(s, " ({why})");
            } else {
                let at = p.first_pixel.map_or(String::new(), |(x, y)| format!(" from pixel {x},{y}"));
                let _ = write!(
                    s,
                    " (PSNR {} dB, max diff {}, {:.3}% pixels{at})",
                    db(p.psnr.unwrap_or(0.0)),
                    p.max_diff,
                    p.differing
                );
            }
        }
        s
    }

    pub fn checksum_detail(&self) -> String {
        let Some(list) = &self.checksums else {
            return "not in both folders".into();
        };
        let equal = list.iter().filter(|c| c.equal()).count();
        let mut s = format!("{equal}/{} equal", list.len());
        if let Some(c) = self.first_checksum_difference() {
            let why = match (&c.a, &c.b) {
                (None, _) => " (missing in a)",
                (_, None) => " (missing in b)",
                _ => "",
            };
            let _ = write!(
                s,
                "; first difference: present {} submission {} resource {}{why}",
                c.n, c.submission, c.resource
            );
        }
        s
    }

    /// The per-present table plus the verdict lines.
    pub fn report(&self, floor: f64) -> String {
        let mut s = String::from("present\thash\tPSNR dB\tmax diff\t% differing\n");
        for p in &self.presents {
            let hash = match p.hash_equal {
                Some(true) => "equal",
                Some(false) => "differs",
                None => "-",
            };
            match &p.problem {
                Some(why) => {
                    let _ = writeln!(s, "{}\t{hash}\t-\t-\t-\t{why}", p.n);
                }
                None => {
                    let mark = if p.within(floor) { "" } else { "\tBELOW FLOOR" };
                    let _ = writeln!(
                        s,
                        "{}\t{hash}\t{}\t{}\t{:.3}{mark}",
                        p.n,
                        db(p.psnr.unwrap_or(0.0)),
                        p.max_diff,
                        p.differing
                    );
                }
            }
        }
        let _ = writeln!(s, "floor: {} dB", db(floor));
        let _ = writeln!(s, "presents: {}", self.present_detail(floor));
        let _ = writeln!(s, "checksums: {}", self.checksum_detail());
        let _ = writeln!(s, "result: {}", if self.pass(floor) { "pass" } else { "FAIL" });
        s
    }
}

/// The comparison's own floor from two plays of one capture: their lowest
/// PSNR minus [`FLOOR_MARGIN_DB`] (infinite, i.e. exact, when they are
/// equal). Returns (lowest PSNR, floor).
pub fn own_floor(c: &Path, d: &Path) -> Result<(f64, f64)> {
    let cmp = compare_dirs(c, d)?;
    if cmp.presents.is_empty() {
        bail!("no presents to measure a floor from");
    }
    let Some(min) = cmp.min_psnr() else {
        bail!("two plays of one capture differ in shape: {}", cmp.present_detail(f64::INFINITY));
    };
    Ok((min, min - FLOOR_MARGIN_DB))
}

/// `<capture>/floor.txt`: comment lines (`#`) and one value, dB or `inf`.
pub fn floor_file(capture: &Path) -> std::path::PathBuf {
    capture.join("floor.txt")
}

pub fn read_floor(capture: &Path) -> Result<Option<f64>> {
    read_db_file(&floor_file(capture))
}

/// `<capture>/reference-db.txt`: the reference threshold for this capture
/// (same layout as `floor.txt`).
pub fn reference_db_file(capture: &Path) -> std::path::PathBuf {
    capture.join("reference-db.txt")
}

pub fn read_reference_db(capture: &Path) -> Result<Option<f64>> {
    read_db_file(&reference_db_file(capture))
}

fn read_db_file(path: &Path) -> Result<Option<f64>> {
    let Ok(text) = std::fs::read_to_string(path) else { return Ok(None) };
    let value = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .with_context(|| format!("{}: no value", path.display()))?;
    let db = if value == "inf" {
        f64::INFINITY
    } else {
        value.parse().with_context(|| format!("{}: bad value {value:?}", path.display()))?
    };
    Ok(Some(db))
}

pub fn write_floor(capture: &Path, floor: f64, note: &str) -> Result<()> {
    let path = floor_file(capture);
    let text = format!("# PSNR floor (dB) for comparing plays of this capture; inf = exact.\n# {note}\n{}\n", db(floor));
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))
}
