//! With the 1440p output (`VICTORY_NATIVE_1440P=1`, which the runner sets
//! only for the retail image it patches) and `VICTORY_UI_SIZE=screen`
//! (candidate, off by default): the title keeps two sizes side by side, the
//! output's and a legacy interface size. On the stock Series X image both
//! are 3840x2160; the 1440p patch changes the output's alone, and the
//! interface is laid out about 1.5 times too large. This keeps the legacy
//! size equal to the output's, as on the stock image: written as soon as the
//! title has set it, and again whenever it differs.

use std::time::{Duration, Instant};

/// The output's size and the legacy interface size (two dwords each), as
/// offsets in the retail image (the same image `native_1440p` checks).
const OUTPUT: usize = 0x0a94_38cc;
const LEGACY: usize = 0x0a94_38ec;

pub(crate) fn start(base: usize) {
    if base == 0
        || std::env::var("VICTORY_NATIVE_1440P").as_deref() != Ok("1")
        || std::env::var("VICTORY_UI_SIZE").as_deref().map(str::trim) != Ok("screen")
    {
        return;
    }
    // The interface on a plane of its own: the title keeps the 3840x2160
    // interface size, which must not be rewritten.
    if std::env::var("VICTORY_UI_PLANE").as_deref() == Ok("1") {
        tracing::info!("VICTORY_UI_SIZE=screen does nothing with VICTORY_UI_PLANE=1");
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-ui-size".into()).spawn(move || {
            let began = Instant::now();
            let mut written = 0u64;
            loop {
                if let (Some(output), Some(legacy)) = (read(base + OUTPUT), read(base + LEGACY))
                    && output[0] != 0
                    && output[1] != 0
                    && legacy[0] != 0
                    && legacy != output
                    && write(base + LEGACY, output)
                {
                    written += 1;
                    if written <= 4 {
                        tracing::info!(
                            from = ?legacy, to = ?output, written,
                            "the legacy interface size made the output's (VICTORY_UI_SIZE=screen)"
                        );
                    }
                }
                // Closely while the title starts up, then now and then.
                std::thread::sleep(if began.elapsed() < Duration::from_secs(60) {
                    Duration::from_micros(500)
                } else {
                    Duration::from_millis(100)
                });
            }
        });
    });
}

fn read(at: usize) -> Option<[u32; 2]> {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut value = [0u32; 2];
    // SAFETY: the kernel copies at most eight bytes into `value`, and fails
    // where there is nothing to read.
    let ok = unsafe {
        ReadProcessMemory(GetCurrentProcess(), at as *const _, value.as_mut_ptr().cast(), 8, std::ptr::null_mut())
    };
    (ok != 0).then_some(value)
}

fn write(at: usize, value: [u32; 2]) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: eight bytes of the title's writable data, where it keeps the
    // size; the kernel fails where nothing is mapped.
    unsafe {
        WriteProcessMemory(GetCurrentProcess(), at as *const _, value.as_ptr().cast(), 8, std::ptr::null_mut()) != 0
    }
}
