//! Bench only: every wait and signal of the title queues' line, as it is put
//! in the line and as it is passed or set, one line each, written through at
//! once to the file named by `VICTORY_WAITLOG` (so a card loss leaves the
//! last wait that never passed). Off without the variable.

use std::io::Write;
use std::sync::Mutex;

static FILE: std::sync::OnceLock<Option<Mutex<std::fs::File>>> = std::sync::OnceLock::new();

fn file() -> Option<&'static Mutex<std::fs::File>> {
    FILE.get_or_init(|| {
        let path = std::env::var_os("VICTORY_WAITLOG").filter(|p| !p.is_empty())?;
        std::fs::File::create(path).ok().map(Mutex::new)
    })
    .as_ref()
}

/// Whether the log is on.
#[inline]
pub(crate) fn on() -> bool {
    file().is_some()
}

/// One line: milliseconds since the first, then `what`.
pub(crate) fn line(what: std::fmt::Arguments) {
    let Some(f) = file() else { return };
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let ms = START.get_or_init(std::time::Instant::now).elapsed().as_secs_f64() * 1e3;
    let mut f = f.lock().unwrap_or_else(|e| e.into_inner());
    let _ = writeln!(f, "{ms:.3}\t{what}");
    let _ = f.flush();
}
