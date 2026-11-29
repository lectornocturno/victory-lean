//! The bench: every capture through the player, its output compared with
//! the capture's reference and with the last good run; known failures
//! (`bench/known-failures.toml`) turn expected differences into "known".

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::compare::{Comparison, REFERENCE_DB, compare_dirs, db, read_floor, read_reference_db};

/// One entry of the known-failure list.
#[derive(Clone, Debug, Deserialize)]
pub struct Known {
    /// The capture folder's name (or its full path).
    pub capture: String,
    /// A check name, as `bench-result.tsv` lists them.
    pub check: String,
    pub reason: String,
}

#[derive(Debug, Default, Deserialize)]
struct KnownFile {
    #[serde(default)]
    known: Vec<Known>,
}

pub fn parse_known(text: &str) -> Result<Vec<Known>> {
    Ok(toml::from_str::<KnownFile>(text)?.known)
}

pub fn read_known(path: &Path) -> Result<Vec<Known>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse_known(&text).with_context(|| format!("parsing {}", path.display()))
}

/// The check names.
pub const CHECKS: [&str; 5] = ["play", "reference.presents", "reference.checksums", "last.presents", "last.checksums"];

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Pass,
    Fail,
    /// Failed, as the known-failure list expects (its reason).
    Known(String),
    /// Nothing to compare (no last run, no checksums on one side).
    Skip,
    /// The old core lost the card during a play attempt (retried; counted
    /// apart from picture failures).
    Loss,
}

impl Outcome {
    pub fn word(&self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::Fail => "FAIL",
            Outcome::Known(_) => "known",
            Outcome::Skip => "skip",
            Outcome::Loss => "loss",
        }
    }
}

#[derive(Clone, Debug)]
pub struct CheckResult {
    pub capture: String,
    pub check: String,
    pub outcome: Outcome,
    pub detail: String,
}

pub struct Options {
    pub captures: Vec<PathBuf>,
    /// The player command; `{capture}` and `{out}` in any word are
    /// replaced by the capture folder and the output folder.
    pub player: Vec<String>,
    pub known: Vec<Known>,
    /// The last good run's `--out` folder (`<last>/<capture name>/`).
    pub last: Option<PathBuf>,
    pub out: PathBuf,
    /// Play attempts per capture when the card is lost (at least 1).
    pub attempts: u32,
    /// The reference threshold (dB) for every capture; `None`: the
    /// capture's `reference-db.txt`, else [`REFERENCE_DB`].
    pub reference_db: Option<f64>,
}

/// Exit codes of a player whose card was lost: the core's device-removed
/// end (`DXGI_ERROR_DEVICE_REMOVED`), `tplay`'s no-progress watchdog
/// (`DXGI_ERROR_DEVICE_HUNG`).
pub const LOSS_CODES: [i32; 2] = [0x887A_0005_u32 as i32, 0x887A_0006_u32 as i32];

/// Whether a play's log says the card was lost.
fn card_lost(code: Option<i32>, log: &str) -> bool {
    code.is_some_and(|c| LOSS_CODES.contains(&c))
        || ["DEVICE_LOST", "Failed to wait for Vulkan timeline semaphore", "host GPU failure", "0x887a0005"]
            .iter()
            .any(|m| log.to_lowercase().contains(&m.to_lowercase()))
}

pub struct Bench {
    pub results: Vec<CheckResult>,
}

pub fn capture_name(capture: &Path) -> String {
    capture
        .file_name()
        .map_or_else(|| capture.display().to_string(), |n| n.to_string_lossy().into_owned())
}

fn find_known<'a>(known: &'a [Known], capture: &Path, check: &str) -> Option<&'a Known> {
    let name = capture_name(capture);
    known.iter().find(|k| k.check == check && (k.capture == name || Path::new(&k.capture) == capture))
}

/// Runs the player for one capture into `out`; `(passed, detail, card lost)`.
fn play(player: &[String], capture: &Path, out: &Path) -> Result<(bool, String, bool)> {
    let Some((program, args)) = player.split_first() else { bail!("empty player command") };
    let fill = |w: &str| {
        w.replace("{capture}", &capture.to_string_lossy()).replace("{out}", &out.to_string_lossy())
    };
    let log = std::fs::File::create(out.join("player.log"))?;
    let status = Command::new(fill(program))
        .args(args.iter().map(|a| fill(a)))
        .stdout(log.try_clone()?)
        .stderr(log)
        .status()
        .with_context(|| format!("starting player {program}"))?;
    let log_text = std::fs::read(out.join("player.log")).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let lost = card_lost(status.code(), &log_text);
    let mut detail = match status.code() {
        Some(0) => "exit 0".to_owned(),
        Some(c) => format!("exit {c}"),
        None => "killed by a signal".to_owned(),
    };
    // play.txt's error lines, if any say more than zero.
    if let Ok(text) = std::fs::read_to_string(out.join("play.txt")) {
        for line in text.lines().filter(|l| l.to_lowercase().contains("error")) {
            if let Some((_, v)) = line.split_once(':')
                && !matches!(v.trim(), "0" | "none" | "")
            {
                let _ = write!(detail, "; {}", line.trim());
            }
        }
    }
    Ok((status.success() && !lost, detail, lost))
}

/// Clears a previous output folder (only one that holds a play's output).
fn fresh_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        let ours = dir.join("presents.tsv").exists() || dir.join("play.txt").exists() || dir.join("player.log").exists();
        let empty = std::fs::read_dir(dir)?.next().is_none();
        if !ours && !empty {
            bail!("{} exists and is not a play's output; not touching it", dir.display());
        }
        std::fs::remove_dir_all(dir)?;
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

fn compared(kind: &str, cmp: &Result<Comparison>, floor: f64, note: &str) -> [(String, Outcome, String); 2] {
    match cmp {
        Err(e) => [
            (format!("{kind}.presents"), Outcome::Fail, format!("{e:#}")),
            (format!("{kind}.checksums"), Outcome::Fail, "not compared".into()),
        ],
        Ok(c) => [
            (
                format!("{kind}.presents"),
                if c.presents_pass(floor) { Outcome::Pass } else { Outcome::Fail },
                format!("{note}; {}", c.present_detail(floor)),
            ),
            (
                format!("{kind}.checksums"),
                match &c.checksums {
                    None => Outcome::Skip,
                    Some(_) if c.checksums_pass() => Outcome::Pass,
                    Some(_) => Outcome::Fail,
                },
                c.checksum_detail(),
            ),
        ],
    }
}

/// The checks of one capture whose player output is already in `out`:
/// against the reference with a sanity threshold (`reference_db`, else the
/// capture's `reference-db.txt`, else [`REFERENCE_DB`]) over the presents
/// the play produced; against the last good run with the capture's floor
/// (`floor.txt`; none = exact).
pub fn check_capture(
    capture: &Path,
    out: &Path,
    played: (bool, String),
    last: Option<&Path>,
    known: &[Known],
    reference_db: Option<f64>,
) -> Result<Vec<CheckResult>> {
    let name = capture_name(capture);
    let floor = read_floor(capture)?;
    let floor_note = floor.map_or("floor exact (no floor.txt)".into(), |f| format!("floor {} dB", db(f)));
    let floor = floor.unwrap_or(f64::INFINITY);
    let reference_db = match reference_db {
        Some(v) => v,
        None => read_reference_db(capture)?.unwrap_or(REFERENCE_DB),
    };
    let mut rows = vec![(
        "play".to_owned(),
        if played.0 { Outcome::Pass } else { Outcome::Fail },
        played.1,
    )];
    let mut reference = compare_dirs(out, &capture.join("reference"));
    let mut reference_note = format!("threshold {} dB", db(reference_db));
    if let Ok(c) = &mut reference {
        let unplayed = c.retain_played();
        if unplayed > 0 {
            reference_note += &format!(", {unplayed} reference present(s) not played");
        }
    }
    rows.extend(compared("reference", &reference, reference_db, &reference_note));
    match last.map(|l| l.join(&name)) {
        Some(dir) if dir.join("presents.tsv").exists() => {
            rows.extend(compared("last", &compare_dirs(out, &dir), floor, &floor_note));
        }
        _ => {
            for check in ["last.presents", "last.checksums"] {
                rows.push((check.into(), Outcome::Skip, "no last good run".into()));
            }
        }
    }
    Ok(rows
        .into_iter()
        .map(|(check, outcome, mut detail)| {
            let entry = find_known(known, capture, &check);
            let outcome = match (outcome, entry) {
                (Outcome::Fail, Some(k)) => Outcome::Known(k.reason.clone()),
                (Outcome::Pass, Some(_)) => {
                    detail += " (listed as a known failure; no longer fails)";
                    Outcome::Pass
                }
                (o, _) => o,
            };
            CheckResult { capture: name.clone(), check, outcome, detail }
        })
        .collect())
}

pub fn run(options: &Options) -> Result<Bench> {
    std::fs::create_dir_all(&options.out)?;
    let mut results = Vec::new();
    for capture in &options.captures {
        let out = options.out.join(capture_name(capture));
        let name = capture_name(capture);
        let mut played = (false, String::new());
        let attempts = options.attempts.max(1);
        for attempt in 1..=attempts {
            fresh_dir(&out)?;
            let (ok, detail, lost) = play(&options.player, capture, &out).unwrap_or_else(|e| (false, format!("{e:#}"), false));
            if lost {
                // Kept beside the next attempt's output.
                let _ = std::fs::copy(out.join("player.log"), options.out.join(format!("{name}.loss-{attempt}.log")));
                results.push(CheckResult {
                    capture: name.clone(),
                    check: format!("play.attempt-{attempt}"),
                    outcome: Outcome::Loss,
                    detail: format!("old-core card loss ({detail}; Xid not visible from the player)"),
                });
                played = (false, format!("card lost in all {attempt} attempts"));
                continue;
            }
            played = (ok, if attempt > 1 { format!("{detail} (attempt {attempt})") } else { detail });
            break;
        }
        results.extend(check_capture(capture, &out, played, options.last.as_deref(), &options.known, options.reference_db)?);
    }
    let bench = Bench { results };
    std::fs::write(options.out.join("bench-result.tsv"), bench.tsv())?;
    std::fs::write(options.out.join("bench-report.txt"), bench.report())?;
    Ok(bench)
}

impl Bench {
    pub fn unknown_failures(&self) -> usize {
        self.results.iter().filter(|r| r.outcome == Outcome::Fail).count()
    }

    pub fn tsv(&self) -> String {
        let mut s = String::from("capture\tcheck\tresult\tdetail\n");
        for r in &self.results {
            let detail = match &r.outcome {
                Outcome::Known(reason) => format!("{} [known: {reason}]", r.detail),
                _ => r.detail.clone(),
            };
            let word = r.outcome.word().to_lowercase();
            let _ = writeln!(s, "{}\t{}\t{word}\t{}", r.capture, r.check, detail.replace(['\t', '\n'], " "));
        }
        s
    }

    /// One screen: a line per capture, a line per check that is not a plain
    /// pass or skip, and the totals.
    pub fn report(&self) -> String {
        let mut s = String::new();
        let mut captures: Vec<&str> = self.results.iter().map(|r| r.capture.as_str()).collect();
        captures.dedup();
        for capture in captures {
            let rows: Vec<&CheckResult> = self.results.iter().filter(|r| r.capture == capture).collect();
            let words: Vec<String> = rows.iter().map(|r| format!("{} {}", r.check, r.outcome.word())).collect();
            let _ = writeln!(s, "{capture}: {}", words.join(", "));
            for r in rows {
                match &r.outcome {
                    Outcome::Fail => {
                        let _ = writeln!(s, "  FAIL {}: {}", r.check, r.detail);
                    }
                    Outcome::Known(reason) => {
                        let _ = writeln!(s, "  known {}: {reason}", r.check);
                    }
                    Outcome::Pass if r.check == "reference.presents" || r.detail.contains("known failure") => {
                        let _ = writeln!(s, "  {}: {}", r.check, r.detail);
                    }
                    _ => {}
                }
            }
        }
        let count = |o: fn(&Outcome) -> bool| self.results.iter().filter(|r| o(&r.outcome)).count();
        let _ = writeln!(
            s,
            "total: {} pass, {} known, {} fail, {} skip; old-core card losses: {}",
            count(|o| *o == Outcome::Pass),
            count(|o| matches!(o, Outcome::Known(_))),
            count(|o| *o == Outcome::Fail),
            count(|o| *o == Outcome::Skip),
            count(|o| *o == Outcome::Loss)
        );
        s
    }
}
