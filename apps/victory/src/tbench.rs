//! `victory tbench`: every capture through the player, compared with its
//! reference and the last good run, known failures applied; the logic is
//! in `victory-bench`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Args;
use victory_bench::bench;

#[derive(Args)]
pub(crate) struct Tbench {
    /// Capture folders (each with `reference/`, optionally `floor.txt`).
    #[arg(required = true)]
    captures: Vec<PathBuf>,
    /// Where the outputs go: `<OUT>/<capture name>/`, `bench-result.tsv`,
    /// `bench-report.txt`.
    #[arg(long)]
    out: PathBuf,
    /// The player command, words split on spaces; `{capture}`, `{out}` and
    /// `{frames}` are replaced (default: this exe's `tplay {capture} --out
    /// {out} --frames {frames}`, under the caller's environment).
    #[arg(long)]
    player: Option<String>,
    /// Window frames each play is asked for, `a..b` (1-based, inclusive) or
    /// `all` (default `1..1`; `all` with a `--player` that does not hold
    /// `{frames}`). Every reference present within them must be played: one
    /// that is not fails `reference.presents`.
    #[arg(long)]
    frames: Option<String>,
    /// The fewest presents a play must produce, else its `play` check fails
    /// (default: the capture's reference presents with `--frames all`, else
    /// the last frame asked for, or the reference's count if that is less).
    #[arg(long)]
    min_presents: Option<u32>,
    /// The known-failure list (default: `bench/known-failures.toml` if it
    /// is there).
    #[arg(long)]
    known: Option<PathBuf>,
    /// The last good run's `--out` folder.
    #[arg(long)]
    last: Option<PathBuf>,
    /// Play attempts per capture when the old core loses the card; each
    /// loss is listed (`play.attempt-<n>`, result `loss`).
    #[arg(long, default_value_t = 3)]
    attempts: u32,
    /// PSNR threshold (dB) against each capture's reference (the live
    /// title run, different timing); default: the capture's
    /// `reference-db.txt`, else 30. The last-run check keeps the floor.
    #[arg(long)]
    reference_db: Option<f64>,
}

pub(crate) fn run(options: Tbench) -> Result<()> {
    let frames = match (&options.frames, &options.player) {
        (Some(text), _) => bench::Frames::parse(text)?,
        // A player that is not told the frames is held to the whole window:
        // nothing it left unplayed is dropped from the checks.
        (None, Some(template)) if !template.contains("{frames}") => bench::Frames::parse("all")?,
        (None, _) => bench::Frames::default(),
    };
    let player: Vec<String> = match &options.player {
        Some(template) => {
            // The checks follow --frames: a player that is not told them
            // would be measured against frames it did not play.
            if options.frames.is_some() && !template.contains("{frames}") {
                anyhow::bail!("--frames with --player: the player command must hold {{frames}} (e.g. `--frames {{frames}}`)");
            }
            template.split_whitespace().map(str::to_owned).collect()
        }
        None => {
            let exe = std::env::current_exe().context("finding this exe")?;
            // The player needs a build linked at a high base (a game run
            // has title memory right after this exe's default base).
            let head = std::fs::read(&exe).context("reading this exe")?;
            let pe = head.get(0x3c..0x40).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
            let base = head.get(pe + 48..pe + 56).map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap()));
            if base == 0x1_4000_0000 {
                anyhow::bail!(
                    "this victory.exe is linked at the default base {base:#x}, where a game run has title memory: \
                     use a player build (EXTRA_RUSTFLAGS=\"-C link-arg=/BASE:0x7ff700000000\") or --player"
                );
            }
            let words = ["tplay", "{capture}", "--out", "{out}", "--frames", "{frames}"];
            std::iter::once(exe.to_string_lossy().into_owned()).chain(words.map(str::to_owned)).collect()
        }
    };
    let default_known = Path::new("bench/known-failures.toml");
    let known = match &options.known {
        Some(path) => bench::read_known(path)?,
        None if default_known.exists() => bench::read_known(default_known)?,
        None => Vec::new(),
    };
    let result = bench::run(&bench::Options {
        captures: options.captures,
        player,
        asked: bench::Asked { frames, min_presents: options.min_presents },
        known,
        last: options.last,
        out: options.out.clone(),
        attempts: options.attempts,
        reference_db: options.reference_db,
    })?;
    print!("{}", result.report());
    println!("written: {}", options.out.join("bench-result.tsv").display());
    if result.unknown_failures() > 0 {
        std::process::exit(1);
    }
    Ok(())
}
