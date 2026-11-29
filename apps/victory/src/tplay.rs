//! `victory tplay`: a title-side capture played through the core
//! (`docs/title-capture.md`, "Player"). `--dry` only reads it: every record
//! read, every call that cannot be read named, per-frame call counts.

mod play;

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::Args;

#[derive(Args)]
pub(crate) struct Tplay {
    /// The folder given as VICTORY_TCAPTURE, or its `calls.bin`.
    capture: PathBuf,
    /// Only read the capture; nothing is played.
    #[arg(long)]
    dry: bool,
    /// Where each present's picture goes (`present-<n>.png`, `presents.tsv`)
    /// and the summary (`play.txt`).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Window frames to play, `a..b` (1-based, inclusive), or `all`. Default
    /// `1..1`: later frames lose the card on the old core so far (decision
    /// of 2026-11-29; the bench plays what completes).
    #[arg(long, default_value = "1..1")]
    frames: String,
    /// Play the journal only (up to the window's start).
    #[arg(long)]
    journal_only: bool,
    /// After the play: what the card-written textures hold (how many bytes
    /// are not zero), the largest first.
    #[arg(long)]
    targets: bool,
    /// Apply the run's CPU-write pages whole, also where the run's card
    /// wrote (by default those parts are left to this play's card).
    #[arg(long)]
    keep_card_writes: bool,
    /// Drain the core's line and let the card go idle before each point's
    /// CPU writes, slots and upload memory are applied.
    #[arg(long)]
    serial: bool,
    /// The console the capture's run was (`series-x`: 2560x1440 display).
    #[arg(long, default_value = "series-x")]
    console: String,
}

pub(crate) fn run(options: Tplay) -> Result<()> {
    if options.dry {
        let dry = victory_hle::tcapture::read::dry(&options.capture).map_err(anyhow::Error::msg)?;
        print!("{}", dry.text);
        if dry.unread > 0 {
            bail!("{} calls could not be read", dry.unread);
        }
        return Ok(());
    }
    let frames = match options.frames.as_str() {
        "all" => None,
        f => {
            let (a, b) = f.split_once("..").unwrap_or((f, f));
            Some((a.parse()?, b.parse()?))
        }
    };
    // One list-translation thread unless asked otherwise: with the core's
    // eight, plays lost the card intermittently (6 of 9 two-frame plays);
    // with one, three of three played clean and alike.
    // A play has two frames; the core takes many to bring the textures
    // shaders pick by index to the card (`victory_gpu::bench`): at once
    // here, unless `TPLAY_NO_TEXTURES_NOW` (or the variable is given).
    if std::env::var_os("VICTORY_BENCH_TEXTURES_NOW").is_none() && std::env::var_os("TPLAY_NO_TEXTURES_NOW").is_none() {
        // SAFETY: before any thread of the play is started.
        unsafe { std::env::set_var("VICTORY_BENCH_TEXTURES_NOW", "1") };
    }
    if std::env::var_os("VICTORY_THIN_THREADS").is_none() {
        // SAFETY: no other thread of ours runs yet.
        unsafe { std::env::set_var("VICTORY_THIN_THREADS", "1") };
    }
    // As `victory run` sets up the core for the title.
    match options.console.as_str() {
        "series-x" => {
            victory_hle::console::set(victory_hle::console::Console::SeriesX);
            victory_hle::dxgi::set_display_size(2560, 1440);
        }
        "series-s" => victory_hle::console::set(victory_hle::console::Console::SeriesS),
        other => bail!("unknown console {other}"),
    }
    let cfg = victory_core::Config::load()?;
    victory_hle::modules::d3d12x::use_shader_cache(cfg.cache_subdir("shaders")?);
    victory_loader::report_crashes();
    let ok = play::play(play::Options { capture: options.capture, out: options.out, frames, journal_only: options.journal_only, targets: options.targets, keep_card_writes: options.keep_card_writes, serial: options.serial })?;
    if !ok {
        bail!(
            "the play did not reach the end in order: a device error, a title fence wait given up, or a wait \
             for the translator at its cap (play.txt)"
        );
    }
    Ok(())
}
