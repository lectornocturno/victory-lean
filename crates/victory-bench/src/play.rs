//! A player's output folder (or a capture's `reference/` folder):
//! `present-<n>.png`, `presents.tsv`, `play.txt`, optional `checksums.tsv`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// One row of `presents.tsv`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Present {
    pub n: u32,
    pub frame: String,
    pub w: u32,
    pub h: u32,
    pub format: String,
    pub hash: String,
}

/// One row of `checksums.tsv`: a resource's checksum at a checkpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checksum {
    pub n: u32,
    pub submission: String,
    pub resource: String,
    pub hash: String,
}

#[derive(Clone, Debug, Default)]
pub struct Play {
    pub dir: PathBuf,
    /// The `# hash=<algo>` of `presents.tsv`.
    pub hash_algo: String,
    pub presents: Vec<Present>,
    /// `None` when the folder has no `checksums.tsv`.
    pub checksums: Option<Vec<Checksum>>,
    /// `play.txt`'s `key: value` lines, in order.
    pub summary: Vec<(String, String)>,
}

pub fn present_png(dir: &Path, n: u32) -> PathBuf {
    dir.join(format!("present-{n:04}.png"))
}

impl Play {
    pub fn png(&self, n: u32) -> PathBuf {
        present_png(&self.dir, n)
    }

    /// Reads a folder. `presents.tsv` is required; the rest is optional.
    pub fn read(dir: &Path) -> Result<Self> {
        let tsv = dir.join("presents.tsv");
        let text = std::fs::read_to_string(&tsv).with_context(|| format!("reading {}", tsv.display()))?;
        let mut play = Play { dir: dir.to_owned(), ..Default::default() };
        let mut columns: Option<BTreeMap<String, usize>> = None;
        for (i, line) in text.lines().enumerate() {
            if let Some(comment) = line.strip_prefix('#') {
                if let Some(algo) = comment.trim().strip_prefix("hash=") {
                    play.hash_algo = algo.trim().to_owned();
                }
                continue;
            }
            if line.trim().is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            let Some(cols) = &columns else {
                columns = Some(fields.iter().enumerate().map(|(i, f)| (f.trim().to_owned(), i)).collect());
                continue;
            };
            let get = |name: &str| cols.get(name).and_then(|&c| fields.get(c)).map_or("", |f| f.trim());
            let n = get("n")
                .parse()
                .with_context(|| format!("{} line {}: bad present number", tsv.display(), i + 1))?;
            play.presents.push(Present {
                n,
                frame: get("frame").to_owned(),
                w: get("w").parse().unwrap_or(0),
                h: get("h").parse().unwrap_or(0),
                format: get("format").to_owned(),
                hash: get("hash").to_owned(),
            });
        }

        let sums = dir.join("checksums.tsv");
        if sums.exists() {
            let text = std::fs::read_to_string(&sums).with_context(|| format!("reading {}", sums.display()))?;
            let mut list = Vec::new();
            for line in text.lines() {
                let f: Vec<&str> = line.split('\t').map(str::trim).collect();
                if line.starts_with('#') || f.len() < 4 {
                    continue;
                }
                // A header line (or anything else without a number) is skipped.
                let Ok(n) = f[0].parse() else { continue };
                list.push(Checksum {
                    n,
                    submission: f[1].to_owned(),
                    resource: f[2].to_owned(),
                    hash: f[3].to_owned(),
                });
            }
            play.checksums = Some(list);
        }

        if let Ok(text) = std::fs::read_to_string(dir.join("play.txt")) {
            for line in text.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    play.summary.push((k.trim().to_owned(), v.trim().to_owned()));
                }
            }
        }
        Ok(play)
    }
}

/// Writes a folder in the player's layout (tests, synthetic folders).
pub fn write(dir: &Path, algo: &str, presents: &[(Present, Option<&crate::png::Rgb>)], checksums: Option<&[Checksum]>) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut tsv = format!("# hash={algo}\nn\tframe\tw\th\tformat\thash\n");
    for (p, image) in presents {
        tsv += &format!("{}\t{}\t{}\t{}\t{}\t{}\n", p.n, p.frame, p.w, p.h, p.format, p.hash);
        if let Some(image) = image {
            crate::png::write(&present_png(dir, p.n), image)?;
        }
    }
    std::fs::write(dir.join("presents.tsv"), tsv)?;
    if let Some(list) = checksums {
        let mut text = String::from("n\tsubmission\tresource\thash\n");
        for c in list {
            text += &format!("{}\t{}\t{}\t{}\n", c.n, c.submission, c.resource, c.hash);
        }
        std::fs::write(dir.join("checksums.tsv"), text)?;
    }
    std::fs::write(dir.join("play.txt"), "end: reached\ndevice errors: 0\n")?;
    Ok(())
}
