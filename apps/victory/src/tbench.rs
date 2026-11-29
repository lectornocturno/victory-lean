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
    /// The player command, words split on spaces; `{capture}` and `{out}`
    /// are replaced (default: this exe's `tplay {capture} --out {out}`,
    /// under the caller's environment).
    #[arg(long)]
    player: Option<String>,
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
    let player = match &options.player {
        Some(template) => template.split_whitespace().map(str::to_owned).collect(),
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
            vec![exe.to_string_lossy().into_owned(), "tplay".into(), "{capture}".into(), "--out".into(), "{out}".into()]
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
