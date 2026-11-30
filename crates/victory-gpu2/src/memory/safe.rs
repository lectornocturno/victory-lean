//! Copies of title memory that fail instead of faulting (forked from the old
//! core's `safecopy.rs`, its plain copy only). The title frees, decommits and
//! remaps its memory on its own threads; the notification comes before the
//! change, and the change itself is not held off while the harvest reads.
//! So every read and store of title memory is one `rep movsb` whose fault
//! the spine's handler (`win::install`) sends to the failing exit, after
//! giving a guarded page its write access if that is what faulted.

std::arch::global_asm!(
    ".globl victory_gpu2_safe_copy",
    ".globl victory_gpu2_safe_copy_at",
    ".globl victory_gpu2_safe_copy_after",
    ".globl victory_gpu2_safe_copy_failed",
    // rcx destination, rdx source, r8 bytes; eax: whether all were copied.
    // A leaf that leaves the stack alone (the two registers it must give
    // back are kept in volatile ones), so a stack walk through it works.
    "victory_gpu2_safe_copy:",
    "mov r10, rsi",
    "mov r11, rdi",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "mov rcx, r8",
    "victory_gpu2_safe_copy_at:",
    "rep movsb",
    "victory_gpu2_safe_copy_after:",
    "mov eax, 1",
    "mov rsi, r10",
    "mov rdi, r11",
    "ret",
    "victory_gpu2_safe_copy_failed:",
    "xor eax, eax",
    "mov rsi, r10",
    "mov rdi, r11",
    "ret",
);

unsafe extern "C" {
    fn victory_gpu2_safe_copy(dst: *mut u8, src: *const u8, len: usize) -> u32;
    fn victory_gpu2_safe_copy_at();
    fn victory_gpu2_safe_copy_after();
    fn victory_gpu2_safe_copy_failed();
}

/// Copies `len` bytes; false if a page of either side was not there (then
/// some bytes may have been copied).
///
/// # Safety
/// What of the two ranges is not title memory must be valid, and no Rust
/// reference may cover the destination. The spine's handler is installed.
pub(crate) unsafe fn copy(dst: *mut u8, src: *const u8, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    // SAFETY: a fault on either side leaves through the failing exit.
    unsafe { victory_gpu2_safe_copy(dst, src, len) != 0 }
}

/// For the handler: where a fault at instruction `at` goes on, if it is
/// [`copy`]'s.
pub(crate) fn failing_exit(at: usize) -> Option<usize> {
    let (from, to) = (victory_gpu2_safe_copy_at as *const () as usize, victory_gpu2_safe_copy_after as *const () as usize);
    (from..to).contains(&at).then_some(victory_gpu2_safe_copy_failed as *const () as usize)
}

/// Reads title memory `[at, at + dst.len())`; 4 KiB pages that are not there
/// read as zeros. Whether all could be read.
pub(crate) fn read(at: usize, dst: &mut [u8]) -> bool {
    // SAFETY: our buffer; the title side may fail.
    if unsafe { copy(dst.as_mut_ptr(), at as *const u8, dst.len()) } {
        return true;
    }
    let mut all = true;
    let end = at + dst.len();
    let mut p = at;
    while p < end {
        let to = ((p | 0xfff) + 1).min(end);
        let piece = &mut dst[p - at..to - at];
        // SAFETY: as above.
        if !unsafe { copy(piece.as_mut_ptr(), p as *const u8, piece.len()) } {
            piece.fill(0);
            all = false;
        }
        p = to;
    }
    all
}

/// Stores `bytes` at title address `at`, 4 KiB page by page; pages that
/// cannot be written are skipped. Whether all were stored.
pub(crate) fn store(at: usize, bytes: &[u8]) -> bool {
    let mut all = true;
    let end = at + bytes.len();
    let mut p = at;
    while p < end {
        let to = ((p | 0xfff) + 1).min(end);
        // SAFETY: our bytes; the title side may fail.
        all &= unsafe { copy(p as *mut u8, bytes[p - at..].as_ptr(), to - p) };
        p = to;
    }
    all
}
