//! Diagnostics (`VICTORY_IMAGE_WATCH`; off by default): words of the title's
//! image, logged once a second, for what a launch's own counters say (how
//! much of its streaming memory it uses, whether an allocation failed) where
//! two launches end up with different pictures.
//!
//! `VICTORY_IMAGE_WATCH=used=98d26d8:8,failed=98d26d0:1`: a name, the offset
//! in the image (hexadecimal) and the bytes (1, 2, 4 or 8). An offset may
//! go on through pointers: `scale=7bc7e68>98:4` reads the pointer at image
//! offset 7bc7e68, then four bytes at that pointer plus 0x98 (any number of
//! `>` steps; a null or unreadable pointer reads as unknown).

use std::time::Duration;

struct Word {
    name: String,
    offset: usize,
    /// Offsets added to each pointer read on the way (none: the image's own word).
    then: Vec<usize>,
    bytes: usize,
}

/// The words `text` names; what cannot be read of it is left out.
fn words(text: &str) -> Vec<Word> {
    text.split(',')
        .filter_map(|part| {
            let (name, rest) = part.trim().split_once('=')?;
            let (path, bytes) = rest.split_once(':').unwrap_or((rest, "8"));
            let hex = |text: &str| usize::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok();
            let mut steps = path.split('>');
            let offset = hex(steps.next()?)?;
            let then = steps.map(hex).collect::<Option<Vec<_>>>()?;
            let bytes = bytes.trim().parse().ok().filter(|n| matches!(n, 1 | 2 | 4 | 8))?;
            Some(Word { name: name.trim().to_owned(), offset, then, bytes })
        })
        .collect()
}

/// `word` of the image at `base`; `None` if it (or a pointer on the way) cannot be read.
fn read(base: usize, word: &Word) -> Option<u64> {
    let mut at = base.checked_add(word.offset)?;
    for step in &word.then {
        let pointer = read_at(at, 8)? as usize;
        if pointer == 0 {
            return None;
        }
        at = pointer.checked_add(*step)?;
    }
    read_at(at, word.bytes)
}

/// `bytes` (at most eight) at `at`; `None` if they cannot be read.
fn read_at(at: usize, bytes: usize) -> Option<u64> {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut value = [0u8; 8];
    // SAFETY: the kernel copies at most eight bytes into `value`, and fails
    // where there is nothing to read.
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            at as *const _,
            value.as_mut_ptr().cast(),
            bytes.min(8),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then(|| u64::from_le_bytes(value))
}

/// Starts watching the image at `base`, if asked for.
pub(crate) fn start(base: usize) {
    let Ok(text) = std::env::var("VICTORY_IMAGE_WATCH") else {
        return;
    };
    let words = words(&text);
    if base == 0 || words.is_empty() {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-image-watch".into()).spawn(move || {
            let mut last = Vec::new();
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let now: Vec<Option<u64>> = words.iter().map(|word| read(base, word)).collect();
                if now == last {
                    continue;
                }
                let values: Vec<String> = words
                    .iter()
                    .zip(&now)
                    .map(|(word, value)| match value {
                        Some(value) => format!("{}={value:#x}", word.name),
                        None => format!("{}=?", word.name),
                    })
                    .collect();
                tracing::info!("the title's image: {}", values.join(" "));
                last = now;
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_read_where_they_are_named() {
        let all = words("used=98d26d8:8, failed = 0x10:1,odd=3:3,none,bad=1>zz:4");
        assert_eq!(all.len(), 2);
        assert_eq!((all[0].name.as_str(), all[0].offset, all[0].bytes), ("used", 0x98d_26d8, 8));
        assert_eq!((all[1].name.as_str(), all[1].offset, all[1].bytes), ("failed", 0x10, 1));
        assert!(all[0].then.is_empty());
        let memory = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let word = |offset, bytes| Word { name: String::new(), offset, then: Vec::new(), bytes };
        let base = memory.as_ptr() as usize;
        assert_eq!(read(base, &word(0, 4)), Some(0x4433_2211));
        assert_eq!(read(base, &word(2, 1)), Some(0x33));
        assert_eq!(read(8, &word(0, 8)), None);
    }

    /// `a>b>c`: the pointer at the image's `a`, then the pointer at it plus
    /// `b`, then the word at that plus `c`; a null pointer reads as unknown.
    #[test]
    fn words_are_read_through_pointers() {
        let target = [0u32, 0x4510_e000, 0x44b4_0000];
        let middle: [usize; 2] = [0, target.as_ptr() as usize];
        let image: [usize; 3] = [0, middle.as_ptr() as usize, 0];
        let base = image.as_ptr() as usize;
        let all = words("h=8>8>8:4,w=8>8>4:4,null=10>0:4");
        assert_eq!(all[0].then, [8, 8]);
        assert_eq!(read(base, &all[0]), Some(0x44b4_0000));
        assert_eq!(read(base, &all[1]), Some(0x4510_e000));
        assert_eq!(read(base, &all[2]), None);
    }
}
