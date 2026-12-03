//! Command allocators and lists (session 2.3 records, session 2.8
//! translates). **Owns** the allocator and list tables ([`ALLOCATOR`],
//! [`LIST`], [`NEWER_LIST`]) and the device slots of [`fill_device`]. 2.3
//! filled the recording slots; 2.8 changes only what recording hands over,
//! not the slots (so the two do not edit the same lines).
//!
//! 2.3: allocators and lists as **recorders only**: every list call is
//! written down as it comes ([`record`]; the list object's prefix is
//! `families::ListPrefix`: the put limits stay 0 so every command is a
//! call), and `Close` hands the [`Recorded`] to translation workers.
//!
//! Translation runs on workers, never on the submit thread ([`translate`]).
//!
//! 2.8: translation workers turn a [`Recorded`] into a [`Translated`]: draw
//! state, pipeline, root constants, table base slots, vertex/index views
//! into the mirror (`memory::locate`), barriers, rectangle lists, value-wait
//! cuts, bench hooks. It makes **no** host object or descriptor per draw
//! (`budget::Counter::PerDrawObjects`) and defers **no** CPU step from a
//! draw to submission (`budget::Counter::DeferredSteps`): both read 0.
//!
//! A list submitted again without a reset runs its content again: the
//! recording and its translation stay with the list until its next reset,
//! not consumed by the first submission (the title submits one list every
//! frame without recording it again; see `line`).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) mod marks;
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) mod probe;
#[cfg(windows)]
pub(crate) mod profile;
pub(crate) mod record;
pub(crate) mod translate;

use std::cell::UnsafeCell;
use std::sync::{Arc, OnceLock};

use crate::families::{AllocatorPrefix, ListPrefix, child, newer_list_slot};
use crate::object::{
    self, ALLOCATOR as K_ALLOCATOR, E_INVALIDARG, HRESULT, Iid, LIST as K_LIST, NEWER_LIST as L_NEWER_LIST, OLD, Object,
    PAGEABLE_IIDS, S_OK, Table, This, guid,
};

const ALLOCATOR_IIDS: [Iid; 4] = [
    guid(0x6102dee4, 0xaf59, 0x4b09, [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24]),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// The list interfaces up to `ID3D12GraphicsCommandList6`: those whose ids
/// are the same as on PC, the console's own List5 and List6 (the title asks
/// for List6), then the device child's.
const LIST_IIDS: [Iid; 10] = [
    guid(0x7116d91c, 0xe7e4, 0x47ce, [0xb8, 0xc6, 0xec, 0x81, 0x68, 0xf4, 0x37, 0xe5]),
    guid(0x5b160d0f, 0xac1b, 0x4185, [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55]),
    guid(0x553103fb, 0x1fe7, 0x4557, [0xbb, 0x38, 0x94, 0x6d, 0x7d, 0x0e, 0x7c, 0xa7]),
    guid(0x38c3e585, 0xff17, 0x412c, [0x91, 0x50, 0x4f, 0xc6, 0xf9, 0xd7, 0x2a, 0x28]),
    guid(0x6fda83a7, 0xb84c, 0x4e38, [0x9a, 0xc8, 0xc7, 0xbd, 0x22, 0x01, 0x6b, 0x3d]),
    guid(0x8754318e, 0xd3a9, 0x4541, [0x98, 0xcf, 0x64, 0x5b, 0x50, 0xdc, 0x48, 0x74]),
    guid(0x55050859, 0x4024, 0x474c, [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74]),
    guid(0xc3827890, 0x4024, 0x474c, [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74]),
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// The allocator table.
pub(crate) static ALLOCATOR: Table<24> = {
    let mut f = child::<K_ALLOCATOR, OLD, 24>();
    f[0] = allocator_query as *const ();
    f[2] = allocator_release as *const ();
    f[8] = allocator_reset as *const (); // 0x40
    f[9] = object::ignore as *const (); // 0x48 allocation callback
    Table(f)
};
/// The list table, old layout.
pub(crate) static LIST: Table<160> = Table(list_table(false));
/// The list table, newer layout: old slot `s >= 59` at `s + 2`
/// ([`crate::families::newer_list_slot`]), plus 142, 146 (`Barrier`) and
/// 148 (`AllocateUploadX`) of its own.
pub(crate) static NEWER_LIST: Table<160> = Table(list_table(true));

/// Methods that change nothing the card sees, by old slot: the pixel shader
/// depth order (73), the driver hint (99) and the shading rate (124), as in
/// the old core.
const IGNORED: [usize; 3] = [73, 99, 124];

const fn list_table(newer: bool) -> [*const (); 160] {
    let mut f = if newer { child::<K_LIST, L_NEWER_LIST, 160>() } else { child::<K_LIST, OLD, 160>() };
    f[0] = list_query as *const ();
    f[2] = list_release as *const ();
    f[8] = list_type as *const (); // 0x40: returns a value
    let mut i = 0;
    while i < record::METHODS.len() {
        let (slot, method) = record::METHODS[i];
        f[if newer { newer_list_slot(slot) } else { slot }] = method;
        i += 1;
    }
    let mut i = 0;
    while i < IGNORED.len() {
        let slot = IGNORED[i];
        f[if newer { newer_list_slot(slot) } else { slot }] = object::ignore as *const ();
        i += 1;
    }
    let mut i = 0;
    while newer && i < record::NEWER_METHODS.len() {
        f[record::NEWER_METHODS[i].0] = record::NEWER_METHODS[i].1;
        i += 1;
    }
    f
}

/// The list device slots: 9 `CreateCommandAllocator`, 12
/// `CreateCommandList`, 73 `CreateCommandListX`.
pub(crate) const fn fill_device(mut f: [*const (); 160]) -> [*const (); 160] {
    f[9] = create_allocator as *const (); // 0x48
    f[12] = create_list as *const (); // 0x60
    f[73] = create_list_x as *const (); // 0x248
    f
}

/// A title list's closed recording: the calls as they came (2.3 fills it;
/// translation reads it). Shared by the list (until its next reset) and
/// every submission naming it.
#[derive(Debug)]
pub struct Recorded {
    /// The title list (its address).
    pub list: usize,
    /// Which recording of the list this is (counts resets).
    pub number: u64,
    /// The list type.
    pub kind: u32,
    /// The words of [`record`].
    pub words: Vec<u64>,
    pub calls: u64,
    /// The pipelines it binds, held since the call (the words name them by
    /// index).
    pub held: record::Held,
    /// Filled once by a translation worker.
    pub translated: OnceLock<Translated>,
    /// A second translation (C6), made once when the first left out draws
    /// whose pipelines were still being made and the recording is submitted
    /// again later (`translate::again`): submissions from then on run it.
    pub again: OnceLock<Translated>,
    /// Submissions the line has unfolded (C6: only a recording unfolded more
    /// than once is translated again).
    pub unfolded: std::sync::atomic::AtomicU32,
    /// Its allocator's `AllocateUploadX` memory, held with the recording
    /// (given back once its allocator was reset and every recording made
    /// from it is gone: after the landing of every batch that sent them; 2.8c).
    pub uploads: record::SharedUploads,
}

impl Recorded {
    /// Its translation, once there: the second one once it is made.
    pub fn translated(&self) -> Option<&Translated> {
        self.again.get().or_else(|| self.translated.get())
    }
}

/// What a recording became ([`translate`]): pieces
/// cut at value waits, and the texture states it needs at entry and leaves
/// at exit (the line's stitch transitions between lists from these).
#[derive(Debug, Default)]
pub struct Translated {
    /// The pieces, in order. The first has no gates of its own.
    pub pieces: Vec<Piece>,
    pub entry: Vec<(crate::texture::Subresource, crate::texture::TextureState)>,
    pub exit: Vec<(crate::texture::Subresource, crate::texture::TextureState)>,
    /// Readback entries this translation made (`readback::written`, copy
    /// entries): released when the translation goes. The line and the
    /// landing hold the recording (`Arc<Recorded>`) until the last batch
    /// that sent it has landed, so a release never comes before that
    /// (digest section 17, protocol item 4).
    pub readbacks: Readbacks,
    /// What the host lists name and must outlive them (host pipelines, host
    /// heaps, host textures): held with the translation, which the line
    /// holds until the last batch that sent it has landed.
    pub kept: Kept,
    /// Pipelines this translation left draws out for while they were still
    /// being made (C6): taken by the worker, which may translate the
    /// recording again once they have settled (`translate::again`).
    pub waits: Waits,
}

/// Pipelines a translation waited for in vain (still being made).
#[derive(Default)]
pub struct Waits(#[cfg(windows)] pub Vec<crate::pipeline::Held>);

impl std::fmt::Debug for Waits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(windows)]
        return write!(f, "Waits({})", self.0.len());
        #[cfg(not(windows))]
        f.write_str("Waits")
    }
}

/// Objects a translation's host lists name.
#[derive(Default)]
pub struct Kept(pub Vec<Box<dyn std::any::Any + Send + Sync>>);

impl std::fmt::Debug for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Kept({})", self.0.len())
    }
}

/// Readback entries released when dropped.
#[derive(Debug, Default)]
pub struct Readbacks(pub Vec<crate::memory::ReadbackIndex>);

impl Drop for Readbacks {
    fn drop(&mut self) {
        for &i in &self.0 {
            translate::checks::released(i.0);
            #[cfg(windows)]
            crate::memory::readback::release(i);
        }
    }
}

/// One piece of a list: what it waits for before it may run, its host list,
/// and what landing does once it has run.
#[derive(Debug, Default)]
pub struct Piece {
    pub gates: Vec<crate::line::Gate>,
    /// The piece's host list (None: nothing for the card, landing only).
    pub host: Option<Arc<crate::line::HostList>>,
    pub landing: Vec<crate::line::Landing>,
    /// The title ranges its host list writes on the card, merged: handed to
    /// the spine when the piece is sent, read back by the next harvest
    /// (`memory::narrow`).
    pub written: Arc<Vec<(u64, u64)>>,
    /// The title memory its host list names (`memory::scope`): the harvest
    /// it waits for looks at least at that.
    pub reads: Arc<crate::memory::scope::Reads>,
}

#[repr(C)]
struct Allocator {
    prefix: AllocatorPrefix,
    /// Upload memory handed out since its last reset (2.8c).
    uploads: std::sync::Mutex<record::SharedUploads>,
}

/// The upload memory of `allocator` (one of ours) now.
fn allocator_uploads(allocator: This) -> record::SharedUploads {
    // SAFETY: the title passes one of our allocators (checked non-null).
    let a = unsafe { &*allocator.cast::<Allocator>() };
    a.uploads.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// A list's recording begins on `allocator`: its uploads come from it.
pub(super) fn use_allocator(this: This, allocator: This) {
    front(this).uploads = allocator_uploads(allocator);
}

#[repr(C)]
struct List {
    prefix: ListPrefix,
    /// Written only by the thread recording the list (one at a time, as in
    /// D3D12), and read by submission only while the list is closed.
    front: UnsafeCell<record::Front>,
}

/// The list's recording side.
fn front<'a>(this: This) -> &'a mut record::Front {
    // SAFETY: `this` is one of our lists; a list is recorded by one thread
    // at a time and not submitted while it records (the old core's rule).
    unsafe { &mut *(*this.cast::<List>()).front.get() }
}

fn kind(this: This) -> u32 {
    // SAFETY: one of our lists.
    unsafe { (*this.cast::<List>()).prefix.kind }
}

/// Closes the list's recording and hands it to translation.
fn close(this: This) {
    let f = front(this);
    if !f.open {
        return;
    }
    f.open = false;
    let recorded = Arc::new(Recorded {
        list: this as usize,
        number: f.number,
        kind: kind(this),
        words: std::mem::take(&mut f.words),
        calls: f.calls,
        held: std::mem::take(&mut f.held),
        translated: OnceLock::new(),
        again: OnceLock::new(),
        unfolded: Default::default(),
        uploads: f.uploads.clone(),
    });
    f.closed = Some(recorded.clone());
    translate::translate(recorded);
}

/// What a submission of list `this` runs: its last closed recording.
pub(crate) fn submitted(this: This) -> Option<Arc<Recorded>> {
    if this.is_null() {
        return None;
    }
    let f = front(this);
    if f.open {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!("a list was submitted while it records: it is left out"));
        return None;
    }
    f.closed.clone()
}

extern "system" fn create_allocator(_: This, kind: u32, iid: *const Iid, out: *mut This) -> HRESULT {
    let allocator = Box::new(Allocator { prefix: AllocatorPrefix { object: Object::new(&ALLOCATOR), kind }, uploads: Default::default() });
    object::hand_out(K_ALLOCATOR, allocator, iid, &ALLOCATOR_IIDS, out)
}

/// Lists start open, as in D3D12.
extern "system" fn create_list(
    _: This,
    _nodes: u32,
    kind: u32,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    new_list(kind, allocator, pipeline, iid, out)
}

/// The console's list description: type, flags, node mask, barrier batch.
#[repr(C)]
#[derive(Debug)]
struct ListDesc {
    kind: u32,
    flags: u32,
    nodes: u32,
    barrier_batch: u32,
}

extern "system" fn create_list_x(
    _: This,
    desc: *const ListDesc,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    new_list(desc.kind, allocator, pipeline, iid, out)
}

fn new_list(kind: u32, allocator: This, pipeline: This, iid: *const Iid, out: *mut This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    let table = if crate::device::newer() { NEWER_LIST.0.as_ptr() } else { LIST.0.as_ptr() };
    let mut list = Box::new(List { prefix: ListPrefix::new(table, kind), front: UnsafeCell::new(record::Front::default()) });
    crate::pipeline::bound(pipeline);
    list.front.get_mut().begin(pipeline);
    list.front.get_mut().uploads = allocator_uploads(allocator);
    object::hand_out(K_LIST, list, iid, &LIST_IIDS, out)
}

extern "system" fn allocator_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(K_ALLOCATOR, iid, object::is(iid, &ALLOCATOR_IIDS).then_some(this), out)
}
extern "system" fn allocator_release(this: This) -> u32 {
    object::release_boxed::<Allocator>(this)
}
/// Recordings own their words. The allocator lets go of its upload memory:
/// it goes back once every recording made from it is gone too (after the
/// card has finished with them; 2.8c).
extern "system" fn allocator_reset(this: This) -> HRESULT {
    if !this.is_null() {
        // SAFETY: one of our allocators.
        let a = unsafe { &*this.cast::<Allocator>() };
        *a.uploads.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
    }
    S_OK
}
extern "system" fn list_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(K_LIST, iid, object::is(iid, &LIST_IIDS).then_some(this), out)
}
extern "system" fn list_release(this: This) -> u32 {
    object::release_boxed::<List>(this)
}
extern "system" fn list_type(this: This) -> u32 {
    kind(this)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::slot;

    fn make_list() -> This {
        make_list_on().0
    }

    /// A list and its allocator.
    fn make_list_on() -> (This, This) {
        let null = std::ptr::null();
        let mut allocator = null;
        assert_eq!(create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator), S_OK);
        let mut list = null;
        assert_eq!(create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list), S_OK);
        (list, allocator)
    }

    /// Upload memory is the allocator's: a recording holds it past a reset
    /// of its list and of its allocator, and a recording after the
    /// allocator's reset gets fresh memory (2.8c).
    #[test]
    fn uploads_live_with_the_allocator_and_its_recordings() {
        let (list, allocator) = make_list_on();
        let close = slot::<extern "system" fn(This) -> HRESULT>(list, 0x48);
        let reset = slot::<extern "system" fn(This, This, This) -> HRESULT>(list, 0x50);
        close(list);
        let first = submitted(list).expect("closed");
        assert_eq!(reset(list, allocator, std::ptr::null()), S_OK);
        close(list);
        let second = submitted(list).expect("closed");
        assert!(Arc::ptr_eq(&first.uploads, &second.uploads), "same allocator, no allocator reset: same memory");
        assert_eq!(allocator_reset(allocator), S_OK);
        assert_eq!(reset(list, allocator, std::ptr::null()), S_OK);
        close(list);
        let third = submitted(list).expect("closed");
        assert!(!Arc::ptr_eq(&second.uploads, &third.uploads), "after the allocator's reset: fresh memory");
        assert_eq!(Arc::strong_count(&first.uploads), 2, "held by the two recordings only, no longer by the allocator");
    }

    /// The title's inline commands see a put limit of 0 and call the table.
    #[test]
    fn every_inline_command_falls_back_to_the_table() {
        let list = make_list();
        // SAFETY: the list is larger than 0x40 bytes.
        let limits: [u64; 5] = unsafe { list.cast::<u8>().add(0x18).cast::<[u64; 5]>().read() };
        assert_eq!(limits, [0; 5]);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(list, 0x40)(list), 0);
    }

    /// A closed list keeps its recording for every submission until reset.
    #[test]
    fn a_submitted_list_runs_its_recording_until_reset() {
        let (list, allocator) = make_list_on();
        assert!(submitted(list).is_none(), "open");
        // Another test may switch layouts meanwhile: the list's table decides.
        // SAFETY: one of our lists; its first field is the table.
        let newer = unsafe { *list.cast::<*const *const ()>() } == NEWER_LIST.0.as_ptr();
        let at = if newer { newer_list_slot(69) } else { 69 };
        let write = slot::<extern "system" fn(This, u64, u32, u32, u32)>(list, at * 8);
        let mut at = 0u32;
        write(list, (&raw mut at) as u64, 5, 0, 0);
        slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list);
        let first = submitted(list).expect("closed");
        let again = submitted(list).expect("still there");
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(first.calls, 2);
        let reset = slot::<extern "system" fn(This, This, This) -> HRESULT>(list, 0x50);
        assert_eq!(reset(list, allocator, std::ptr::null()), S_OK);
        assert!(submitted(list).is_none());
    }
}
