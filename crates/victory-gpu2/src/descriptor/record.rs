//! The records the title's descriptor slots hold: the old core's encoding,
//! kept byte for byte (forked from `victory-gpu/src/descriptor.rs`). The
//! title copies records as bytes with its own CPU code and the capture
//! player decodes them, so the encoding is outward and does not change.
//!
//! A view or sampler record is 12 bytes: [`VIEW_TAG`], then two words that
//! name the view. Constant buffer views and views of placed memory carry
//! their address in those words ([`constant_words`], [`placed_words`]);
//! everything else is an entry of [`Views`] with a generation, which goes
//! stale when the resource it names is released ([`forget`]). Render target
//! and depth records ([`RtvRecord`]) hold the resource and the description.
//!
//! The 64-bit **key** of a record ([`key_of`]) is what a host slot was made
//! from: two slots with the same key show the same view, and a key of 0 is
//! "no view" (no record has key 0: table generations start at 1, and the two
//! whole kinds set a kind bit).

use crate::object::This;

/// The tag of a view or sampler record.
pub const VIEW_TAG: u32 = u32::from_le_bytes(*b"vVIE");
const RTV_TAG: u32 = u32::from_le_bytes(*b"vRTV");
const DSV_TAG: u32 = u32::from_le_bytes(*b"vDSV");

/// A shader view or sampler as the title described it (descriptions in the
/// host's layout, kept as words), for the host to build its own from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum View {
    /// Constant buffer: GPU (title) address and size.
    Constant(u64, u32),
    /// Shader resource: resource object, description (none: the resource's own).
    Shader(usize, Option<[u32; 10]>),
    /// Unordered access: resource, counter resource, description.
    Unordered(usize, usize, Option<[u32; 10]>),
    Sampler([u32; 13]),
    /// The console's own sampler description (27 words).
    ConsoleSampler([u32; 27]),
    /// A view of memory without a resource object: whether it is unordered
    /// access, the resource description, then the view's (the plain one
    /// followed by the memory address and console fields).
    Placed(bool, [u32; 14], [u32; 16]),
}

impl View {
    /// The resource objects the view names.
    fn resources(&self) -> [usize; 2] {
        match *self {
            View::Shader(r, _) => [r, 0],
            View::Unordered(r, counter, _) => [r, counter],
            _ => [0, 0],
        }
    }

    pub fn is_sampler(&self) -> bool {
        matches!(self, View::Sampler(_) | View::ConsoleSampler(_))
    }
}

/// Every distinct view in use that its record cannot carry whole (see the
/// module header). Views of resource objects are freed with the resource;
/// samplers are as many as the title's sampler states; placed views keep
/// only their shape (their description without the address).
struct Views {
    list: Vec<(View, u32)>,
    index: std::collections::BTreeMap<View, u32>,
    by_resource: std::collections::BTreeMap<usize, Vec<u32>>,
    free: Vec<u32>,
    shapes: Vec<Shape>,
    shape_index: std::collections::BTreeMap<Shape, u32>,
}

/// Read far more often than written.
static VIEWS: std::sync::RwLock<Views> = std::sync::RwLock::new(Views {
    list: Vec::new(),
    index: std::collections::BTreeMap::new(),
    by_resource: std::collections::BTreeMap::new(),
    free: Vec::new(),
    shapes: Vec::new(),
    shape_index: std::collections::BTreeMap::new(),
});

/// The top two bits of a record's second word say what the 62 bits are: 0,
/// entry `i` of the table at that generation; [`CONSTANT`], a constant
/// buffer view, whole; [`PLACED`], a view of placed memory: its address and
/// the number of its shape.
const KIND_SHIFT: u32 = 30;
const GENERATIONS: u32 = (1 << KIND_SHIFT) - 1;
const CONSTANT: u32 = 1;
const PLACED: u32 = 2;
/// Bits of a constant buffer view's address in its record; the 15 above are its size.
const CONSTANT_ADDRESS_BITS: u32 = 47;
/// Bits of a placed view's address (title memory lies below 1 TiB); the 22 above number its shape.
const PLACED_ADDRESS_BITS: u32 = 40;
const SHAPES: usize = 1 << (62 - PLACED_ADDRESS_BITS);

/// A placed view without its address: whether unordered, the resource
/// description, and the view's words but 10 and 11 (the address).
type Shape = (bool, [u32; 14], [u32; 14]);

fn kind_words(kind: u32, payload: u64) -> [u32; 2] {
    [payload as u32, kind << KIND_SHIFT | (payload >> 32) as u32]
}

fn payload(i: u32, generation: u32) -> u64 {
    u64::from(generation & GENERATIONS) << 32 | u64::from(i)
}

/// The record words naming the constant buffer view of `size` bytes at
/// `address` whole; `None` past 47 address bits, or a size of 16 KiB or more
/// that is no multiple of 256 or reaches 4 MiB (then a table entry).
fn constant_words(address: u64, size: u32) -> Option<[u32; 2]> {
    if address >> CONSTANT_ADDRESS_BITS != 0 {
        return None;
    }
    let code = if size < 1 << 14 {
        u64::from(size)
    } else if size.is_multiple_of(256) && size >> 8 < 1 << 14 {
        1 << 14 | u64::from(size >> 8)
    } else {
        return None;
    };
    Some(kind_words(CONSTANT, code << CONSTANT_ADDRESS_BITS | address))
}

fn constant_of(i: u32, generation: u32) -> View {
    let payload = payload(i, generation);
    let code = (payload >> CONSTANT_ADDRESS_BITS) as u32;
    let size = if code >> 14 == 0 { code } else { (code & 0x3fff) << 8 };
    View::Constant(payload & ((1 << CONSTANT_ADDRESS_BITS) - 1), size)
}

/// A placed view's shape and address. Filler words (whatever the title's
/// stack held) are cleared so they make no shapes of their own: words 1 and
/// 13 of the resource description, and of a buffer's view word 3 (shader
/// views) and word 9.
fn shape_of(unordered: bool, resource: &[u32; 14], desc: &[u32; 16]) -> (Shape, u64) {
    const BUFFER: u32 = 1;
    let mut resource = *resource;
    let mut desc = *desc;
    resource[1] = 0;
    resource[13] = 0;
    if resource[0] == BUFFER && desc[1] == BUFFER {
        if !unordered {
            desc[3] = 0;
        }
        desc[9] = 0;
    }
    let mut rest = [0u32; 14];
    rest[..10].copy_from_slice(&desc[..10]);
    rest[10..].copy_from_slice(&desc[12..]);
    ((unordered, resource, rest), u64::from(desc[10]) | u64::from(desc[11]) << 32)
}

fn placed_words(shape: u32, address: u64) -> [u32; 2] {
    kind_words(PLACED, u64::from(shape) << PLACED_ADDRESS_BITS | address)
}

impl Views {
    fn shape(&mut self, shape: Shape) -> Option<u32> {
        if let Some(&at) = self.shape_index.get(&shape) {
            return Some(at);
        }
        if self.shapes.len() >= SHAPES {
            return None;
        }
        let at = self.shapes.len() as u32;
        self.shapes.push(shape);
        self.shape_index.insert(shape, at);
        Some(at)
    }

    fn placed_of(&self, i: u32, generation: u32) -> Option<View> {
        let payload = payload(i, generation);
        let address = payload & ((1 << PLACED_ADDRESS_BITS) - 1);
        let &(unordered, resource, rest) = self.shapes.get((payload >> PLACED_ADDRESS_BITS) as usize)?;
        let mut desc = [0u32; 16];
        desc[..10].copy_from_slice(&rest[..10]);
        (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
        desc[12..].copy_from_slice(&rest[10..]);
        Some(View::Placed(unordered, resource, desc))
    }

    fn entry_of(&self, view: &View) -> Option<[u32; 2]> {
        let &i = self.index.get(view)?;
        Some([i, self.list[i as usize].1])
    }

    fn entry(&mut self, view: View) -> [u32; 2] {
        let i = match self.index.get(&view) {
            Some(&i) => i,
            None => {
                let i = match self.free.pop() {
                    Some(i) => {
                        self.list[i as usize].0 = view.clone();
                        i
                    }
                    None => {
                        self.list.push((view.clone(), 1));
                        self.list.len() as u32 - 1
                    }
                };
                for r in view.resources().into_iter().filter(|&r| r != 0) {
                    self.by_resource.entry(r).or_default().push(i);
                }
                self.index.insert(view, i);
                i
            }
        };
        [i, self.list[i as usize].1]
    }
}

fn views_read() -> std::sync::RwLockReadGuard<'static, Views> {
    VIEWS.read().unwrap_or_else(|e| e.into_inner())
}

fn views_write() -> std::sync::RwLockWriteGuard<'static, Views> {
    VIEWS.write().unwrap_or_else(|e| e.into_inner())
}

/// The two words that name `view` in a record.
pub(super) fn words_for(view: View) -> [u32; 2] {
    match &view {
        View::Constant(address, size) => {
            if let Some(words) = constant_words(*address, *size) {
                return words;
            }
        }
        View::Placed(unordered, resource, desc) => {
            let (shape, address) = shape_of(*unordered, resource, desc);
            if address >> PLACED_ADDRESS_BITS == 0 {
                let known = views_read().shape_index.get(&shape).copied();
                if let Some(shape) = known.or_else(|| views_write().shape(shape)) {
                    return placed_words(shape, address);
                }
            }
        }
        _ => {}
    }
    if let Some(words) = views_read().entry_of(&view) {
        return words;
    }
    views_write().entry(view)
}

/// The title released `resource`: the views naming it go stale.
pub fn forget(resource: usize) {
    let mut views = views_write();
    let Some(entries) = views.by_resource.remove(&resource) else {
        return;
    };
    for i in entries {
        let (view, generation) = views.list[i as usize].clone();
        if views.index.get(&view) != Some(&i) || !view.resources().contains(&resource) {
            continue;
        }
        views.index.remove(&view);
        views.list[i as usize].1 = ((generation + 1) & GENERATIONS).max(1);
        views.free.push(i);
    }
}

/// The view the record words `i` and `generation` name.
pub fn view_at(i: u32, generation: u32) -> Option<View> {
    match generation >> KIND_SHIFT {
        0 => {
            let views = views_read();
            let (view, current) = views.list.get(i as usize)?;
            (*current == generation).then(|| view.clone())
        }
        CONSTANT => Some(constant_of(i, generation)),
        PLACED => views_read().placed_of(i, generation),
        _ => None,
    }
}

/// The key of record words (tag, i, generation): 0 when they are no view's.
pub fn key_of(words: [u32; 3]) -> u64 {
    if words[0] != VIEW_TAG {
        return 0;
    }
    u64::from(words[2]) << 32 | u64::from(words[1])
}

/// The view a key names (none: key 0, or a stale entry).
pub fn view_of_key(key: u64) -> Option<View> {
    if key == 0 {
        return None;
    }
    view_at(key as u32, (key >> 32) as u32)
}

/// Whether `key` names a table entry that is **gone for good**: a generation
/// behind its entry's current one (the view's resource was released; an
/// entry's generation only grows). False for a key that names no view only
/// *now*: an entry that does not exist yet, a generation ahead of its
/// entry's (a record read torn while the title wrote it, or before its
/// entry was made), a placed view of a shape not known yet. Those may name
/// a view later, so "no view" must not be remembered for them. (After 2^30
/// releases at one index its generations start again at 1, as for the
/// records themselves.)
pub(crate) fn gone_for_good(key: u64) -> bool {
    let (i, generation) = (key as u32, (key >> 32) as u32);
    if key == 0 || generation >> KIND_SHIFT != 0 {
        return false;
    }
    views_read().list.get(i as usize).is_some_and(|&(_, current)| generation < current)
}

/// A reference held on a view's resource object while its host slot is
/// made (released on drop).
pub(crate) struct Held(usize);

impl Drop for Held {
    fn drop(&mut self) {
        if self.0 != 0 {
            crate::object::release(self.0 as This);
        }
    }
}

/// The view a key names, with a reference on its resource object taken
/// under the table's read lock: the title's release of that object runs
/// [`forget`] (the write lock) before its memory goes, so the object is
/// either alive and held, or its count is already 0 and the view is
/// refused. None: no view, a stale entry, or an object being released.
pub(crate) fn view_held(key: u64) -> Option<(View, Held)> {
    if key == 0 {
        return None;
    }
    let (i, generation) = (key as u32, (key >> 32) as u32);
    if generation >> KIND_SHIFT != 0 {
        return Some((view_at(i, generation)?, Held(0)));
    }
    let views = views_read();
    let (view, current) = views.list.get(i as usize)?;
    if *current != generation {
        return None;
    }
    let r = view.resources()[0];
    if r != 0 && !crate::object::try_add_ref(r as This) {
        return None;
    }
    Some((view.clone(), Held(r)))
}

/// Writes the record of `view` at `handle` (a descriptor slot of at least
/// 16 bytes). Its key.
pub(super) fn write(handle: u64, view: View) -> u64 {
    let [i, generation] = words_for(view);
    // SAFETY: the handle is a descriptor slot the title owns, 16 bytes or more.
    unsafe { (handle as *mut [u32; 3]).write_unaligned([VIEW_TAG, i, generation]) };
    u64::from(generation) << 32 | u64::from(i)
}

/// The words of the record at `handle`, if they are a view's.
pub fn record_at(handle: u64) -> Option<[u32; 3]> {
    if handle == 0 {
        return None;
    }
    // SAFETY: the handle is a descriptor slot the title passes back.
    let words = unsafe { (handle as *const [u32; 3]).read_unaligned() };
    (words[0] == VIEW_TAG).then_some(words)
}

/// The view recorded at `handle`, if one is (and its resource is alive).
pub fn view(handle: u64) -> Option<View> {
    let [_, i, generation] = record_at(handle)?;
    view_at(i, generation)
}

// ---- Render target and depth records ----

/// What render target and depth views hold: the resource and the view
/// description (2.8 makes host views from it at the list).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RtvRecord {
    tag: u32,
    described: u32,
    pub resource: This,
    desc: [u32; 6],
}
const _: () = assert!(size_of::<RtvRecord>() <= 112);

impl RtvRecord {
    /// The view description, if one was given.
    pub fn described(&self) -> Option<[u32; 6]> {
        (self.described != 0).then_some(self.desc)
    }
}

/// Writes a render target record (`depth`: a depth record) at `handle`.
pub(super) fn write_rtv(handle: u64, resource: This, desc: Option<[u32; 6]>, depth: bool) {
    if handle == 0 {
        return;
    }
    let record = RtvRecord {
        tag: if depth { DSV_TAG } else { RTV_TAG },
        described: u32::from(desc.is_some()),
        resource,
        desc: desc.unwrap_or_default(),
    };
    // SAFETY: the handle is a render target or depth slot, 128 bytes.
    unsafe { (handle as *mut RtvRecord).write_unaligned(record) };
}

/// The render target record at `handle`, if one is.
pub fn rtv_record(handle: u64) -> Option<RtvRecord> {
    tagged(handle, RTV_TAG)
}

/// The depth record at `handle`, if one is.
pub fn dsv_record(handle: u64) -> Option<RtvRecord> {
    tagged(handle, DSV_TAG)
}

fn tagged(handle: u64, tag: u32) -> Option<RtvRecord> {
    if handle == 0 {
        return None;
    }
    // SAFETY: the handle is a slot the title passes back.
    let record = unsafe { (handle as *const RtvRecord).read_unaligned() };
    (record.tag == tag).then_some(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_views_fit_their_records() {
        let top = (1u64 << CONSTANT_ADDRESS_BITS) - 1;
        for address in [0u64, 0x100, 0x2602_0000, 0xd_6b60_0000, top] {
            for size in [0u32, 1, 255, 256, 4000, (1 << 14) - 1, 1 << 14, 65536, (1 << 22) - 256] {
                let [i, generation] = constant_words(address, size).expect("fits");
                assert_eq!(view_at(i, generation), Some(View::Constant(address, size)));
                assert_ne!(key_of([VIEW_TAG, i, generation]), 0, "no view has key 0");
            }
        }
        assert_eq!(constant_words(top + 1, 256), None);
        assert_eq!(constant_words(0x1000, (1 << 14) + 1), None);
        assert_ne!(constant_words(0x1000, 256), constant_words(0x1100, 256));
    }

    #[test]
    fn views_survive_byte_copies_and_die_with_their_resource() {
        let slots = [0u64; 3 * 4];
        let (a, b, c) = (slots.as_ptr() as u64, slots.as_ptr() as u64 + 32, slots.as_ptr() as u64 + 64);
        let key = write(a, View::Shader(0x7171_0000, None));
        // A byte copy carries the view.
        // SAFETY: both slots are in `slots`.
        unsafe { std::ptr::copy_nonoverlapping(a as *const u8, b as *mut u8, 32) };
        assert_eq!(view(b), Some(View::Shader(0x7171_0000, None)));
        assert_eq!(key_of(record_at(b).unwrap()), key);
        forget(0x7171_0000);
        assert_eq!(view(a), None, "stale after release");
        let again = write(c, View::Shader(0x7171_0000, None));
        assert_ne!(again, key, "a new generation");
    }

    /// Review 1 (the key cache's nulls): "no view" holds for good only for a
    /// generation behind its entry's. A key ahead of it (read torn, or
    /// before its entry was made), an entry that does not exist yet, a
    /// placed view of an unknown shape and a live view do not.
    #[test]
    fn a_key_is_gone_for_good_only_behind_its_entrys_generation() {
        let slot = [0u64; 4];
        let at = slot.as_ptr() as u64;
        let key = write(at, View::Shader(0x7272_0000, None));
        let (i, generation) = (key as u32, (key >> 32) as u32);
        let with = |generation: u32| u64::from(generation) << 32 | u64::from(i);
        assert!(!gone_for_good(key), "alive");
        assert!(!gone_for_good(with(generation + 1)), "ahead of its generation: it may come");
        forget(0x7272_0000);
        assert_eq!(view_of_key(key), None);
        assert!(gone_for_good(key), "released: a generation behind for good");
        // (The index is free now, and other tests' views may take it: its
        // later generations are not looked at here.)
        // An index past the table, a placed key of a shape nobody made, a constant, no view.
        assert!(!gone_for_good(u64::from(1u32) << 32 | 0x3fff_ffff));
        let [w0, w1] = placed_words((SHAPES - 1) as u32, 0x1000);
        assert!(!gone_for_good(u64::from(w1) << 32 | u64::from(w0)));
        let [w0, w1] = constant_words(0x1000, 256).unwrap();
        assert!(!gone_for_good(u64::from(w1) << 32 | u64::from(w0)));
        assert!(!gone_for_good(0));
    }

    #[test]
    fn placed_views_at_new_addresses_share_one_shape() {
        let slot = [0u64; 4];
        let at = slot.as_ptr() as u64;
        let resource: [u32; 14] = std::array::from_fn(|k| if k == 1 || k == 13 { 0 } else { 0x4ee0_0000 + k as u32 });
        let mut desc: [u32; 16] = std::array::from_fn(|k| 0x6a70_0000 + k as u32);
        let shapes = || VIEWS.read().unwrap().shapes.iter().filter(|s| s.1 == resource).count();
        for n in 0..1000u64 {
            let placed = 0xd_4940_0000 + n * 0x1_0000;
            (desc[10], desc[11]) = (placed as u32, (placed >> 32) as u32);
            write(at, View::Placed(false, resource, desc));
            assert_eq!(view(at), Some(View::Placed(false, resource, desc)));
        }
        assert_eq!(shapes(), 1);
    }

    #[test]
    fn data_is_no_view() {
        assert_eq!(key_of([0x1234, 5, 6]), 0);
        assert_eq!(view_of_key(0), None);
    }
}
