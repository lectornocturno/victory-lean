//! Textures (session 2.5, with [`crate::resource`]): host-texture making and
//! the room policy, the state model, uploads by dirty page, depth and colour
//! twins.
//!
//! Design (`docs/PHASE2-PLAN.md` section 2, "Textures"; risk 3 of section 5):
//! - **One host texture per (title address, description)** ([`desc::key_words`]),
//!   whoever asks for it: a resource object, or a view placed in memory (2.6,
//!   [`at`]). Two asks with the same key share it, as two views of one texture
//!   on the console share its memory.
//! - **When it is made.** A texture the card writes (render target, depth,
//!   unordered access) when the title creates it ([`for_card_written`]): its
//!   contents exist only on the card. A texture the title fills when something
//!   first asks for its host copy ([`at`], [`of_resource`]): the title creates
//!   thousands it never shows in a frame (the old core counted 3,871 textures,
//!   9.2 GB on the host, before the world's first frame, of which a frame
//!   names some hundreds). Asking is a view's making (2.6) or a list's
//!   translation (2.8), never the submit thread.
//! - **Uploads by dirty page, not by draws.** A filled texture's title memory
//!   is *tracked* by the memory spine (`memory::track`: write watching and view
//!   guards, without mirroring it), and its tracked tiles are dirty at once, so
//!   the next harvest uploads it whole. From then on [`UploadTrigger`] (a
//!   harvest subscriber, on the harvest worker) re-detiles only the
//!   subresources whose bytes lie in dirty tiles ([`desc::dirty_spans`]) and
//!   records their copies into the harvest's card work, which the line sends
//!   before the batch (the harvest is the last gate). See [`upload`].
//! - **State** follows the title's own barriers plus the line's stitch at
//!   submission ([`state`]: pure; the line and translation use it from 2.8).
//!   Outside lists a host texture rests in [`HostTexture::state`]: a filled
//!   texture in shader-resource state after its first upload, a written one in
//!   the state the title created it in.
//! - **Budget and room.** Host texture bytes (those the card writes too) are
//!   counted (budget line `texture_card_mb`) against a budget ([`budget`],
//!   `VICTORY_TEXTURE_BUDGET_MB`) and a room ([`room`], the hard ceiling).
//!   Descriptor slots hold no host texture, only its serial and a weak
//!   reference, so a filled texture nothing else holds (no resource object,
//!   list or present: only this registry) can go: idle ones go after
//!   [`idle`], and over the budget the least recently asked for go first
//!   ([`policy`], pure). **T3: slots are never written null for room.** A
//!   texture no slot shows goes whole; one a slot shows goes to a **small
//!   copy** of its smallest levels (`policy::let_go`, `desc::small_level`),
//!   entered under its key, and its slots move to it in the harvest that
//!   uploads it ([`settle`]); one that can have no small copy is kept. A
//!   small copy grows again when the title asks for its larger levels (a
//!   view made of it, a list naming it), under the room's rules, never at the
//!   core's own remakes. Old copies are held until the batches sent meanwhile
//!   have landed. Textures the card writes are never evicted by the policy.
//!   Past the room a filled texture is refused (its views stay empty until
//!   `descriptor::retexture`); a written one is made all the same (counted,
//!   said).
//! - **Twins.** A depth texture the title also writes as unordered access
//!   gets colour twins at its making ([`Twin`], [`desc::twin_plan`]); keeping
//!   the two sides alike happens in lists (2.8).
//!
//! What it hands out: [`HostTexture`] (by `Arc`: holders keep it alive),
//! [`at`], [`of_resource`], [`by_serial`], [`presentable`] (the present path),
//! and the bench's texture access.

pub(crate) mod desc;
pub(crate) mod policy;
pub mod state;
#[cfg(windows)]
pub mod upload;

/// One subresource of a resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Subresource {
    pub resource: crate::resource::ResourceRef,
    pub index: u32,
}

/// A subresource's state as the title's barriers left it (the host's
/// resource state bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureState(pub u32);

/// The upload trigger: subscribed to the harvest at device creation
/// ([`subscribe`]). See [`upload`].
pub(crate) struct UploadTrigger;

/// Subscribes the upload trigger to the harvest (once; device creation, or
/// a harness that has no title device).
pub fn subscribe() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| crate::memory::subscribe(&UploadTrigger));
}

#[cfg(not(windows))]
impl crate::memory::DirtySubscriber for UploadTrigger {
    fn dirty(&self, epoch: crate::memory::HarvestEpoch, runs: &[crate::memory::PageRun], into: &mut crate::memory::CardWork) {
        let _ = (epoch, runs, into);
    }
}

/// Who asks for a texture's host copy (C8: who first asks for each written
/// texture is counted, [`WRITTEN_BY`]). Only a counter's index today.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    /// A shader view of a resource object.
    ShaderView = 0,
    /// An unordered view of a resource object.
    UnorderedView = 1,
    /// A shader view placed in memory.
    PlacedShader = 2,
    /// An unordered view placed in memory.
    PlacedUnordered = 3,
    /// A list's barrier naming it.
    ListBarrier = 4,
    /// A list binding it as a target or depth.
    ListTargets = 5,
    /// A list clearing it.
    ListClear = 6,
    /// A list copying to or from it.
    ListCopy = 7,
    /// A list resolving to or from it.
    ListResolve = 8,
    /// A present.
    Present = 9,
    /// The bench, the harness, anything else.
    Other = 10,
}

impl Ask {
    pub const COUNT: usize = 11;
    pub const NAMES: [&'static str; Self::COUNT] =
        ["sv", "uv", "placed_sv", "placed_uv", "barrier", "targets", "clear", "copy", "resolve", "present", "other"];

    /// Whether it may make a written texture's host copy (C8, part b): a
    /// list naming it, a present, an unordered view (the title's own
    /// writes), the bench. Not a shader view: its slot waits as null until
    /// the texture is named ([`Looked::Unnamed`]), as the old core's slots
    /// waited (`victory-gpu` `descriptor.rs` `wait_for`, `make_waiting`).
    /// Never a draw reading a table.
    pub fn makes_written(self) -> bool {
        !matches!(self, Ask::ShaderView | Ask::PlacedShader)
    }
}

/// What looking for a texture's host copy found.
#[cfg(windows)]
pub enum Looked {
    /// There (made now if the asker may make it).
    Ready(std::sync::Arc<HostTexture>),
    /// A written texture nothing has named yet, asked by a shader view: not
    /// made; the slot waits on this id ([`wait_id`]) and is made at the sync
    /// after the texture is (`descriptor::textures_ready`).
    Unnamed(u64),
    /// No host copy (refused, past the room, unknown resource, a buffer).
    No,
}

#[cfg(windows)]
impl Looked {
    pub fn ready(self) -> Option<std::sync::Arc<HostTexture>> {
        match self {
            Looked::Ready(t) => Some(t),
            _ => None,
        }
    }
}

/// The id slots of a not yet named written texture wait on: its key hashed,
/// with the top bit set (upload waits use serials, below 2^32). Two keys
/// that hash alike only make a slot look again early.
pub(crate) fn wait_id(address: u64, words: &[u32; 14]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (address, words).hash(&mut h);
    h.finish() | 1 << 63
}

/// C8 counts since the start: filled copies made smaller for room (and the
/// bytes that saved), made larger again for a view of larger levels,
/// refused at the top or as not reducible, copies of a smaller copy left
/// out of lists, and slots that waited for a written texture to be named.
pub static REDUCED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static REDUCED_SAVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static FROM_FIRST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static GROWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static REFUSED_TOP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static REFUSED_SHAPE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static SMALLER_LEFT_OUT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// T3 counts since the start: filled textures let go to a small copy, let
/// go whole (no slot showed them), small copies grown again by an ask, small
/// copies the host would not make (their texture let go to null instead),
/// slot makes that showed the copy a not yet uploaded one replaced (a
/// stand-in; counted per make, not per slot), and slots booked on a copy
/// already moved off (must stay 0).
pub static SMALL_LET_GO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static WHOLE_LET_GO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static SMALL_GROWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static SMALL_FAILED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static STAND_INS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static MOVED_LATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A small copy's card bytes the policy aims for (T3): the largest tail of
/// levels that fits one committed allocation's least size.
pub const SMALL_BYTES: u64 = 64 << 10;

std::thread_local! {
    /// Set while this thread makes slots the core makes again on its own
    /// (a slot moved to a small copy, one whose texture was uploaded or
    /// grew, ...): asks made then never grow a copy ([`policy::grows`]).
    static FORCED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While the guard lives, this thread's asks are the core's own remakes
/// (`forced`), which never grow a copy (T3). (Public for the harness.)
pub fn forced(forced: bool) -> impl Drop {
    struct Was(bool);
    impl Drop for Was {
        fn drop(&mut self) {
            FORCED.with(|f| f.set(self.0));
        }
    }
    Was(FORCED.with(|f| f.replace(forced)))
}

fn is_forced() -> bool {
    FORCED.with(std::cell::Cell::get)
}

/// Written textures by who asked first (made), and their bytes, since the
/// start (C8's measurement; the `texture` 10 s line).
pub static WRITTEN_BY: [std::sync::atomic::AtomicU64; Ask::COUNT] = [const { std::sync::atomic::AtomicU64::new(0) }; Ask::COUNT];
pub static WRITTEN_BY_BYTES: [std::sync::atomic::AtomicU64; Ask::COUNT] = [const { std::sync::atomic::AtomicU64::new(0) }; Ask::COUNT];

/// How long a written texture nothing holds (its resource is gone) may stay
/// unasked before it is let go.
pub const IDLE: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(windows)]
pub use host::*;

/// Whether the host refuses render target or typed unordered access for a
/// format (pipelines take the same stand-ins as textures).
#[cfg(windows)]
pub(crate) use host::refused as host_refuses;
#[cfg(windows)]
mod host {
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
    use std::sync::{Arc, Mutex, OnceLock, Weak};

    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};

    use super::desc::{self, Span, state};
    use crate::budget::{self, Counter};
    use crate::resource::sizes::{self, ResourceDesc};
    use crate::resource::{HostResource, ResourceRef};

    /// A texture's key: title address and description words.
    pub(crate) type Key = (u64, [u32; 14]);

    /// A title texture's host copy.
    pub struct HostTexture {
        pub texture: ID3D12Resource,
        /// Tells host copies apart (one key can have several over a run).
        pub serial: u32,
        /// Title address of its memory.
        pub address: u64,
        pub(crate) title: ResourceDesc,
        pub(crate) host: ResourceDesc,
        /// The title fills it ([`desc::fills`]): uploaded from title memory.
        pub filled: bool,
        /// Card bytes the host gives it (its twins included).
        pub bytes: u64,
        /// The host state it rests in outside lists (uploads, presents and the
        /// bench move it and put it back; 2.8's host lists move it from here at
        /// first use and back here at their end: `list::translate::rest`).
        pub state: AtomicU32,
        pub twin: Option<Twin>,
        pub(crate) key: Key,
        /// Milliseconds since the start when last asked for.
        used: AtomicU64,
        /// Its first upload is recorded (a filled texture).
        pub(crate) uploaded: AtomicBool,
        /// A written texture something that may make it has asked for
        /// ([`super::Ask::makes_written`]): its waiting slots were told.
        named: AtomicBool,
        /// Who asked for it, a bit per [`super::Ask`] (counted only).
        asks: AtomicU32,
        /// The console state the title created it in (C10, counted only: for
        /// the PM's choice on textures held by unordered-view slots alone).
        title_state: u32,
        /// The title level its host copy's level 0 is (C8: a filled texture
        /// made from the first level its views show, or smaller for room;
        /// 0 otherwise). Views and uploads shift by it.
        pub base: u32,
        /// A first upload was recorded (never reset): a view of a filled
        /// texture is made only after it, so a batch never samples a texture
        /// still in its copy state.
        pub(crate) ever_uploaded: AtomicBool,
        /// The first level asked for (views show it and the smaller ones; the
        /// memory of the larger ones may be another texture's).
        pub(crate) first: AtomicU32,
        /// The title range tracked for it and the spine's token, if any.
        tracked: Mutex<Option<((u64, u64), crate::memory::Tracked)>>,
        /// Filled: its console layout (plane 0), subresource spans, and host
        /// copy footprints (plane 0, by subresource index).
        pub(crate) layout: Option<victory_formats::texture::Layout>,
        pub(crate) spans: Vec<Span>,
        pub(crate) footprints: Vec<(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32)>,
        /// Slots that show it (T3: kept by the host heaps' books, `keep`). A
        /// texture shown by none can be let go whole: nothing goes null.
        pub(crate) shown: AtomicU32,
        /// A small copy a texture was let go to (T3): never let go to
        /// another; let go whole once no slot shows it.
        pub(crate) small: bool,
        /// Filled, not small: the level its small copy would begin at and
        /// that copy's card bytes, when it can have one (T3, at its making).
        small_plan: Option<(u32, u64)>,
        /// Replaced under its key and its slots moved off it (T3): a slot
        /// booked on it after that is counted ([`MOVED_LATE`]) and made again.
        pub(crate) moved: AtomicBool,
        /// Entered in place of a copy whose slots have not moved onto it yet
        /// (T3: a small copy, or a larger one): not let go, whatever its
        /// count of slots, until the harvest after they moved ([`settle`];
        /// review of T3: else it could go whole before its slots reach it).
        pub(crate) pinned: AtomicBool,
    }

    // SAFETY: D3D12 resources are free-threaded; the rest is plain data.
    unsafe impl Send for HostTexture {}
    unsafe impl Sync for HostTexture {}

    /// The colour twins of a depth texture shaders also write: the colour
    /// texture shaders write instead, and for a depth format with a stencil
    /// plane, the twin of its depth plane (`colour` then stands for the
    /// stencil plane). shortcut: made, not yet kept alike with the depth
    /// texture (lists, 2.8).
    pub struct Twin {
        pub colour: ID3D12Resource,
        pub plane: Option<ID3D12Resource>,
    }

    impl HostTexture {
        /// Notes a use now (it is not idle).
        pub fn touch(&self) {
            self.used.store(now_ms(), Relaxed);
        }

        /// A use now, written only when the last one was 100 ms ago or more
        /// (what slots do for each view the title makes again: no cache line
        /// bounced between threads for nothing).
        pub fn touch_coarse(&self) {
            let t = now_ms();
            if t.saturating_sub(self.used.load(Relaxed)) >= 100 {
                self.used.store(t, Relaxed);
            }
        }

        /// Its first upload cannot happen (memory the spine does not know,
        /// nothing that fits the ring, nothing that detiles): its views show
        /// it as it is rather than wait for ever. Counted ([`GAVE_UP`]).
        /// Lifts the first-upload gate for good; whether this call lifted it.
        pub(crate) fn give_up(&self) -> bool {
            let first = !self.ever_uploaded.swap(true, Relaxed);
            if first {
                GAVE_UP.fetch_add(1, Relaxed);
            }
            first
        }

        /// Whether a view of it may be made now: its first upload is
        /// recorded or given up, or it has no layout to upload by (`resolve`
        /// waits for neither).
        pub(crate) fn showable(&self) -> bool {
            self.ever_uploaded.load(Relaxed) || self.layout.is_none()
        }

        /// Whether it is a small copy a texture was let go to (T3).
        pub fn is_small(&self) -> bool {
            self.small
        }

        /// The harness: one slot more (`true`) or less shows it, as a host
        /// heap's book counts (the harness has no host heaps).
        pub fn proof_shown(&self, up: bool) {
            if up {
                self.shown.fetch_add(1, Relaxed);
            } else {
                let _ = self.shown.fetch_update(Relaxed, Relaxed, |n| n.checked_sub(1));
            }
        }

        /// Whether its first upload is recorded (a filled texture).
        pub fn uploaded(&self) -> bool {
            self.uploaded.load(Relaxed)
        }

        /// The title description.
        pub(crate) fn title_desc(&self) -> &ResourceDesc {
            &self.title
        }

        /// Subresources of plane 0 (mips × array slices, or mips for 3D).
        pub fn subresources(&self) -> u32 {
            let mips = self.mips();
            let slices = if self.host.dimension == 4 { 1 } else { u32::from(self.host.depth_or_array_size).max(1) };
            mips * slices
        }

        /// Tracks the title memory a filled texture shows from its first
        /// shown level on (untracking what it tracked before): its tiles are
        /// dirty at the next harvest, so the subresources there are uploaded.
        /// The level is read under the lock, so two callers that lowered it at
        /// once leave the larger range tracked.
        fn track_shown(&self) {
            let Some(layout) = self.layout.as_ref() else { return };
            let mut t = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
            let first = self.first.load(Relaxed).max(self.base).min(layout.desc.mips.saturating_sub(1));
            let want = (self.address, layout.bytes_from(first));
            if t.as_ref().is_some_and(|(r, _)| *r == want) {
                return;
            }
            if let Some((_, token)) = t.take() {
                crate::memory::untrack(token);
            }
            match crate::memory::track(want.0, want.1) {
                Some(token) => *t = Some((want, token)),
                None => {
                    once_warn("a filled texture's memory is not title memory the spine knows: it is not uploaded");
                    // Slots that waited for its first upload are made now
                    // (they would wait for an upload that never comes).
                    if self.give_up() {
                        crate::descriptor::textures_ready(&[u64::from(self.serial)]);
                    }
                }
            }
        }

        /// Mip levels of its host copy (the full chain resolved).
        pub(crate) fn mips(&self) -> u32 {
            // SAFETY: a live texture.
            u32::from(unsafe { self.texture.GetDesc() }.MipLevels).max(1)
        }
    }

    impl Drop for HostTexture {
        fn drop(&mut self) {
            if let Some((_, token)) = self.tracked.lock().unwrap_or_else(|e| e.into_inner()).take() {
                crate::memory::untrack(token);
            }
            // Only a registered one was counted (one that lost a race to
            // make the same key has serial 0).
            if self.serial != 0 {
                budget::sub(Counter::TextureCardBytes, self.bytes);
                (if self.filled { &FILLED_BYTES } else { &WRITTEN_BYTES }).fetch_sub(self.bytes, Relaxed);
                LIVE.fetch_sub(1, Relaxed);
            }
        }
    }

    /// Host textures alive.
    static LIVE: AtomicU64 = AtomicU64::new(0);
    /// Card bytes of filled and of written host textures alive.
    static FILLED_BYTES: AtomicU64 = AtomicU64::new(0);
    static WRITTEN_BYTES: AtomicU64 = AtomicU64::new(0);
    /// Filled textures refused for want of room; let go as idle.
    pub static REFUSED: AtomicU64 = AtomicU64::new(0);
    /// Textures let go (evicted by the policy, or written ones whose
    /// resource is gone).
    pub static LET_GO: AtomicU64 = AtomicU64::new(0);
    /// Filled textures made, and made again after being let go.
    pub static MADE: AtomicU64 = AtomicU64::new(0);
    pub static REMADE: AtomicU64 = AtomicU64::new(0);
    /// Filled textures whose first upload could not happen: their views are
    /// made without waiting for it.
    pub static GAVE_UP: AtomicU64 = AtomicU64::new(0);

    fn once_warn(what: &'static str) {
        static SAID: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
        let mut s = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if !s.contains(&what) {
            s.push(what);
            tracing::warn!("{what}");
        }
    }

    fn now_ms() -> u64 {
        static START: OnceLock<std::time::Instant> = OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
    }

    #[derive(Default)]
    struct Registry {
        by_key: HashMap<Key, Arc<HostTexture>>,
        by_serial: HashMap<u32, Weak<HostTexture>>,
        /// Filled textures by (address, serial), and the longest one's bytes.
        filled: BTreeMap<(u64, u32), Weak<HostTexture>>,
        longest: u64,
        /// Keys the host refused to make (not tried again).
        refused: HashSet<Key>,
        serial: u32,
        swept: u64,
        /// Keys of filled textures let go (a make of one is a remake).
        evicted: HashSet<Key>,
    }

    static REGISTRY: Mutex<Option<Registry>> = Mutex::new(None);

    fn registry<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
        let mut r = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        f(r.get_or_insert_with(Registry::default))
    }

    /// The device textures are made on: the card side's if it is made (the
    /// harness), else the line's host device (the game; from 2.8 both are one).
    pub(crate) fn device() -> ID3D12Device {
        match crate::memory::card::card() {
            Some(c) => c.device().clone(),
            None => crate::host::host().device.clone(),
        }
    }

    /// Whether the host refuses render target or typed unordered access for
    /// `format` (asked once per format).
    pub(crate) fn refused(format: u32) -> bool {
        static ASKED: Mutex<Option<HashMap<u32, bool>>> = Mutex::new(None);
        let mut a = ASKED.lock().unwrap_or_else(|e| e.into_inner());
        *a.get_or_insert_with(HashMap::new).entry(format).or_insert_with(|| {
            let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT { Format: DXGI_FORMAT(format as i32), ..Default::default() };
            // SAFETY: a plain query into our own structure.
            let asked = unsafe {
                device().CheckFeatureSupport(D3D12_FEATURE_FORMAT_SUPPORT, (&raw mut support).cast(), size_of_val(&support) as u32)
            };
            let both = D3D12_FORMAT_SUPPORT1_RENDER_TARGET.0 | D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW.0;
            let no = asked.is_err() || support.Support1.0 & both != both;
            if no {
                tracing::info!(format, "the host does not render to this format: a stand-in is used");
            }
            no
        })
    }

    /// A fixed texture room or budget in MiB from the environment, if set
    /// (`VICTORY_TEXTURE_ROOM_MB`, `VICTORY_TEXTURE_BUDGET_MB`: for runs that
    /// must hold them still; by default both follow the system's budget).
    fn fixed(var: &'static str, cell: &'static OnceLock<Option<u64>>) -> Option<u64> {
        *cell.get_or_init(|| std::env::var(var).ok().and_then(|v| v.parse::<u64>().ok()).map(|mb| mb << 20))
    }
    static ROOM_FIXED: OnceLock<Option<u64>> = OnceLock::new();
    static BUDGET_FIXED: OnceLock<Option<u64>> = OnceLock::new();

    /// The card as the old core's rules count it (C8, [`super::policy::Card`]),
    /// when the system answers and no fixed room or budget is set (then the
    /// fixed lines of C2 rule, [`room`], [`budget`]). Our card memory that
    /// is not host textures is taken at the system's last answer; the
    /// textures as they are now.
    fn card_now() -> Option<super::policy::Card> {
        if fixed("VICTORY_TEXTURE_ROOM_MB", &ROOM_FIXED).is_some() || fixed("VICTORY_TEXTURE_BUDGET_MB", &BUDGET_FIXED).is_some() {
            return None;
        }
        let s = crate::cardmem::sample()?;
        Some(super::policy::Card {
            budget: s.budget,
            others: s.used.saturating_sub(s.textures),
            written: WRITTEN_BYTES.load(Relaxed),
            // (Less the copies already replaced and going: T3.)
            filled: FILLED_BYTES.load(Relaxed).saturating_sub(SWAPS_BYTES.load(Relaxed)),
        })
    }

    /// (texture budget, room) from the system's budget for the process
    /// (`cardmem::texture_lines`: what our other card memory leaves, up to
    /// 90 % and 95 % of it), or the fixed 5,000 MB / 7 GiB of before C2 when
    /// the system does not answer (said once, at its first failure).
    ///
    /// shortcut: textures take what the rest of our card memory leaves; the
    /// mirror and the compare never give way to them (no priority order
    /// shared between textures and the mirror), and written textures are
    /// never evicted (ledger: `room`; the design gate, card memory in the
    /// city).
    fn lines() -> (u64, u64) {
        match crate::cardmem::sample() {
            Some(s) => crate::cardmem::texture_lines(s.budget, s.used, budget::total(Counter::TextureCardBytes)),
            None => (5000 << 20, 7 << 30),
        }
    }

    /// Card bytes host textures may take before a filled one is refused:
    /// what our other card memory leaves of 95 % of the system's budget for
    /// the process (C2: before it a fixed 7 GiB, which with the core's other
    /// card memory was past the card at the house, digest 35), or
    /// `VICTORY_TEXTURE_ROOM_MB`. A written texture is made past it all the
    /// same.
    pub fn room() -> u64 {
        fixed("VICTORY_TEXTURE_ROOM_MB", &ROOM_FIXED).unwrap_or_else(|| lines().1)
    }

    /// Card bytes host textures should stay under, written ones included:
    /// what our other card memory leaves of 90 % of the system's budget for
    /// the process (C2: before it a fixed 5,000 MB, under the house's
    /// working set with views on, so textures were evicted and made again
    /// all run, digest 35), or `VICTORY_TEXTURE_BUDGET_MB` (0: no budget,
    /// only the idle time lets go). Filled textures go, least recently used
    /// first, to keep under it (`policy`).
    pub fn budget() -> u64 {
        fixed("VICTORY_TEXTURE_BUDGET_MB", &BUDGET_FIXED).unwrap_or_else(|| lines().0)
    }

    /// How long a filled texture may go unasked for before it is let go, in
    /// milliseconds, with room on the card (`VICTORY_TEXTURE_IDLE_S`, default
    /// 600 as the old core's `KEPT_MS` (C8; 120 before); near the budget the
    /// policy shortens it, as the old core did).
    /// A slot's view is asked again whenever the title re-creates it; a view
    /// the title never creates again is not asked again, so this is long.
    /// taken overnight, for the PM to confirm.
    pub fn idle_ms() -> u64 {
        static IDLE: OnceLock<u64> = OnceLock::new();
        *IDLE.get_or_init(|| std::env::var("VICTORY_TEXTURE_IDLE_S").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(600) * 1000)
    }

    fn d3d(d: &ResourceDesc) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION(d.dimension as i32),
            Alignment: 0,
            Width: d.width,
            Height: d.height,
            DepthOrArraySize: d.depth_or_array_size,
            MipLevels: d.mip_levels,
            Format: DXGI_FORMAT(d.format as i32),
            SampleDesc: DXGI_SAMPLE_DESC { Count: d.sample_count.max(1), Quality: d.sample_quality },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAGS(d.flags as i32),
        }
    }

    fn committed(device: &ID3D12Device, d: &ResourceDesc, state: u32, clear: Option<[u32; 5]>) -> Option<(ID3D12Resource, u64)> {
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let desc = d3d(d);
        let mut texture: Option<ID3D12Resource> = None;
        // A clear value: format, then colour or depth and stencil (5 words),
        // as D3D12_CLEAR_VALUE.
        let clear_ptr = clear.as_ref().map(|c| std::ptr::from_ref(c).cast::<D3D12_CLEAR_VALUE>());
        // C6: a texture of a castable pair's write format is made castable
        // to the read format (`crate::cast`), when the driver takes it.
        if let Some(t) = crate::cast::create(device, &heap, &desc, D3D12_RESOURCE_STATES(state as i32), clear_ptr) {
            // SAFETY: a plain query.
            let bytes = unsafe { device.GetResourceAllocationInfo(0, &[desc]) }.SizeInBytes;
            return Some((t, bytes));
        }
        // SAFETY: valid descriptions; the out pointer is ours.
        let made = unsafe {
            device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATES(state as i32), clear_ptr, &mut texture)
        };
        if let Err(e) = made {
            // Said for the first few (a format the host lacks repeats for
            // every texture of it).
            static SAID: AtomicU64 = AtomicU64::new(0);
            if SAID.fetch_add(1, Relaxed) < 16 {
                tracing::warn!(error = %e, desc = ?d, "no host texture");
            }
            return None;
        }
        // SAFETY: a plain query.
        let bytes = unsafe { device.GetResourceAllocationInfo(0, &[desc]) }.SizeInBytes;
        texture.map(|t| (t, bytes))
    }

    /// Makes the host copy for `key` (title address, description words), or
    /// gives the one there is. `state`/`clear`: the title's at creation.
    /// `create` false: only the one there is (C8: a shader view of a written
    /// texture a placed view made, which may have gone since it looked).
    #[allow(clippy::too_many_arguments)]
    fn make(address: u64, title: &ResourceDesc, title_state: u32, clear: Option<[u32; 5]>, ask: super::Ask, first: u32, create: bool) -> Option<Arc<HostTexture>> {
        let key: Key = (address, desc::key_words(title));
        let filled = desc::fills(title);
        let mut replacing: Option<(Arc<HostTexture>, u32)> = None;
        if let Some(t) = registry(|r| if r.refused.contains(&key) { Some(None) } else { r.by_key.get(&key).map(|t| Some(t.clone())) }) {
            let t = t?;
            t.touch();
            // A view of larger levels than a filled copy has: made again
            // from the level it shows, when the room lets it be (else it
            // shows what the copy has). T3: only at the title's asks, never
            // at the core's own remakes (`forced`): a small copy would be
            // made large again at the remake that moves its slots onto it.
            if !super::policy::grows(filled, first, t.base, super::is_forced()) {
                return Some(t);
            }
            match filled_base(title, first, true) {
                Some(b) if b < t.base => replacing = Some((t, b)),
                _ => return Some(t),
            }
        } else if !create {
            return None;
        }
        let full_desc = desc::host_desc(title, refused)?;
        let device = device();
        let alloc = |d: &ResourceDesc| {
            let d = d3d(d);
            // SAFETY: a plain query.
            unsafe { device.GetResourceAllocationInfo(0, &[d]) }.SizeInBytes
        };
        // Room (C8: the old core's rules, `policy::admit`, when the system
        // answers): a filled texture is made from the first level its views
        // show, smaller as the room fills, refused only at the top; a
        // written one is made all the same.
        let base = if let Some((_, b)) = &replacing {
            // (Admitted above: not asked again, so a second answer cannot
            // undo it; review of C8.)
            *b
        } else if !filled {
            if card_now().is_none() && budget::total(Counter::TextureCardBytes) + alloc(&full_desc) > room() {
                sweep(true);
                once_warn("texture room used up: textures the card writes are made all the same");
            }
            0
        } else if card_now().is_some() {
            match filled_base(title, first, false) {
                Some(b) => b,
                None => {
                    refuse();
                    return None;
                }
            }
        } else {
            // The fixed lines (C2): past the room a filled texture is refused.
            let wanted = alloc(&desc::from_level(&full_desc, desc::base_level(title, first)));
            if budget::total(Counter::TextureCardBytes) + wanted > room() {
                sweep(true);
                if budget::total(Counter::TextureCardBytes) + wanted > room() {
                    refuse();
                    return None;
                }
            }
            desc::base_level(title, first)
        };
        let host_desc = desc::from_level(&full_desc, base);
        if filled {
            if base > desc::base_level(title, first) {
                super::REDUCED.fetch_add(1, Relaxed);
                super::REDUCED_SAVED.fetch_add(alloc(&desc::from_level(&full_desc, desc::base_level(title, first))).saturating_sub(alloc(&host_desc)), Relaxed);
            } else if base > 0 {
                super::FROM_FIRST.fetch_add(1, Relaxed);
            }
        }
        let initial = if filled { state::COPY_DEST } else { desc::initial_state(host_desc.flags, title_state) };
        let clear = clear.filter(|_| host_desc.flags & (desc::RENDER_TARGET | desc::DEPTH) != 0).map(|c| desc::host_clear(c, title, &host_desc));
        let Some((texture, mut bytes)) = committed(&device, &host_desc, initial, clear) else {
            // A larger copy the host would not make: the one there is stays
            // (its key is not refused).
            if let Some((old, _)) = replacing {
                return Some(old);
            }
            registry(|r| r.refused.insert(key));
            return None;
        };
        let twin = match desc::twin_plan(title) {
            Ok(Some(plan)) => {
                let colour = committed(&device, &desc::twin_desc(title, plan.colour), state::UNORDERED_ACCESS, None);
                let plane = plan.plane.and_then(|f| committed(&device, &desc::twin_desc(title, f), state::UNORDERED_ACCESS, None));
                colour.map(|(colour, b)| {
                    bytes += b + plane.as_ref().map_or(0, |p| p.1);
                    Twin { colour, plane: plane.map(|p| p.0) }
                })
            }
            Ok(None) => None,
            Err(()) => {
                once_warn("a depth texture with unordered access has no twin (multisampled, or another family)");
                None
            }
        };
        let (layout, spans, footprints) = if filled { filled_parts(&device, title, &host_desc, base) } else { (None, Vec::new(), Vec::new()) };
        // T3: where its small copy would begin, and that copy's bytes, if it
        // can have one (asked once, here, not at every sweep).
        let small_plan = if filled && layout.is_some() {
            desc::small_level(title, |b| alloc(&desc::from_level(&full_desc, b)), super::SMALL_BYTES).map(|b| (b, alloc(&desc::from_level(&full_desc, b))))
        } else {
            None
        };
        let t = Arc::new(HostTexture {
            texture,
            serial: 0,
            address,
            title: *title,
            host: host_desc,
            filled,
            bytes,
            state: AtomicU32::new(initial),
            twin,
            key,
            used: AtomicU64::new(now_ms()),
            uploaded: AtomicBool::new(false),
            named: AtomicBool::new(false),
            asks: AtomicU32::new(0),
            title_state,
            base,
            ever_uploaded: AtomicBool::new(false),
            first: AtomicU32::new(u32::MAX),
            tracked: Mutex::new(None),
            layout,
            spans,
            footprints,
            shown: AtomicU32::new(0),
            small: false,
            small_plan,
            moved: AtomicBool::new(false),
            pinned: AtomicBool::new(replacing.is_some()),
        });
        // Under the lock: another thread may have made the same key meanwhile
        // (then this one goes, and that one is given).
        let mut replaced = None;
        let t = registry(|r| {
            if let Some(there) = r.by_key.get(&key) {
                // Made by another thread meanwhile, or replaced already: that
                // one is given. The one being replaced goes.
                let ours = replacing.as_ref().is_some_and(|(old, _)| Arc::ptr_eq(old, there));
                if !ours {
                    return there.clone();
                }
                let old = r.by_key.remove(&key).expect("there");
                r.by_serial.remove(&old.serial);
                r.filled.remove(&(old.address, old.serial));
                replaced = Some(old);
            }
            if t.filled {
                MADE.fetch_add(1, Relaxed);
                // (A small copy grown again is a texture let go and wanted
                // again, as a re-make after eviction is: T3.)
                if r.evicted.remove(&key) || replaced.as_ref().is_some_and(|o: &Arc<HostTexture>| o.small) {
                    REMADE.fetch_add(1, Relaxed);
                    budget::add(Counter::TextureRemakes, 1);
                }
            }
            if !t.filled {
                super::WRITTEN_BY[ask as usize].fetch_add(1, Relaxed);
                super::WRITTEN_BY_BYTES[ask as usize].fetch_add(t.bytes, Relaxed);
            }
            enter(r, t)
        });
        if let Some(old) = replaced {
            // Its slots keep showing it until the larger copy's first upload
            // is recorded, then are made again from that (T3: `settle`, in
            // the harvest that records it, so no batch sees them null); held
            // until then, and after until the batches sent have landed.
            super::GROWN.fetch_add(1, Relaxed);
            if old.small {
                super::SMALL_GROWN.fetch_add(1, Relaxed);
            }
            swap_out(old);
        }
        Some(t)
    }

    /// Enters host texture `t` in the registry under its key (a serial, the
    /// filled index, the counts). Under the registry's lock.
    fn enter(r: &mut Registry, t: Arc<HostTexture>) -> Arc<HostTexture> {
        r.serial = r.serial.wrapping_add(1).max(1);
        let mut t = t;
        Arc::get_mut(&mut t).expect("not shared yet").serial = r.serial;
        r.by_serial.insert(t.serial, Arc::downgrade(&t));
        if t.filled {
            r.filled.insert((t.address, t.serial), Arc::downgrade(&t));
            r.longest = r.longest.max(t.layout.as_ref().map_or(0, |l| l.size));
        }
        r.by_key.insert(t.key, t.clone());
        budget::add(Counter::TextureCardBytes, t.bytes);
        (if t.filled { &FILLED_BYTES } else { &WRITTEN_BYTES }).fetch_add(t.bytes, Relaxed);
        LIVE.fetch_add(1, Relaxed);
        t
    }

    /// The small copy of filled texture `b` (T3, its `small_plan`): its
    /// smallest levels, from the same title memory, made now and not
    /// entered. None if it has no plan or the host would not make it, or it
    /// could not be uploaded (it would show what the card left there).
    fn make_small(b: &HostTexture) -> Option<HostTexture> {
        let (base, _) = b.small_plan?;
        let full = desc::host_desc(&b.title, refused)?;
        let host = desc::from_level(&full, base);
        let device = device();
        let (texture, bytes) = committed(&device, &host, state::COPY_DEST, None)?;
        let (layout, spans, footprints) = filled_parts(&device, &b.title, &host, base);
        layout.as_ref()?;
        Some(HostTexture {
            texture,
            serial: 0,
            address: b.address,
            title: b.title,
            host,
            filled: true,
            bytes,
            state: AtomicU32::new(state::COPY_DEST),
            twin: None,
            key: b.key,
            used: AtomicU64::new(now_ms()),
            uploaded: AtomicBool::new(false),
            named: AtomicBool::new(false),
            asks: AtomicU32::new(b.asks.load(Relaxed)),
            title_state: b.title_state,
            base,
            ever_uploaded: AtomicBool::new(false),
            first: AtomicU32::new(b.first.load(Relaxed)),
            tracked: Mutex::new(None),
            layout,
            spans,
            footprints,
            shown: AtomicU32::new(0),
            small: true,
            small_plan: None,
            moved: AtomicBool::new(false),
            pinned: AtomicBool::new(true),
        })
    }

    fn refuse() {
        REFUSED.fetch_add(1, Relaxed);
        budget::add(Counter::TextureRefused, 1);
        once_warn("texture room used up: filled textures are refused (their views stay empty)");
    }

    /// The level a filled texture `title` is made from now for a view that
    /// starts at `first`, by the old core's room rules (`policy::admit`):
    /// the first level shown with room, else a smaller copy (its largest
    /// side under the cap), `None` when refused (at the top, or not
    /// reducible). `growing`: asked to make a larger copy of one there is
    /// (nothing is let go for it, and nothing is counted). With no answer
    /// from the system, the first level shown.
    fn filled_base(title: &ResourceDesc, first: u32, growing: bool) -> Option<u32> {
        use super::policy::{Admit, admit, cut_for};
        let asked = desc::base_level(title, first);
        let Some(mut card) = card_now() else { return Some(asked) };
        if !growing && admit(&card) != Admit::Whole {
            // Let idle ones go first.
            sweep(true);
            card = card_now()?;
        }
        let refused = |top: bool| {
            if !growing {
                (if top { &super::REFUSED_TOP } else { &super::REFUSED_SHAPE }).fetch_add(1, Relaxed);
            }
            None
        };
        match admit(&card) {
            Admit::Whole => Some(asked),
            Admit::Refuse => refused(true),
            Admit::Side(cap) => {
                if !desc::reducible(title) {
                    return refused(false);
                }
                let cut = cut_for(title.width.max(u64::from(title.height)), u32::from(title.mip_levels), cap);
                match desc::base_level(title, first.max(cut)) {
                    0 => refused(false),
                    lower => Some(lower.max(asked)),
                }
            }
        }
    }

    /// A filled texture's console layout (plane 0), spans and the host copy's
    /// footprints (with row counts), when the two agree on the levels.
    #[allow(clippy::type_complexity)]
    fn filled_parts(
        device: &ID3D12Device,
        title: &ResourceDesc,
        host: &ResourceDesc,
        base: u32,
    ) -> (Option<victory_formats::texture::Layout>, Vec<Span>, Vec<(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32)>) {
        let Some(t) = sizes::texture_layout(title) else {
            once_warn("a filled texture has no console layout here: it is not uploaded");
            return (None, Vec::new(), Vec::new());
        };
        // shortcut: plane 0 only (a filled texture with a stencil plane is not
        // expected: stencil formats are depth formats, which the card writes).
        let layout = t.planes[0].layout.clone();
        // shortcut: no addressing for the XOR swizzle modes here (render
        // targets use them); a filled texture in one is not uploaded.
        if !layout.addressable() {
            once_warn("a filled texture's console layout has no addressing here (XOR modes): it is not uploaded");
            return (None, Vec::new(), Vec::new());
        }
        // From `base` on, by host subresource (a copy made from a later
        // level is a 2D texture of one slice: its index is the level's less
        // `base`).
        let spans: Vec<Span> = desc::spans(title)
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.plane == 0 && s.mip >= base)
            .map(|s| Span { index: s.index - base, ..s })
            .collect();
        let n = spans.len();
        let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n];
        let mut rows = vec![0u32; n];
        let d = d3d(host);
        // SAFETY: room for `n` of each.
        unsafe { device.GetCopyableFootprints(&d, 0, n as u32, 0, Some(fps.as_mut_ptr()), Some(rows.as_mut_ptr()), None, None) };
        let mips = layout.desc.mips;
        // SAFETY: a description we made.
        let host_mips = u32::from(d.MipLevels);
        if host_mips != 0 && host_mips + base != mips {
            once_warn("a filled texture's host copy has other levels than its console layout: it is not uploaded");
            return (None, Vec::new(), Vec::new());
        }
        (Some(layout), spans, fps.into_iter().zip(rows).collect())
    }

    /// Diagnostics for bisecting a run (`VICTORY_S25_OFF`, comma-separated):
    /// `textures` makes no host texture at creation, `present` shows black.
    fn off(what: &str) -> bool {
        static OFF: OnceLock<String> = OnceLock::new();
        OFF.get_or_init(|| std::env::var("VICTORY_S25_OFF").unwrap_or_default()).split(',').any(|w| w == what)
    }

    /// The host copy of a texture the card writes, made at its first use
    /// ([`of_resource`]; C2, before it at the resource's creation).
    pub(crate) fn for_card_written(address: u64, title: &ResourceDesc, state: u32, clear: Option<[u32; 5]>, ask: super::Ask) -> Option<Arc<HostTexture>> {
        if off("textures") {
            return None;
        }
        make(address, title, state, clear, ask, 0, true)
    }

    /// Notes who asked for `t`; when a written texture is first asked for by
    /// one that may make it, the slots that waited for it are told (after
    /// it is there to be found: a slot that looks later finds it).
    fn note_asked(t: &HostTexture, ask: super::Ask) {
        let bit = 1u32 << ask as u32;
        if t.asks.load(Relaxed) & bit == 0 {
            t.asks.fetch_or(bit, Relaxed);
        }
        if !t.filled && ask.makes_written() && !t.named.load(Relaxed) && !t.named.swap(true, Relaxed) {
            crate::descriptor::textures_ready(&[super::wait_id(t.key.0, &t.key.1)]);
        }
    }

    /// Whether title resource `r` is a texture the card writes.
    pub(crate) fn is_written(r: ResourceRef) -> bool {
        crate::resource::of(r).is_some_and(|res| res.written.is_some())
    }

    /// The host copy of the texture at title `address` described by `desc`
    /// (56 bytes, as a view placed in memory gives it), shown from level
    /// `first` on: made now if there is none (a filled texture is then
    /// tracked and uploaded before the next batch). For views (2.6) and lists
    /// (2.8); never the submit thread.
    ///
    /// A view placed in a castable pair's read format over the memory of a
    /// written texture of the same shape shows that texture (C6, `crate::cast`:
    /// it waits, as a shader view of it would, until the texture is named).
    /// shortcut: a view placed in another format over a written texture's
    /// memory that is not such a pair still gets a host texture of its own,
    /// filled from title memory the card never wrote (the old core copied
    /// for those; not brought back).
    ///
    /// shortcut (C2): a view placed in memory over a written texture's
    /// memory, asked before its resource's first use, makes the texture
    /// here, in state 0 (common) and without the title's clear value; its
    /// resource then shares it (ledger: `at`, written first use).
    pub fn at(address: u64, desc_words: &[u32; 14], first: u32) -> Option<Arc<HostTexture>> {
        at_by(address, desc_words, first, super::Ask::Other).ready()
    }

    /// [`at`], asked by `ask`: a shader view does not make a written
    /// texture nothing has named ([`super::Looked::Unnamed`]).
    pub fn at_by(address: u64, desc_words: &[u32; 14], first: u32, ask: super::Ask) -> super::Looked {
        use super::Looked;
        let title = desc::from_words(desc_words);
        if title.dimension == sizes::BUFFER || address == 0 {
            return Looked::No;
        }
        // C6: a view in a castable pair's read format over a written texture
        // of the pair: that texture, by its own rules (a shader view).
        if let Some(source) = crate::cast::source_for(address, &title) {
            let looked = look(source.resource(), first, if ask == super::Ask::PlacedShader { super::Ask::ShaderView } else { ask });
            match &looked {
                Looked::Ready(t) if !crate::cast::castable(&t.texture) => {
                    crate::cast::COUNTS[3].fetch_add(1, Relaxed);
                    once_warn("castable views: a written texture of a pair was not made castable: the view keeps a texture of its own");
                }
                _ => {
                    crate::cast::COUNTS[2].fetch_add(1, Relaxed);
                    return looked;
                }
            }
        } else if crate::cast::PAIRS.iter().any(|p| p.1 == title.format) {
            crate::cast::COUNTS[3].fetch_add(1, Relaxed);
        }
        let written = !desc::fills(&title);
        if written {
            let words = desc::key_words(&title);
            let known = || registry(|r| r.by_key.contains_key(&(address, words)));
            if super::policy::written_ask(false, ask.makes_written() || known(), ask.makes_written()) == super::policy::WrittenAsk::Wait {
                return Looked::Unnamed(super::wait_id(address, &words));
            }
        }
        // (A shader view only takes a written texture there is: if it went
        // since it was looked for, the view waits.)
        let create = !written || ask.makes_written();
        let Some(t) = make(address, &title, 0, None, ask, first, create) else {
            return if create { Looked::No } else { Looked::Unnamed(super::wait_id(address, &desc::key_words(&title))) };
        };
        note_asked(&t, ask);
        if t.filled {
            let was = t.first.fetch_min(first, Relaxed);
            if first < was {
                t.track_shown();
                if was != u32::MAX {
                    // Larger levels now shown: what they hold goes up.
                    t.uploaded.store(false, Relaxed);
                }
            }
        }
        t.touch();
        Looked::Ready(t)
    }

    /// The host copy of resource `r`'s texture, shown from level `first` on:
    /// for a texture the card writes, the resource's own, made at its first
    /// ask here (C2: a view's making, a list's translation, a present: the
    /// callers that asked before; nothing is tracked per draw for it); else
    /// [`at`].
    pub fn of_resource(r: ResourceRef, first: u32) -> Option<Arc<HostTexture>> {
        look(r, first, super::Ask::Other).ready()
    }

    /// [`of_resource`], asked by `ask` (lists, presents).
    pub fn of_resource_by(r: ResourceRef, first: u32, ask: super::Ask) -> Option<Arc<HostTexture>> {
        look(r, first, ask).ready()
    }

    /// The host copy of resource `r`'s texture as `ask` finds it: a written
    /// texture is made at the first ask that may make it
    /// ([`super::Ask::makes_written`]: C8, the old core's first use; a list
    /// naming it, a present, an unordered view); a shader view of one not
    /// made yet waits ([`super::Looked::Unnamed`]), unless a view placed in
    /// its memory made it (then it is the resource's too).
    pub fn look(r: ResourceRef, first: u32, ask: super::Ask) -> super::Looked {
        use super::Looked;
        let Some(res) = crate::resource::of(r) else { return Looked::No };
        if let Some((state, clear)) = res.written {
            let (address, words) = (res.data() as u64, desc::key_words(&res.desc));
            let made = res.host.get().is_some();
            // (The registry is asked only when it decides.)
            let known = !made && !ask.makes_written() && registry(|r| r.by_key.contains_key(&(address, words)));
            if super::policy::written_ask(made, known, ask.makes_written()) == super::policy::WrittenAsk::Wait {
                return Looked::Unnamed(super::wait_id(address, &words));
            }
            if known {
                // Made by a view placed in its memory: the resource takes it,
                // if it is still there (a shader view never makes it).
                let Some(t) = make(address, &res.desc, state, clear, ask, 0, false) else {
                    return Looked::Unnamed(super::wait_id(address, &words));
                };
                let h = res.host.get_or_init(|| Some(t));
                let Some(h) = h.as_ref() else { return Looked::No };
                h.touch();
                note_asked(h, ask);
                return Looked::Ready(h.clone());
            }
            let h = res.host.get_or_init(|| {
                let made = for_card_written(res.data() as u64, &res.desc, state, clear, ask);
                if made.is_some() {
                    WRITTEN_FIRST_USE.fetch_add(1, Relaxed);
                }
                made
            });
            let Some(h) = h.as_ref() else { return Looked::No };
            h.touch();
            note_asked(h, ask);
            return Looked::Ready(h.clone());
        }
        if res.desc.dimension == sizes::BUFFER {
            return Looked::No;
        }
        at_by(res.data() as u64, &desc::key_words(&res.desc), first, ask)
    }

    /// Written textures made at their first use (C2), since the start.
    pub static WRITTEN_FIRST_USE: AtomicU64 = AtomicU64::new(0);

    /// The host copy under title `address` and description `desc_words` now,
    /// without asking for it (nothing is made, grown or touched): the harness.
    pub fn current(address: u64, desc_words: &[u32; 14]) -> Option<Arc<HostTexture>> {
        let key = (address, desc::key_words(&desc::from_words(desc_words)));
        registry(|r| r.by_key.get(&key).cloned())
    }

    /// The host texture with serial `h` while something holds it.
    pub fn by_serial(h: HostResource) -> Option<Arc<HostTexture>> {
        registry(|r| r.by_serial.get(&h.0).and_then(Weak::upgrade))
    }

    /// Filled textures alive whose tracked memory overlaps any of `runs`
    /// (title address, length).
    pub(crate) fn filled_in(runs: &[(u64, u64)]) -> Vec<Arc<HostTexture>> {
        registry(|r| {
            let mut out: Vec<Arc<HostTexture>> = Vec::new();
            for &(a, len) in runs {
                let from = a.saturating_sub(r.longest);
                for ((start, _), w) in r.filled.range((from, 0)..(a + len, 0)) {
                    let Some(t) = w.upgrade() else { continue };
                    let end = start + t.layout.as_ref().map_or(0, |l| l.size);
                    if *start < a + len && a < end && !out.iter().any(|o| Arc::ptr_eq(o, &t)) {
                        out.push(t);
                    }
                }
            }
            out
        })
    }

    /// Textures let go whose slots are not yet written null (the harvest
    /// worker does that: [`sweep`] may run inside a slot's lock). They are
    /// **held here**, and retired (held until landing) only after their
    /// slots are null: a batch sent before the nulls are written may still
    /// show them.
    static PENDING: Mutex<Vec<Arc<HostTexture>>> = Mutex::new(Vec::new());
    static PENDING_ANY: AtomicBool = AtomicBool::new(false);

    /// Host copies replaced under their key (T3: let go to a small copy, or
    /// made larger, C8), **held here** while their slots still show them,
    /// until the copy now under the key has its first upload recorded
    /// ([`settle`]).
    static SWAPS: Mutex<Vec<Arc<HostTexture>>> = Mutex::new(Vec::new());
    static SWAPS_ANY: AtomicBool = AtomicBool::new(false);

    /// Card bytes of the copies held in [`SWAPS`]: going, so the room's
    /// rules count them as freed (review of T3: else sweeps meanwhile let go
    /// more to free the same bytes).
    static SWAPS_BYTES: AtomicU64 = AtomicU64::new(0);

    /// Copies whose slots moved onto them at the last [`settle`]: unpinned at
    /// the next (that harvest's sync has made their slots by then).
    static UNPIN: Mutex<Vec<Weak<HostTexture>>> = Mutex::new(Vec::new());

    fn swap_out(old: Arc<HostTexture>) {
        SWAPS_BYTES.fetch_add(old.bytes, Relaxed);
        SWAPS.lock().unwrap_or_else(|e| e.into_inner()).push(old);
        SWAPS_ANY.store(true, Relaxed);
    }

    /// The copy a slot shows in place of `t` while `t`'s first upload is not
    /// in (T3): the newest one `t` replaced under its key that is uploaded,
    /// still held for its swap. The slot is then moved with that copy's
    /// slots when `t` is uploaded ([`settle`]), so a texture let go or grown
    /// shows its old copy, not null, for the harvest its new copy waits.
    pub fn stand_in(t: &HostTexture) -> Option<Arc<HostTexture>> {
        if !SWAPS_ANY.load(Relaxed) {
            return None;
        }
        let s = SWAPS.lock().unwrap_or_else(|e| e.into_inner());
        let old = s.iter().rev().find(|o| o.key == t.key && o.showable() && !o.moved.load(Relaxed)).cloned();
        if old.is_some() {
            super::STAND_INS.fetch_add(1, Relaxed);
        }
        old
    }

    /// The replaced copies whose swap is due ([`super::policy::swap`]): their
    /// slots are made again from the copy now under their key, whose first
    /// upload is recorded (or, with nothing under the key, written null as
    /// after eviction), then they are retired. Harvest worker, in the upload
    /// trigger **after** this harvest's uploads are recorded and before the
    /// descriptor sync (the subscribers run in that order on one thread): the
    /// slots are written null and made again in the same harvest, so the
    /// batch it gates, and every one after, shows the new copy. shortcut
    /// (review of T3; C8's growth had it too): a batch already on the card
    /// while this harvest runs reads its heap as it goes and can sample the
    /// null between this call and the sync (no copy is freed under it:
    /// retired copies are held until the batches sent have landed).
    pub(crate) fn settle() {
        use super::policy::Swap;
        {
            // The copies whose slots moved at the last settle: that harvest's
            // sync has made the slots, so their counts are true now.
            let mut u = UNPIN.lock().unwrap_or_else(|e| e.into_inner());
            for t in u.drain(..).filter_map(|w| w.upgrade()) {
                t.pinned.store(false, Relaxed);
            }
        }
        if !SWAPS_ANY.load(Relaxed) {
            return;
        }
        let (mut replace, mut gone) = (Vec::new(), Vec::new());
        {
            let mut s = SWAPS.lock().unwrap_or_else(|e| e.into_inner());
            let mut keep = Vec::with_capacity(s.len());
            let mut unpin = UNPIN.lock().unwrap_or_else(|e| e.into_inner());
            for old in s.drain(..) {
                let now = registry(|r| r.by_key.get(&old.key).cloned());
                match super::policy::swap(now.as_ref().map(|c| c.showable())) {
                    Swap::Wait => keep.push(old),
                    Swap::Replace => {
                        if let Some(c) = &now {
                            unpin.push(Arc::downgrade(c));
                        }
                        replace.push(old);
                    }
                    Swap::Gone => gone.push(old),
                }
            }
            for old in replace.iter().chain(&gone) {
                old.moved.store(true, Relaxed);
                SWAPS_BYTES.fetch_sub(old.bytes, Relaxed);
            }
            SWAPS_ANY.store(!keep.is_empty(), Relaxed);
            *s = keep;
        }
        if !replace.is_empty() {
            crate::descriptor::textures_replaced(&replace.iter().map(|h| h.serial).collect::<Vec<_>>());
        }
        if !gone.is_empty() {
            crate::descriptor::textures_gone(&gone.iter().map(|h| h.serial).collect::<Vec<_>>());
        }
        // Their slots no longer show them: held until every batch sent so far
        // has landed.
        for h in replace.into_iter().chain(gone) {
            crate::descriptor::retire_texture(h);
        }
    }

    /// Small copies alive and their card bytes; filled textures a slot shows
    /// that have no small copy (kept whole by T3's rule), and their bytes.
    fn small_stats(r: &Registry) -> (u64, u64, u64, u64) {
        let (mut n, mut b, mut kn, mut kb) = (0, 0, 0, 0);
        for h in r.by_key.values().filter(|h| h.filled) {
            if h.small {
                n += 1;
                b += h.bytes;
            } else if !shrinkable(h) && h.shown.load(Relaxed) > 0 {
                kn += 1;
                kb += h.bytes;
            }
        }
        (n, b, kn, kb)
    }

    /// Whether letting `h` go to its small copy frees most of its bytes.
    fn shrinkable(h: &HostTexture) -> bool {
        h.small_plan.is_some_and(|(b, bytes)| b > h.base && super::policy::shrinks(h.bytes, bytes))
    }

    /// Lets go of host textures only the registry holds: filled ones by the
    /// budget policy ([`super::policy`]: idle ones, least recently used first
    /// over the budget), written ones when their resource is gone and
    /// [`super::IDLE`] has passed. At most twice a second, or every 100 ms
    /// when `now` (room wanted). The host copies are held until the batches
    /// sent so far have landed; the slots that showed them are written null by
    /// [`flush_pending`].
    pub fn sweep(now: bool) {
        sweep_with(now, idle_ms(), true);
    }

    /// The harness's sweep: the policy with no idle floor and no rate limit
    /// (every filled texture nothing else holds is idle), then the slots
    /// written null and the textures retired ([`flush_pending`]), so what
    /// was let go is no longer tracked when it returns.
    pub fn sweep_idle_now() {
        sweep_with(true, 0, false);
        flush_pending();
    }

    fn sweep_with(now: bool, idle: u64, limited: bool) {
        let t = now_ms();
        // Asked outside the registry's lock (it may ask the system). C8: the
        // old core's idle times by the card's share (`policy::keep`); near the
        // budget filled textures are not freed below the filled floor (under
        // 88 % what has been idle the long time goes whatever the floor, as in
        // the old core, whose floor is for making only).
        let card = card_now();
        let line = if card.is_some() { 0 } else { budget() };
        let gone: (Vec<Arc<HostTexture>>, Vec<Arc<HostTexture>>) = registry(|r| {
            if limited && t.saturating_sub(r.swept) < if now { 100 } else { 500 } {
                return (Vec::new(), Vec::new());
            }
            r.swept = t;
            // Bounded: keys of textures let go and keys the host refused.
            if r.evicted.len() > 100_000 {
                r.evicted.clear();
            }
            if r.refused.len() > 100_000 {
                r.refused.clear();
            }
            let released = super::IDLE.as_millis() as u64;
            // Only the registry holds them (a clone is made under this lock).
            // T3: a filled one is let go whole when no slot shows it, to a
            // small copy when it can have one, and is kept otherwise
            // (`policy::let_go`): slots are never written null for room.
            // (Nothing else holding it, no slot can come to show it: a slot
            // is booked on a texture held, and the registry hands out none
            // while this lock is held.)
            let mut used = 0u64;
            let mut entries = Vec::new();
            let mut how: HashMap<u32, super::policy::LetGo> = HashMap::new();
            let mut ids: Vec<Key> = Vec::new();
            for (k, h) in &r.by_key {
                used += h.bytes;
                if Arc::strong_count(h) != 1 {
                    continue;
                }
                if h.filled {
                    let ready = h.showable() && !h.pinned.load(Relaxed);
                    let Some(go) = super::policy::let_go(ready, h.shown.load(Relaxed), h.small, shrinkable(h)) else { continue };
                    let freed = match go {
                        super::policy::LetGo::Small => h.bytes.saturating_sub(h.small_plan.map_or(0, |p| p.1)),
                        super::policy::LetGo::Outright => h.bytes,
                    };
                    how.insert(h.serial, go);
                    entries.push(super::policy::Entry { id: u64::from(h.serial), bytes: freed, last_used: h.used.load(Relaxed) });
                } else if t.saturating_sub(h.used.load(Relaxed)) >= released {
                    ids.push(*k);
                }
            }
            let ids_chosen = match &card {
                Some(c) => {
                    let (floor, free) = super::policy::keep(c, idle);
                    let free = free.map(|f| f.min(c.filled.saturating_sub(c.floor())));
                    super::policy::choose_by(&entries, t, (floor, free))
                }
                None => super::policy::choose(&entries, used, t, line, idle),
            };
            let chosen: HashSet<u32> = ids_chosen.into_iter().map(|i| i as u32).collect();
            for (k, h) in &r.by_key {
                if chosen.contains(&h.serial) && Arc::strong_count(h) == 1 {
                    ids.push(*k);
                }
            }
            let (mut gone, mut shrink) = (Vec::new(), Vec::new());
            for k in ids {
                // (One let go to a small copy stays under its key until the
                // copy replaces it, below, in one step: review of T3.)
                if let Some(h) = r.by_key.get(&k).filter(|h| how.get(&h.serial) == Some(&super::policy::LetGo::Small)) {
                    shrink.push(h.clone());
                    continue;
                }
                if let Some(h) = r.by_key.remove(&k) {
                    r.by_serial.remove(&h.serial);
                    r.filled.remove(&(h.address, h.serial));
                    if h.filled {
                        r.evicted.insert(k);
                        super::WHOLE_LET_GO.fetch_add(1, Relaxed);
                    }
                    gone.push(h);
                }
            }
            (gone, shrink)
        });
        let (mut gone, shrink) = gone;
        // T3: the small copies, made outside the registry's lock, then in one
        // step under it the old copy leaves and the small one takes its key,
        // if the old one is still there and still held by nothing else (if
        // anything took it meanwhile, it stays: the let-go is dropped). The
        // old copy is held, its slots still showing it, until the small
        // copy's first upload ([`settle`]).
        let take = |r: &mut Registry, b: &Arc<HostTexture>| {
            let ours = r.by_key.get(&b.key).is_some_and(|t| Arc::ptr_eq(t, b)) && Arc::strong_count(b) == 2;
            if ours {
                r.by_key.remove(&b.key);
                r.by_serial.remove(&b.serial);
                r.filled.remove(&(b.address, b.serial));
            }
            ours
        };
        for b in shrink {
            match make_small(&b) {
                Some(small) => {
                    let small = registry(|r| take(r, &b).then(|| enter(r, Arc::new(small))));
                    let Some(small) = small else { continue };
                    small.track_shown();
                    super::SMALL_LET_GO.fetch_add(1, Relaxed);
                    LET_GO.fetch_add(1, Relaxed);
                    swap_out(b);
                }
                None => {
                    // The host would not make it: let go to null, as before
                    // T3 (counted as null from eviction).
                    if registry(|r| take(r, &b) && r.evicted.insert(b.key)) {
                        super::SMALL_FAILED.fetch_add(1, Relaxed);
                        once_warn("a small copy of a texture let go was not made: its slots go null until it is asked for again");
                        gone.push(b);
                    }
                }
            }
        }
        if gone.is_empty() {
            return;
        }
        LET_GO.fetch_add(gone.len() as u64, Relaxed);
        PENDING.lock().unwrap_or_else(|e| e.into_inner()).extend(gone);
        PENDING_ANY.store(true, Relaxed);
    }

    /// Writes null into the slots that showed the textures [`sweep`] let go
    /// (harvest worker only: never a title thread, the submit thread, or
    /// inside a slot's lock). Then, when room came free and slots were
    /// refused, asks for them to be made again.
    pub fn flush_pending() {
        if !PENDING_ANY.swap(false, Relaxed) {
            return;
        }
        let gone = std::mem::take(&mut *PENDING.lock().unwrap_or_else(|e| e.into_inner()));
        let serials: Vec<u32> = gone.iter().map(|h| h.serial).collect();
        crate::descriptor::textures_gone(&serials);
        // Now (the nulls are written): held until every batch sent so far,
        // which may still show them, has landed. Released outside the
        // registry's lock (untracking takes the spine's).
        for h in gone {
            crate::descriptor::retire_texture(h);
        }
        static ASKED: AtomicU64 = AtomicU64::new(0);
        let refused = REFUSED.load(Relaxed);
        let used = budget::total(Counter::TextureCardBytes);
        let (b, room) = (budget(), room());
        let line = if b == 0 { room } else { room.min(b) };
        if refused > ASKED.load(Relaxed) && used < line / 100 * 90 {
            ASKED.store(refused, Relaxed);
            crate::descriptor::retexture();
        }
    }

    /// The periodic line (target `texture`, every 10 s).
    pub fn log_line() {
        static LAST: Mutex<Option<(std::time::Instant, [u64; 4])>> = Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        let (since, before) = last.get_or_insert((now, [0; 4]));
        if now.duration_since(*since) < std::time::Duration::from_secs(10) {
            return;
        }
        let cur = [MADE.load(Relaxed), LET_GO.load(Relaxed), REMADE.load(Relaxed), REFUSED.load(Relaxed)];
        let d = |i: usize| cur[i] - before[i];
        let (alive, bytes, ..) = stats();
        // Written alive by who asked: a list or present; only unordered
        // views (no list or present); neither.
        // C10: those held by unordered views only, by the state the title
        // created them in: (count, bytes) writable (unordered access, render
        // target, depth write, copy destination), common, other (read only).
        // A barrier naming one would have made it "named by a list", so their
        // only writable state can be the one they were created in.
        let mut uv_by_state = [(0u64, 0u64); 3];
        let (filled_mb, written_mb, unnamed, unnamed_mb, uv_only_mb, listed_mb) = registry(|r| {
            let (mut f, mut w, mut un, mut unb, mut uv, mut li) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
            let lists: u32 = [super::Ask::ListBarrier, super::Ask::ListTargets, super::Ask::ListClear, super::Ask::ListCopy, super::Ask::ListResolve, super::Ask::Present]
                .iter()
                .map(|a| 1u32 << *a as u32)
                .sum();
            let uvs = 1u32 << super::Ask::UnorderedView as u32 | 1u32 << super::Ask::PlacedUnordered as u32;
            for h in r.by_key.values() {
                if h.filled {
                    f += h.bytes
                } else {
                    w += h.bytes;
                    let asks = h.asks.load(Relaxed);
                    if asks & lists != 0 {
                        li += h.bytes;
                    } else if asks & uvs != 0 {
                        uv += h.bytes;
                        let st = desc::texture_state(h.title_state);
                        let class = if st & (state::UNORDERED_ACCESS | state::RENDER_TARGET | state::DEPTH_WRITE | state::COPY_DEST) != 0 {
                            0
                        } else if st == state::COMMON {
                            1
                        } else {
                            2
                        };
                        uv_by_state[class].0 += 1;
                        uv_by_state[class].1 += h.bytes;
                    } else {
                        un += 1;
                        unb += h.bytes;
                    }
                }
            }
            (f >> 20, w >> 20, un, unb >> 20, uv >> 20, li >> 20)
        });
        let by = |b: &[AtomicU64; super::Ask::COUNT], shift: u32| {
            super::Ask::NAMES.iter().zip(b).map(|(n, v)| format!("{n} {}", v.load(Relaxed) >> shift)).collect::<Vec<_>>().join(" ")
        };
        let ld = |a: &AtomicU64| a.load(Relaxed);
        tracing::info!(
            target: "texture",
            written_unnamed = unnamed, written_unnamed_mb = unnamed_mb, written_uv_only_mb = uv_only_mb, written_listed_mb = listed_mb,
            reduced = ld(&super::REDUCED), reduced_saved_mb = ld(&super::REDUCED_SAVED) >> 20, from_first = ld(&super::FROM_FIRST),
            grown = ld(&super::GROWN), refused_top = ld(&super::REFUSED_TOP), refused_shape = ld(&super::REFUSED_SHAPE),
            smaller_left_out = ld(&super::SMALLER_LEFT_OUT),
            cast = ?crate::cast::COUNTS.each_ref().map(|c| c.load(Relaxed)),
            "written textures (C8): first asked by (count) {} | (MB) {} | alive: named by a list or present {} MB, only by unordered views {} MB, by neither {} ({} MB) | filled (since the start): made smaller for room {} (saved {} MB), from their first shown level {}, grown {}, refused at the top {}, refused as not reducible {}; copies of a smaller copy left out of lists {}",
            by(&super::WRITTEN_BY, 0), by(&super::WRITTEN_BY_BYTES, 20), listed_mb, uv_only_mb, unnamed, unnamed_mb,
            ld(&super::REDUCED), ld(&super::REDUCED_SAVED) >> 20, ld(&super::FROM_FIRST), ld(&super::GROWN), ld(&super::REFUSED_TOP), ld(&super::REFUSED_SHAPE), ld(&super::SMALLER_LEFT_OUT)
        );
        tracing::info!(
            target: "texture",
            uv_only_created_writable = uv_by_state[0].0, uv_only_created_writable_mb = uv_by_state[0].1 >> 20,
            uv_only_created_common = uv_by_state[1].0, uv_only_created_common_mb = uv_by_state[1].1 >> 20,
            uv_only_created_read = uv_by_state[2].0, uv_only_created_read_mb = uv_by_state[2].1 >> 20,
            "written textures held by unordered views only (C10), by the state the title created them in: writable {} ({} MB), common {} ({} MB), read only {} ({} MB)",
            uv_by_state[0].0, uv_by_state[0].1 >> 20, uv_by_state[1].0, uv_by_state[1].1 >> 20, uv_by_state[2].0, uv_by_state[2].1 >> 20
        );
        let (small_alive, small_bytes, kept_whole, kept_whole_bytes) = registry(|r| small_stats(r));
        tracing::info!(
            target: "texture",
            small_let_go = ld(&super::SMALL_LET_GO), whole_let_go = ld(&super::WHOLE_LET_GO), small_grown = ld(&super::SMALL_GROWN),
            small_failed = ld(&super::SMALL_FAILED), stand_ins = ld(&super::STAND_INS), moved_late = ld(&super::MOVED_LATE),
            small_alive, small_mb = small_bytes >> 20, kept_whole, kept_whole_mb = kept_whole_bytes >> 20,
            swaps_waiting = SWAPS.lock().unwrap_or_else(|e| e.into_inner()).len(),
            "textures let go (T3, since the start): to a small copy {}, whole (no slot showed them) {}; small copies grown again {}, not made {}; stand-ins shown {}; slots booked late on a moved copy {} | alive: small copies {} ({} MB), shown with no small copy (kept whole) {} ({} MB)",
            ld(&super::SMALL_LET_GO), ld(&super::WHOLE_LET_GO), ld(&super::SMALL_GROWN), ld(&super::SMALL_FAILED), ld(&super::STAND_INS), ld(&super::MOVED_LATE),
            small_alive, small_bytes >> 20, kept_whole, kept_whole_bytes >> 20
        );
        tracing::info!(
            target: "texture",
            made = d(0), evicted = d(1), remade = d(2), refused = d(3),
            made_total = cur[0], evicted_total = cur[1], remade_total = cur[2], gave_up = GAVE_UP.load(Relaxed),
            null_slots = crate::descriptor::evicted_slots(),
            alive, card_mb = bytes >> 20, filled_mb, written_mb, budget_mb = budget() >> 20, room_mb = room() >> 20,
            written_first_use = WRITTEN_FIRST_USE.load(Relaxed),
            "textures (10 s): made {} evicted {} remade {} refused {}, {} given up, {} slots null from eviction, {} alive, {} MB on the card ({} filled, {} written, budget {} MB, room {} MB)",
            d(0), d(1), d(2), d(3), GAVE_UP.load(Relaxed), crate::descriptor::evicted_slots(), alive, bytes >> 20, filled_mb, written_mb, budget() >> 20, room() >> 20
        );
        *last = Some((now, cur));
    }

    /// (host textures alive, their card bytes, filled refused, let go).
    pub fn stats() -> (u64, u64, u64, u64) {
        (LIVE.load(Relaxed), budget::total(Counter::TextureCardBytes), REFUSED.load(Relaxed), LET_GO.load(Relaxed))
    }

    /// A title texture's host copy and the state it rests in, for a present
    /// to show.
    pub(crate) fn presentable(resource: ResourceRef) -> Option<(ID3D12Resource, u32)> {
        if off("present") {
            return None;
        }
        let t = of_resource_by(resource, 0, super::Ask::Present)?;
        Some((t.texture.clone(), t.state.load(Relaxed)))
    }

    // ---- The bench's texture access (`crate::bench`) ----

    /// One command list on a queue of its own, run to completion: for the
    /// bench and the harness, never the game's line.
    struct Runner {
        queue: ID3D12CommandQueue,
        fence: ID3D12Fence,
        value: u64,
        alloc: ID3D12CommandAllocator,
        list: ID3D12GraphicsCommandList,
    }

    // SAFETY: D3D12 objects are free-threaded; used under a lock.
    unsafe impl Send for Runner {}

    fn run(f: impl FnOnce(&ID3D12GraphicsCommandList)) -> Result<(), String> {
        static RUNNER: Mutex<Option<Runner>> = Mutex::new(None);
        let mut r = RUNNER.lock().unwrap_or_else(|e| e.into_inner());
        if r.is_none() {
            let device = device();
            // SAFETY: plain object creation.
            let made = (|| unsafe {
                let queue: ID3D12CommandQueue =
                    device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })?;
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
                let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)?;
                list.Close()?;
                windows::core::Result::Ok(Runner { queue, fence, value: 0, alloc, list })
            })();
            *r = Some(made.map_err(|e| format!("texture runner: {e}"))?);
        }
        let r = r.as_mut().expect("made above");
        // SAFETY: the last run finished (waited below); our objects.
        unsafe {
            r.alloc.Reset().map_err(|e| e.to_string())?;
            r.list.Reset(&r.alloc, None).map_err(|e| e.to_string())?;
            f(&r.list);
            r.list.Close().map_err(|e| e.to_string())?;
            r.queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&r.list).map_err(|e: windows::core::Error| e.to_string())?)]);
            r.value += 1;
            r.queue.Signal(&r.fence, r.value).map_err(|e| e.to_string())?;
            r.fence.SetEventOnCompletion(r.value, windows::Win32::Foundation::HANDLE::default()).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn buffer(kind: D3D12_HEAP_TYPE, bytes: u64, state: D3D12_RESOURCE_STATES) -> Result<ID3D12Resource, String> {
        let mut b: Option<ID3D12Resource> = None;
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes.max(256),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        // SAFETY: valid descriptions; out pointer.
        unsafe {
            device().CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                state,
                None,
                &mut b,
            )
        }
        .map_err(|e| format!("staging buffer: {e}"))?;
        b.ok_or_else(|| "no staging buffer".into())
    }

    /// The footprint of subresource `index` of `t`'s host copy.
    fn footprint(t: &HostTexture, index: u32) -> (D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32, u64) {
        let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let (mut rows, mut total) = (0u32, 0u64);
        // SAFETY: a description of a live texture; room for one.
        unsafe {
            let d = t.texture.GetDesc();
            device().GetCopyableFootprints(&d, index, 1, 0, Some(&mut fp), Some(&mut rows), None, Some(&mut total));
        }
        (fp, rows, total)
    }

    fn texture_of(resource: usize) -> Result<Arc<HostTexture>, String> {
        of_resource(ResourceRef(resource), 0).ok_or_else(|| "no host texture for this resource".to_string())
    }

    fn index(t: &HostTexture, level: u32, slice: u32, plane: u32) -> u32 {
        // (A copy made from a later level, C8: its level 0 is title level
        // `base`; the bench names title levels.)
        let level = level.saturating_sub(t.base);
        let mips = t.mips();
        let slices = if t.host.dimension == 4 { 1 } else { u32::from(t.host.depth_or_array_size).max(1) };
        level + slice * mips + plane * mips * slices
    }

    fn copy_location_texture(t: &ID3D12Resource, index: u32) -> D3D12_TEXTURE_COPY_LOCATION {
        D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed interface pointer, not released by the location.
            pResource: unsafe { std::mem::transmute_copy(t) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: index },
        }
    }

    pub(crate) fn copy_location_buffer(b: &ID3D12Resource, fp: D3D12_PLACED_SUBRESOURCE_FOOTPRINT) -> D3D12_TEXTURE_COPY_LOCATION {
        D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(b) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
        }
    }

    pub(crate) fn copy_texture(list: &ID3D12GraphicsCommandList, dst: &D3D12_TEXTURE_COPY_LOCATION, src: &D3D12_TEXTURE_COPY_LOCATION) {
        // SAFETY: valid locations of live resources.
        unsafe { list.CopyTextureRegion(dst, 0, 0, 0, src, None) };
    }

    /// Reads subresource (`level`, `slice`, `plane`) of `resource`'s host
    /// copy back: (row pitch, width, height, bytes: rows × pitch × depth).
    pub fn read_texture(resource: usize, level: u32, slice: u32, plane: u32) -> Result<(usize, u32, u32, Vec<u8>), String> {
        let t = texture_of(resource)?;
        let i = index(&t, level, slice, plane);
        let (fp, rows, total) = footprint(&t, i);
        let rb = buffer(D3D12_HEAP_TYPE_READBACK, total, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let rest = t.state.load(Relaxed);
        run(|l| {
            let src = state::COPY_SOURCE;
            if rest != src {
                // SAFETY: a live texture.
                unsafe { l.ResourceBarrier(&[crate::host::transition(&t.texture, D3D12_RESOURCE_STATES(rest as i32), D3D12_RESOURCE_STATES(src as i32))]) };
            }
            copy_texture(l, &copy_location_buffer(&rb, fp), &copy_location_texture(&t.texture, i));
            if rest != src {
                // SAFETY: as above.
                unsafe { l.ResourceBarrier(&[crate::host::transition(&t.texture, D3D12_RESOURCE_STATES(src as i32), D3D12_RESOURCE_STATES(rest as i32))]) };
            }
        })?;
        let mut out = vec![0u8; total as usize];
        let mut p = std::ptr::null_mut();
        // SAFETY: a readback buffer of `total` bytes the card wrote and finished.
        unsafe {
            rb.Map(0, None, Some(&mut p)).map_err(|e| e.to_string())?;
            std::ptr::copy_nonoverlapping(p.cast::<u8>(), out.as_mut_ptr(), total as usize);
            rb.Unmap(0, None);
        }
        let _ = rows;
        Ok((fp.Footprint.RowPitch as usize, fp.Footprint.Width, fp.Footprint.Height, out))
    }

    /// Puts linear rows (`row_bytes` each, `rows` per depth slice, `depth`
    /// slices) into subresource (`level`, `slice`, `plane`) of `resource`'s
    /// host copy.
    #[allow(clippy::too_many_arguments)]
    pub fn preload_texture(
        resource: usize,
        level: u32,
        slice: u32,
        plane: u32,
        row_bytes: usize,
        rows: u32,
        depth: u32,
        data: &[u8],
    ) -> Result<(), String> {
        let t = texture_of(resource)?;
        let i = index(&t, level, slice, plane);
        let (fp, fp_rows, total) = footprint(&t, i);
        let pitch = fp.Footprint.RowPitch as usize;
        if row_bytes > pitch || rows > fp_rows || depth > fp.Footprint.Depth || data.len() < row_bytes * rows as usize * depth as usize {
            return Err(format!("preload: {row_bytes}x{rows}x{depth} does not fit the subresource ({pitch}x{fp_rows})"));
        }
        let up = buffer(D3D12_HEAP_TYPE_UPLOAD, total, D3D12_RESOURCE_STATE_GENERIC_READ)?;
        let mut p = std::ptr::null_mut();
        // SAFETY: an upload buffer of `total` bytes; rows within it.
        unsafe {
            up.Map(0, None, Some(&mut p)).map_err(|e| e.to_string())?;
            for z in 0..depth as usize {
                for y in 0..rows as usize {
                    let from = (z * rows as usize + y) * row_bytes;
                    let to = (z * fp_rows as usize + y) * pitch;
                    std::ptr::copy_nonoverlapping(data.as_ptr().add(from), p.cast::<u8>().add(to), row_bytes);
                }
            }
            up.Unmap(0, None);
        }
        let rest = t.state.load(Relaxed);
        run(|l| {
            let dst = state::COPY_DEST;
            if rest != dst {
                // SAFETY: a live texture.
                unsafe { l.ResourceBarrier(&[crate::host::transition(&t.texture, D3D12_RESOURCE_STATES(rest as i32), D3D12_RESOURCE_STATES(dst as i32))]) };
            }
            copy_texture(l, &copy_location_texture(&t.texture, i), &copy_location_buffer(&up, fp));
            if rest != dst {
                // SAFETY: as above.
                unsafe { l.ResourceBarrier(&[crate::host::transition(&t.texture, D3D12_RESOURCE_STATES(dst as i32), D3D12_RESOURCE_STATES(rest as i32))]) };
            }
        })
    }

    /// The card copy of a texture: (host format, width, height, card bytes, serial).
    pub fn card_texture_stats(resource: usize) -> Option<(u32, u32, u32, u64, u64)> {
        let t = of_resource(ResourceRef(resource), 0)?;
        Some((t.host.format, t.host.width as u32, t.host.height, t.bytes, u64::from(t.serial)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_shader_views_wait_for_a_written_texture() {
        // A UAV-first texture is made at its unordered view; a list, a
        // present, the bench make it; shader views (resource or placed) wait.
        for a in [Ask::UnorderedView, Ask::PlacedUnordered, Ask::ListBarrier, Ask::ListTargets, Ask::ListClear, Ask::ListCopy, Ask::ListResolve, Ask::Present, Ask::Other] {
            assert!(a.makes_written(), "{a:?}");
        }
        for a in [Ask::ShaderView, Ask::PlacedShader] {
            assert!(!a.makes_written(), "{a:?}");
        }
        assert_eq!(Ask::NAMES.len(), Ask::COUNT);
        assert_eq!(Ask::Other as usize + 1, Ask::COUNT);
    }

    #[test]
    fn wait_ids_never_meet_serials_and_follow_the_key() {
        let w = [7u32; 14];
        let a = wait_id(0x1000, &w);
        // Every id has the top bit (a serial never does), whatever the key.
        for at in 0..256u64 {
            assert!(wait_id(at << 12, &w) >= 1 << 63, "{at}");
        }
        assert_eq!(a, wait_id(0x1000, &w));
        assert_ne!(a, wait_id(0x2000, &w));
        let mut v = w;
        v[3] = 8;
        assert_ne!(a, wait_id(0x1000, &v));
    }
}
