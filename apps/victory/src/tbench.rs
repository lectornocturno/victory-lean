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
}

pub(crate) fn run(options: Tbench) -> Result<()> {
    let player = match &options.player {
        Some(template) => template.split_whitespace().map(str::to_owned).collect(),
        None => {
            let exe = std::env::current_exe().context("finding this exe")?;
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
    })?;
    print!("{}", result.report());
    println!("written: {}", options.out.join("bench-result.tsv").display());
    if result.unknown_failures() > 0 {
        std::process::exit(1);
    }
    Ok(())
}
