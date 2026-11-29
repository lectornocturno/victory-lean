//! Reading a title-side capture back: the record stream of `calls.bin`
//! ([`open`], [`Reader::next`], [`Record`]), a window's start image
//! ([`image`]), the reference pictures ([`references`]), and the dry read of
//! `victory tplay --dry` ([`dry`]): every record parsed against
//! [`super::schema`], every call that cannot be read named, per-frame
//! counts. The layout is in `docs/title-capture.md` ("Format").

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use super::schema::{self, A, Method, Nested, St};
pub use super::slot::{Slot, SlotView};
use super::{
    MAGIC, MARK_END, MARK_PRESENT, MARK_START, NOTE_NAMES, R_CALL, R_CARD, R_DIRTY, R_IMAGE, R_MARK, R_NOTE, R_OPEN, R_RETURN,
    R_HEAP_DATA, R_SLOTS, R_UPLOAD, R_WRITES,
};

struct Cursor<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_le_bytes(b.try_into().unwrap()))
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    }
    fn done(&self) -> bool {
        self.at == self.b.len()
    }
}

fn word(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8).map_or(0, |w| u64::from_le_bytes(w.try_into().unwrap()))
}

fn word32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |w| u32::from_le_bytes(w.try_into().unwrap()))
}

const MAX_COPY: usize = 256 << 20;

/// The blobs of one call, taken in the order the recorder wrote them.
struct Blobs<'a> {
    all: Vec<(u16, &'a [u8])>,
    next: usize,
    flags: u8,
    unknown_views: u64,
}

impl<'a> Blobs<'a> {
    fn expect(&mut self, tag: u16, len: Option<usize>) -> Result<&'a [u8], String> {
        let Some(&(t, b)) = self.all.get(self.next) else {
            return Err(format!("blob {tag:#x} missing"));
        };
        if t != tag {
            return Err(format!("blob {tag:#x} expected, {t:#x} found"));
        }
        if let Some(len) = len
            && b.len() != len
        {
            return Err(format!("blob {tag:#x} of {} bytes, {len} expected", b.len()));
        }
        self.next += 1;
        Ok(b)
    }

    fn views(&mut self, count: usize) -> Result<(), String> {
        let b = self.expect(schema::TAG_VIEW, Some(count * schema::VIEW_BYTES))?;
        for v in b.chunks(schema::VIEW_BYTES) {
            if word32(v, 8) == 0 {
                self.unknown_views += 1;
            }
        }
        Ok(())
    }

    fn shader(&mut self, p: u64, len: u64) -> Result<(), String> {
        if p == 0 || len == 0 || len as usize > MAX_COPY {
            return Ok(());
        }
        let b = self.expect(schema::TAG_SHADER, Some(40))?;
        if word(b, 32) != len {
            return Err("shader length differs".into());
        }
        Ok(())
    }

    fn string(&mut self, p: u64) -> Result<(), String> {
        if p != 0 {
            self.expect(schema::TAG_STRING, None)?;
        }
        Ok(())
    }

    fn array(&mut self, p: u64, count: usize, size: usize) -> Result<Option<&'a [u8]>, String> {
        if p == 0 || count == 0 || count * size > MAX_COPY {
            return Ok(None);
        }
        self.expect(schema::TAG_BYTES, Some(count * size)).map(Some)
    }

    fn stream_output(&mut self, so: &[u8]) -> Result<(), String> {
        if let Some(entries) = self.array(word(so, 0), word32(so, 8) as usize, schema::SO_ENTRY)? {
            for e in entries.chunks(schema::SO_ENTRY) {
                self.string(word(e, 8))?;
            }
        }
        self.array(word(so, 16), word32(so, 24) as usize, 4)?;
        Ok(())
    }

    fn input_layout(&mut self, il: &[u8]) -> Result<(), String> {
        if let Some(elements) = self.array(word(il, 0), word32(il, 8) as usize, schema::INPUT_ELEMENT)? {
            for e in elements.chunks(schema::INPUT_ELEMENT) {
                self.string(word(e, 0))?;
            }
        }
        Ok(())
    }

    fn nested(&mut self, st: &St, b: &[u8]) -> Result<(), String> {
        match st.nested {
            Nested::No => {}
            Nested::Graphics => {
                for k in 0..5 {
                    self.shader(word(b, 8 + 16 * k), word(b, 16 + 16 * k))?;
                }
                self.stream_output(&b[88..120])?;
                self.input_layout(&b[552..568])?;
                self.array(word(b, 632), word(b, 640) as usize, 1)?;
            }
            Nested::Compute => {
                self.shader(word(b, 8), word(b, 16))?;
                self.array(word(b, 40), word(b, 48) as usize, 1)?;
            }
            Nested::Stream => {
                let size = word(b, 0) as usize;
                let Some(stream) = self.array(word(b, 8), size, 1)? else { return Ok(()) };
                let mut at = 0;
                while at + 8 <= size {
                    let kind = word32(stream, at);
                    let Some((len, stage)) = crate::pipeline::subobject(kind) else {
                        if self.flags & schema::FLAG_STREAM_UNKNOWN == 0 {
                            return Err("stream subobject of unknown size not flagged".into());
                        }
                        return Ok(());
                    };
                    let sub = &stream[at..(at + len).min(size)];
                    if stage.is_some() {
                        self.shader(word(sub, 8), word(sub, 16))?;
                    }
                    match kind {
                        7 if sub.len() >= 40 => self.stream_output(&sub[8..40])?,
                        12 if sub.len() >= 24 => self.input_layout(&sub[8..24])?,
                        19 => {
                            self.array(word(sub, 8), word(sub, 16) as usize, 1)?;
                        }
                        22 => {
                            self.array(word(sub, 16), word32(sub, 8) as usize, 8)?;
                        }
                        _ => {}
                    }
                    at += len;
                }
            }
            Nested::Signature => {
                self.array(word(b, 8), word32(b, 4) as usize, schema::SIGNATURE_ARG)?;
            }
            Nested::Plane => {
                self.array(word(b, 16), word32(b, 8) as usize, 8)?;
            }
            Nested::PageBatch => {
                self.array(word(b, 16), word32(b, 8) as usize, schema::PAGE_RANGE)?;
            }
            Nested::BarrierGroup => {
                if let Some(&size) = schema::GROUP_BARRIER.get(word32(b, 0) as usize) {
                    self.array(word(b, 8), word32(b, 4) as usize, size)?;
                }
            }
        }
        Ok(())
    }
}

/// Checks one call's blobs against its method: `Err` names what is wrong.
fn check(m: &Method, args: &[u64], blobs: &mut Blobs) -> Result<(), String> {
    if args.len() != m.args.len() {
        return Err(format!("{} arguments, {} expected", args.len(), m.args.len()));
    }
    for (i, a) in m.args.iter().enumerate() {
        let p = args[i];
        let tag = i as u16;
        match *a {
            A::Iid if p != 0 => {
                blobs.expect(tag, Some(16))?;
            }
            A::Name if p != 0 => {
                if blobs.expect(tag, None)?.len() % 2 != 0 {
                    return Err("odd name".into());
                }
            }
            A::S(st) if p != 0 => {
                let b = blobs.expect(tag, Some(st.size))?;
                blobs.nested(st, b)?;
            }
            A::N(st, n) => {
                let count = args[n as usize] as u32 as usize;
                if p != 0 && count > 0 && count * st.size <= MAX_COPY {
                    let all = blobs.expect(tag, Some(count * st.size))?;
                    if st.nested != Nested::No {
                        for item in all.chunks(st.size) {
                            blobs.nested(st, item)?;
                        }
                    }
                }
            }
            A::Bytes(n) | A::InOut(n) => {
                let len = args[n as usize] as usize;
                if p != 0 && len > 0 && len <= MAX_COPY {
                    blobs.expect(tag, Some(len))?;
                }
            }
            A::Rtv | A::Dsv => blobs.views(1)?,
            A::RtvArray => {
                let count = args[1] as u32 as usize;
                let one = args[3] as u32 != 0;
                if p != 0 && count > 0 && count <= 8 {
                    blobs.expect(tag, Some(if one { 8 } else { count * 8 }))?;
                    blobs.views(count)?;
                }
            }
            A::DsvPtr if p != 0 => {
                blobs.expect(tag, Some(8))?;
                blobs.views(1)?;
            }
            _ => {}
        }
    }
    if blobs.next != blobs.all.len() {
        return Err(format!("{} blobs left over", blobs.all.len() - blobs.next));
    }
    Ok(())
}

// ---- The record stream (`calls.bin`) ----

/// A method table of the capture's header: family, layout, object kind.
#[derive(Clone, Debug)]
pub struct Table {
    pub family: String,
    pub layout: u8,
    pub kind: u8,
}

/// A call (`R_CALL`). Arguments are the raw values in order (floats as
/// their bits); blobs are the copied structures and arrays, tagged by
/// argument index or by a `schema::TAG_*` for nested ones.
#[derive(Clone, Debug)]
pub struct Call {
    pub seq: u64,
    pub thread: u32,
    /// Index into [`Reader::tables`].
    pub table: u16,
    /// The slot in that table (the table's own layout).
    pub slot: u16,
    /// Index into [`Reader::methods`] (`u16::MAX`: none).
    pub ix: u16,
    /// `schema::FLAG_*`.
    pub flags: u8,
    pub args: Vec<u64>,
    pub blobs: Vec<(u16, Vec<u8>)>,
}

impl Call {
    pub fn in_window(&self) -> bool {
        self.flags & schema::FLAG_WINDOW != 0
    }
    /// The first blob with tag `tag`.
    pub fn blob(&self, tag: u16) -> Option<&[u8]> {
        self.blobs.iter().find(|b| b.0 == tag).map(|b| b.1.as_slice())
    }
}

/// What a call gave back (`R_RETURN`): its result register, the values it
/// wrote through `Out`/`Out4` arguments (argument index, value), and
/// `InOut` bytes after the call. Extra outs with indexes from
/// [`OUT_GPU_ADDRESS`] on are the recorder's own.
#[derive(Clone, Debug)]
pub struct Return {
    pub seq: u64,
    pub rax: u64,
    pub outs: Vec<(u8, u64)>,
    pub blobs: Vec<(u16, Vec<u8>)>,
}

/// In a create's return: the GPU address of the resource made (the core
/// chose it), as an out of this index.
pub const OUT_GPU_ADDRESS: u8 = super::OUT_GPU_ADDRESS;
/// In `CreateFence`'s return: where the fence's value lives.
pub const OUT_FENCE_ADDRESS: u8 = super::OUT_FENCE_ADDRESS;

impl Return {
    pub fn out(&self, index: u8) -> Option<u64> {
        self.outs.iter().find(|o| o.0 == index).map(|o| o.1)
    }
}

/// A title memory notification (`R_NOTE`); see [`super::Note`] for what
/// `a..d` are per kind.
#[derive(Clone, Debug)]
pub struct NoteRecord {
    pub seq: u64,
    pub thread: u32,
    pub kind: u8,
    pub a: u64,
    pub b: u64,
    pub c: u64,
    pub d: u64,
}

/// A window marker (`R_MARK`).
#[derive(Clone, Debug)]
pub struct Mark {
    pub seq: u64,
    /// `MARK_START`, `MARK_PRESENT`, `MARK_END`.
    pub kind: u8,
    pub window: u32,
    /// Frames of the window done (1 at its first present).
    pub frame: u32,
    /// The core's counters (list calls recorded, translated, their resets).
    pub core: [u64; 4],
    /// Nanoseconds since the capture began (format 2).
    pub time_ns: u64,
    /// The core's present count (format 2): the start's is the present the
    /// window starts after; a present's is that present's.
    pub core_frame: u64,
}

/// The core's count of written pages before a submission (`R_DIRTY`).
#[derive(Clone, Debug)]
pub struct Dirty {
    pub seq: u64,
    pub window: u32,
    pub frame: u32,
    pub pages: u64,
    pub parts: u64,
}

/// The start image was written (`R_IMAGE`): `image-<window>.bin` beside
/// `calls.bin` ([`image`]).
#[derive(Clone, Debug)]
pub struct ImageRef {
    pub seq: u64,
    pub window: u32,
    pub bytes: u64,
    pub stall_us: u64,
}

/// Title CPU writes since the last point (`R_WRITES`): to apply, in order,
/// before the call `call_seq` (a submission or a CPU fence signal).
#[derive(Clone, Debug)]
pub struct Writes {
    pub seq: u64,
    pub call_seq: u64,
    pub thread: u32,
    pub window: u32,
    pub frame: u32,
    /// `WHY_SUBMIT`, `WHY_SIGNAL`.
    pub why: u8,
    /// (title address, bytes), runs of whole 4 KiB pages.
    pub runs: Vec<(u64, Vec<u8>)>,
}

pub const WHY_SUBMIT: u8 = super::WHY_SUBMIT;
pub const WHY_SIGNAL: u8 = super::WHY_SIGNAL;

/// Other data in the pages of descriptor heaps that changed since the last
/// point (`R_HEAP_DATA`): to write raw before `call_seq`, after the point's
/// slots.
#[derive(Clone, Debug)]
pub struct HeapData {
    pub seq: u64,
    pub call_seq: u64,
    pub thread: u32,
    pub window: u32,
    pub frame: u32,
    /// (address in the run, bytes): each run in one heap or in none.
    pub runs: Vec<(u64, Vec<u8>)>,
}

/// Descriptor slots the title changed with its own CPU code since the last
/// point (`R_SLOTS`), decoded: to write through the core before `call_seq`.
#[derive(Clone, Debug)]
pub struct Slots {
    pub seq: u64,
    pub call_seq: u64,
    pub thread: u32,
    pub window: u32,
    pub frame: u32,
    pub slots: Vec<Slot>,
}

/// Title memory the old core put card results into since the last point
/// (`R_CARD`; landings of shader writes, copies back), comes before that
/// point's `R_WRITES`: the pages of `R_WRITES` that overlap these ranges
/// hold what the recorded card wrote. A player whose core produces them
/// itself may leave those parts out.
#[derive(Clone, Debug)]
pub struct CardWrote {
    pub seq: u64,
    pub call_seq: u64,
    pub thread: u32,
    pub window: u32,
    pub frame: u32,
    /// (address, bytes), joined and sorted.
    pub ranges: Vec<(u64, u64)>,
}

/// Upload memory the title wrote since the last point (`R_UPLOAD`): each
/// block whole (as `AllocateUploadX` gave it: `size` bytes from its
/// result), when it changed; write before `call_seq`. `alloc_seq` is the
/// `AllocateUploadX` call that made the block, `address` its result as
/// recorded (the player's core hands out another).
#[derive(Clone, Debug)]
pub struct Uploads {
    pub seq: u64,
    pub call_seq: u64,
    pub thread: u32,
    pub window: u32,
    pub frame: u32,
    /// (alloc_seq, recorded address, bytes).
    pub blocks: Vec<(u64, u64, Vec<u8>)>,
}

/// At a window's start, right after its MARK start (`R_OPEN`): the lists
/// whose calls of the pre-roll (calls flagged `schema::FLAG_PREROLL`, the
/// frame before the window) must be replayed before the window's calls,
/// from the reset at `reset_seq` on: lists open, or closed and not yet
/// submitted. `LIST_INCOMPLETE`: begun before the pre-roll (calls missing).
#[derive(Clone, Debug)]
pub struct OpenLists {
    pub seq: u64,
    pub window: u32,
    /// (list object, state, reset_seq).
    pub lists: Vec<(u64, u8, u64)>,
}

pub use super::{LIST_CLOSED, LIST_INCOMPLETE, LIST_OPEN};

#[derive(Clone, Debug)]
pub enum Record {
    Open(OpenLists),
    Uploads(Uploads),
    CardWrote(CardWrote),
    Call(Call),
    Return(Return),
    Note(NoteRecord),
    Mark(Mark),
    Dirty(Dirty),
    Image(ImageRef),
    Writes(Writes),
    Slots(Slots),
    HeapData(HeapData),
    /// A record type this reader does not know (skipped).
    Unknown(u8),
}

/// Reads `calls.bin` one record at a time.
pub struct Reader {
    pub file: PathBuf,
    pub version: u32,
    /// Method keys as the recorder named them, and this build's schema
    /// method for each (if it knows it).
    pub methods: Vec<(String, Option<&'static Method>)>,
    pub tables: Vec<Table>,
    pub header_bytes: u64,
    pub total_bytes: u64,
    /// Bytes read so far.
    pub pos: u64,
    /// Bytes of a record cut short at the end (the run ended while writing).
    pub truncated: u64,
    rd: std::io::BufReader<std::fs::File>,
    buf: Vec<u8>,
}

/// Opens a capture (its folder or its `calls.bin`) and reads its header.
pub fn open(path: &Path) -> Result<Reader, String> {
    let file = if path.is_dir() { path.join("calls.bin") } else { path.to_owned() };
    use std::io::{Read, Seek};
    let err = |e: std::io::Error| format!("{}: {e}", file.display());
    let mut f = std::fs::File::open(&file).map_err(err)?;
    let total = f.metadata().map_err(err)?.len();
    let mut data = vec![0; total.min(1 << 20) as usize];
    f.read_exact(&mut data).map_err(err)?;
    let mut c = Cursor { b: &data, at: 0 };
    let magic = c.take(8).ok_or("short header")?;
    if magic != &MAGIC[..] && magic != b"VTCAP001" {
        return Err("not a title capture".into());
    }
    let version = c.u32().ok_or("short header")?;
    let n = c.u32().ok_or("short header")? as usize;
    let mut methods = Vec::with_capacity(n);
    for _ in 0..n {
        let len = c.u16().ok_or("short header")? as usize;
        let key = String::from_utf8_lossy(c.take(len).ok_or("short header")?).into_owned();
        let m = schema::by_key(&key);
        methods.push((key, m));
    }
    let nt = c.u32().ok_or("short header")? as usize;
    let mut tables = Vec::with_capacity(nt);
    for _ in 0..nt {
        let len = c.u16().ok_or("short header")? as usize;
        let family = String::from_utf8_lossy(c.take(len).ok_or("short header")?).into_owned();
        let layout = c.u8().ok_or("short header")?;
        let kind = c.u8().ok_or("short header")?;
        tables.push(Table { family, layout, kind });
    }
    let header = c.at as u64;
    f.seek(std::io::SeekFrom::Start(header)).map_err(err)?;
    Ok(Reader {
        file,
        version,
        methods,
        tables,
        header_bytes: header,
        total_bytes: total,
        pos: header,
        truncated: 0,
        rd: std::io::BufReader::with_capacity(16 << 20, f),
        buf: Vec::new(),
    })
}

impl Reader {
    /// The schema method of a call, if this build knows it.
    pub fn method(&self, call: &Call) -> Option<&'static Method> {
        self.methods.get(call.ix as usize).and_then(|m| m.1)
    }

    /// A call's name: its method key, or `family[slot]`.
    pub fn name(&self, call: &Call) -> String {
        match self.methods.get(call.ix as usize) {
            Some(m) => m.0.clone(),
            None => {
                let family = self.tables.get(call.table as usize).map_or("?", |t| t.family.as_str());
                format!("{family}[{}]", call.slot)
            }
        }
    }

    /// The next record with its size in bytes; `None` at the end. `Err`:
    /// a record of a known type that does not parse (the stream goes on).
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<(u64, Result<Record, String>)> {
        use std::io::Read;
        if self.pos >= self.total_bytes {
            return None;
        }
        let mut len = [0u8; 4];
        if self.rd.read_exact(&mut len).is_err() {
            self.truncated = self.total_bytes - self.pos;
            self.pos = self.total_bytes;
            return None;
        }
        let len = u32::from_le_bytes(len);
        self.buf.resize(len as usize, 0);
        if self.rd.read_exact(&mut self.buf).is_err() {
            self.truncated = self.total_bytes - self.pos;
            self.pos = self.total_bytes;
            return None;
        }
        self.pos += 4 + u64::from(len);
        Some((4 + u64::from(len), parse(&self.buf)))
    }
}

fn blobs_of(r: &mut Cursor) -> Option<Vec<(u16, Vec<u8>)>> {
    let n = r.u16()? as usize;
    let mut all = Vec::with_capacity(n);
    for _ in 0..n {
        let tag = r.u16()?;
        let len = r.u32()? as usize;
        all.push((tag, r.take(len)?.to_vec()));
    }
    Some(all)
}

/// Parses one record body (after its length).
pub fn parse(body: &[u8]) -> Result<Record, String> {
    let mut r = Cursor { b: body, at: 0 };
    let kind = r.u8().ok_or("empty record")?;
    let cut = |what: &str| format!("({what} record cut short)");
    match kind {
        R_CALL => (|| {
            let seq = r.u64()?;
            let thread = r.u32()?;
            let table = r.u16()?;
            let slot = r.u16()?;
            let ix = r.u16()?;
            let flags = r.u8()?;
            let nargs = r.u8()? as usize;
            let args: Vec<u64> = (0..nargs).map(|_| r.u64()).collect::<Option<_>>()?;
            let blobs = blobs_of(&mut r)?;
            r.done().then_some(Record::Call(Call { seq, thread, table, slot, ix, flags, args, blobs }))
        })()
        .ok_or_else(|| cut("call")),
        R_RETURN => (|| {
            let seq = r.u64()?;
            let rax = r.u64()?;
            let n = r.u8()? as usize;
            let outs: Vec<(u8, u64)> = (0..n).map(|_| Some((r.u8()?, r.u64()?))).collect::<Option<_>>()?;
            let blobs = blobs_of(&mut r)?;
            r.done().then_some(Record::Return(Return { seq, rax, outs, blobs }))
        })()
        .ok_or_else(|| cut("return")),
        R_NOTE => (|| {
            let seq = r.u64()?;
            let thread = r.u32()?;
            let kind = r.u8()?;
            let (a, b, c, d) = (r.u64()?, r.u64()?, r.u64()?, r.u64()?);
            r.done().then_some(Record::Note(NoteRecord { seq, thread, kind, a, b, c, d }))
        })()
        .ok_or_else(|| cut("note")),
        R_MARK => (|| {
            let seq = r.u64()?;
            let kind = r.u8()?;
            let window = r.u32()?;
            let frame = r.u32()?;
            let core = [r.u64()?, r.u64()?, r.u64()?, r.u64()?];
            let (time_ns, core_frame) = if r.done() { (0, 0) } else { (r.u64()?, r.u64()?) };
            r.done().then_some(Record::Mark(Mark { seq, kind, window, frame, core, time_ns, core_frame }))
        })()
        .ok_or_else(|| cut("marker")),
        R_DIRTY => (|| {
            let seq = r.u64()?;
            let window = r.u32()?;
            let frame = r.u32()?;
            let pages = r.u64()?;
            let parts = r.u64()?;
            r.done().then_some(Record::Dirty(Dirty { seq, window, frame, pages, parts }))
        })()
        .ok_or_else(|| cut("dirty")),
        R_IMAGE => (|| {
            let seq = r.u64()?;
            let window = r.u32()?;
            let bytes = r.u64()?;
            let stall_us = r.u64()?;
            Some(Record::Image(ImageRef { seq, window, bytes, stall_us }))
        })()
        .ok_or_else(|| cut("image")),
        R_WRITES => (|| {
            let seq = r.u64()?;
            let call_seq = r.u64()?;
            let thread = r.u32()?;
            let window = r.u32()?;
            let frame = r.u32()?;
            let why = r.u8()?;
            let n = r.u32()? as usize;
            let mut runs = Vec::with_capacity(n);
            for _ in 0..n {
                let at = r.u64()?;
                let len = r.u32()? as usize;
                runs.push((at, r.take(len)?.to_vec()));
            }
            r.done().then_some(Record::Writes(Writes { seq, call_seq, thread, window, frame, why, runs }))
        })()
        .ok_or_else(|| cut("writes")),
        R_HEAP_DATA => (|| {
            let seq = r.u64()?;
            let call_seq = r.u64()?;
            let thread = r.u32()?;
            let window = r.u32()?;
            let frame = r.u32()?;
            let n = r.u32()? as usize;
            let mut runs = Vec::with_capacity(n);
            for _ in 0..n {
                let at = r.u64()?;
                let len = r.u32()? as usize;
                runs.push((at, r.take(len)?.to_vec()));
            }
            r.done().then_some(Record::HeapData(HeapData { seq, call_seq, thread, window, frame, runs }))
        })()
        .ok_or_else(|| cut("heap data")),
        R_SLOTS => (|| {
            let seq = r.u64()?;
            let call_seq = r.u64()?;
            let thread = r.u32()?;
            let window = r.u32()?;
            let frame = r.u32()?;
            let n = r.u32()? as usize;
            let mut slots = Vec::with_capacity(n);
            let mut at = r.at;
            for _ in 0..n {
                slots.push(Slot::decode(r.b, &mut at)?);
            }
            r.at = at;
            r.done().then_some(Record::Slots(Slots { seq, call_seq, thread, window, frame, slots }))
        })()
        .ok_or_else(|| cut("slots")),
        R_OPEN => (|| {
            let seq = r.u64()?;
            let window = r.u32()?;
            let n = r.u32()? as usize;
            let lists: Vec<(u64, u8, u64)> = (0..n).map(|_| Some((r.u64()?, r.u8()?, r.u64()?))).collect::<Option<_>>()?;
            r.done().then_some(Record::Open(OpenLists { seq, window, lists }))
        })()
        .ok_or_else(|| cut("open lists")),
        R_UPLOAD => (|| {
            let seq = r.u64()?;
            let call_seq = r.u64()?;
            let thread = r.u32()?;
            let window = r.u32()?;
            let frame = r.u32()?;
            let n = r.u32()? as usize;
            let mut blocks = Vec::with_capacity(n);
            for _ in 0..n {
                let alloc_seq = r.u64()?;
                let at = r.u64()?;
                let len = r.u32()? as usize;
                blocks.push((alloc_seq, at, r.take(len)?.to_vec()));
            }
            r.done().then_some(Record::Uploads(Uploads { seq, call_seq, thread, window, frame, blocks }))
        })()
        .ok_or_else(|| cut("upload")),
        R_CARD => (|| {
            let seq = r.u64()?;
            let call_seq = r.u64()?;
            let thread = r.u32()?;
            let window = r.u32()?;
            let frame = r.u32()?;
            let n = r.u32()? as usize;
            let ranges: Vec<(u64, u64)> = (0..n).map(|_| Some((r.u64()?, r.u64()?))).collect::<Option<_>>()?;
            r.done().then_some(Record::CardWrote(CardWrote { seq, call_seq, thread, window, frame, ranges }))
        })()
        .ok_or_else(|| cut("card")),
        other => Ok(Record::Unknown(other)),
    }
}

// ---- The start image (`image-<window>.bin`) ----

pub const IMAGE_MAGIC: &[u8; 8] = super::IMAGE_MAGIC;

/// What the start point was like.
#[derive(Clone, Debug, Default)]
pub struct ImageInfo {
    pub window: u32,
    /// The core's present count the window starts after.
    pub core_frame: u64,
    /// Nanoseconds since the capture began.
    pub time_ns: u64,
    /// Microseconds the title's present thread stood for the image (drain,
    /// settle and the memory walk).
    pub stall_us: u64,
    /// Line drained and card idle when memory was read.
    pub idle: bool,
    /// Drain-and-settle rounds it took.
    pub rounds: u32,
    /// Submissions still queued if not idle.
    pub queued: u64,
}

/// A title reservation as `XMemVirtualAlloc` made it (alive at the start).
#[derive(Clone, Debug)]
pub struct Reservation {
    pub at: u64,
    pub len: u64,
    /// The title's own arguments.
    pub kind: u32,
    pub protect: u32,
    pub flags: u64,
    /// A 64 KiB-page pool reservation (a placeholder: views come later).
    pub placeholder: bool,
}

/// A range of a reservation found committed at the start (host protection).
#[derive(Clone, Debug)]
pub struct Committed {
    pub at: u64,
    pub len: u64,
    pub protect: u32,
}

/// A physical-page section (`XMemAllocatePhysicalPages`): the OS layer's
/// handle number (an id) and its size.
#[derive(Clone, Debug)]
pub struct Section {
    pub id: u64,
    pub bytes: u64,
}

/// A page mapping alive at the start: `[at, at + len)` shows `section` from
/// byte `offset` on.
#[derive(Clone, Debug)]
pub struct View {
    pub at: u64,
    pub len: u64,
    pub section: u64,
    pub offset: u64,
}

/// A descriptor heap alive at the start.
#[derive(Clone, Debug)]
pub struct Heap {
    pub object: u64,
    /// D3D12 heap type (0 views, 1 samplers, 2 render targets, 3 depth).
    pub kind: u32,
    pub count: u32,
    pub flags: u32,
    /// Bytes between slots in the old core.
    pub increment: u32,
    /// The first slot's CPU handle (an address).
    pub start: u64,
}

#[derive(Clone, Debug)]
pub struct Fence {
    pub object: u64,
    /// Where its value lives (what `GetGPUAddressX` gave).
    pub address: u64,
    pub value: u64,
}

/// A resource or memory heap alive at the start: object, GPU address,
/// bytes of memory the core gave it (0: placed or at the title's address).
#[derive(Clone, Debug)]
pub struct Object {
    pub object: u64,
    /// `OBJ_RESOURCE`, `OBJ_HEAP`.
    pub kind: u8,
    pub address: u64,
    pub bytes: u64,
}

pub const OBJ_RESOURCE: u8 = 1;
pub const OBJ_HEAP: u8 = 2;

/// Where a memory chunk came from.
pub const ORIGIN_RESERVATION: u8 = 0;
pub const ORIGIN_OBJECT: u8 = 1;
pub const ORIGIN_VIEW: u8 = 2;
/// Milestone 3: bytes of a buffer the card wrote, from the old core's host
/// copy, where they differ from title memory. Comes after the other memory
/// chunks and overrides them.
pub const ORIGIN_FLUSH: u8 = 3;

/// One subresource of a flushed texture, stored linear (rows packed).
#[derive(Clone, Debug)]
pub struct TextureSub {
    /// The title's mip level (the host copy's level + its base), array
    /// slice, plane.
    pub level: u32,
    pub slice: u32,
    pub plane: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    /// Bytes per row as stored, and rows per depth slice (block rows for
    /// compressed formats).
    pub row_bytes: u32,
    pub rows: u32,
    pub bytes: u64,
    offset: u64,
}

/// Milestone 3: a texture the card writes (render target, depth or
/// unordered access: the old core never fills it from title memory), its
/// host copy's texels at the start point (`C_TEXTURES`).
#[derive(Clone, Debug)]
pub struct Texture {
    /// The title's resource object (as in the journal).
    pub object: u64,
    /// The title's format and the host copy's (DXGI numbers).
    pub format: u32,
    pub host_format: u32,
    /// D3D12 dimension (2 = 1D, 3 = 2D, 4 = 3D), host copy's size.
    pub dimension: u32,
    pub width: u64,
    pub height: u32,
    pub depth_or_array: u32,
    pub mips: u32,
    /// The title level the host copy's level 0 is.
    pub base: u32,
    pub subs: Vec<TextureSub>,
}

/// A run of title memory in the image: `pages` 4 KiB pages from `at`; the
/// pages that are not zero are stored ([`Image::chunk_runs`]).
#[derive(Clone, Debug)]
pub struct Chunk {
    pub at: u64,
    pub pages: u32,
    pub origin: u8,
    pub stored: u32,
    bitmap: Vec<u8>,
    offset: u64,
}

impl Chunk {
    pub fn page_stored(&self, k: usize) -> bool {
        self.bitmap.get(k / 8).is_some_and(|b| b >> (k % 8) & 1 != 0)
    }
}

/// A range the recorder could not read (unreadable protection, gone).
#[derive(Clone, Debug)]
pub struct Skipped {
    pub at: u64,
    pub len: u64,
    pub reason: u32,
}

/// The start image of a window.
#[derive(Clone, Debug, Default)]
pub struct Image {
    pub file: PathBuf,
    pub info: ImageInfo,
    pub reservations: Vec<Reservation>,
    pub committed: Vec<Committed>,
    pub sections: Vec<Section>,
    pub views: Vec<View>,
    pub heaps: Vec<Heap>,
    pub slots: Vec<Slot>,
    /// Other data in the heaps' pages (`C_HEAP_DATA`): (address in the
    /// run, bytes), to write raw after the slots. `None`: a capture from
    /// before the chunk (its heap pages hold descriptors only).
    pub heap_data: Option<Vec<(u64, Vec<u8>)>>,
    pub fences: Vec<Fence>,
    pub objects: Vec<Object>,
    pub chunks: Vec<Chunk>,
    pub skipped: Vec<Skipped>,
    /// Milestone 3: flushed textures (bytes read with [`Image::texture_sub`]).
    pub textures: Vec<Texture>,
    /// Chunk tags this reader does not know (skipped).
    pub unknown_chunks: Vec<u32>,
}

/// Image chunk tags.
pub const C_END: u32 = 0;
pub const C_INFO: u32 = 1;
pub const C_RESERVATIONS: u32 = 2;
pub const C_SECTIONS: u32 = 3;
pub const C_VIEWS: u32 = 4;
pub const C_MEMORY: u32 = 5;
pub const C_COMMITTED: u32 = 6;
pub const C_HEAPS: u32 = 7;
pub const C_SLOTS: u32 = 8;
pub const C_FENCES: u32 = 9;
pub const C_OBJECTS: u32 = 10;
pub const C_SKIPPED: u32 = 11;
pub const C_TEXTURE: u32 = 12;
pub const C_HEAP_DATA: u32 = 13;

/// Reads the start image of window `window` of the capture in `dir` (its
/// folder or `calls.bin`): everything but the memory bytes, which
/// [`Image::chunk_runs`] reads.
pub fn image(dir: &Path, window: u32) -> Result<Image, String> {
    let dir = if dir.is_dir() { dir.to_owned() } else { dir.parent().map(Path::to_owned).unwrap_or_default() };
    let file = dir.join(format!("image-{window}.bin"));
    use std::io::{Read, Seek, SeekFrom};
    let err = |e: std::io::Error| format!("{}: {e}", file.display());
    let mut f = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(&file).map_err(err)?);
    let mut head = [0u8; 12];
    f.read_exact(&mut head).map_err(err)?;
    if &head[..8] != IMAGE_MAGIC {
        return Err(format!("{}: not a start image", file.display()));
    }
    let mut img = Image { file: file.clone(), ..Default::default() };
    let mut pos = 12u64;
    loop {
        let mut h = [0u8; 12];
        f.read_exact(&mut h).map_err(|e| format!("{}: cut short ({e})", file.display()))?;
        pos += 12;
        let tag = u32::from_le_bytes(h[..4].try_into().unwrap());
        let len = u64::from_le_bytes(h[4..].try_into().unwrap());
        if tag == C_END {
            break;
        }
        if tag == C_TEXTURE {
            // Header and subresource table; the texels stay on disk.
            let mut fixed = [0u8; 48];
            f.read_exact(&mut fixed).map_err(err)?;
            let w = |k: usize| u32::from_le_bytes(fixed[k..k + 4].try_into().unwrap());
            let object = u64::from_le_bytes(fixed[..8].try_into().unwrap());
            let width = u64::from_le_bytes(fixed[20..28].try_into().unwrap());
            let nsub = w(44) as usize;
            let mut table = vec![0u8; nsub * 44];
            f.read_exact(&mut table).map_err(err)?;
            let mut offset = pos + 48 + table.len() as u64;
            let mut subs = Vec::with_capacity(nsub);
            for e in table.chunks_exact(44) {
                let v = |k: usize| u32::from_le_bytes(e[k..k + 4].try_into().unwrap());
                let bytes = u64::from_le_bytes(e[36..44].try_into().unwrap());
                subs.push(TextureSub {
                    level: v(0),
                    slice: v(4),
                    plane: v(8),
                    width: v(12),
                    height: v(16),
                    depth: v(20),
                    row_bytes: v(24),
                    rows: v(28),
                    bytes,
                    offset,
                });
                offset += bytes;
                let _ = v(32);
            }
            if offset != pos + len {
                return Err(format!("{}: texture chunk of the wrong size", file.display()));
            }
            img.textures.push(Texture {
                object,
                format: w(8),
                host_format: w(12),
                dimension: w(16),
                width,
                height: w(28),
                depth_or_array: w(32),
                mips: w(36),
                base: w(40),
                subs,
            });
            f.seek(SeekFrom::Start(pos + len)).map_err(err)?;
            pos += len;
            continue;
        }
        if tag == C_MEMORY {
            // Header and bitmap only; the bytes stay on disk.
            let mut mh = [0u8; 13];
            f.read_exact(&mut mh).map_err(err)?;
            let at = u64::from_le_bytes(mh[..8].try_into().unwrap());
            let pages = u32::from_le_bytes(mh[8..12].try_into().unwrap());
            let origin = mh[12];
            let mut bitmap = vec![0u8; (pages as usize).div_ceil(8)];
            f.read_exact(&mut bitmap).map_err(err)?;
            let stored = bitmap.iter().map(|b| b.count_ones()).sum::<u32>();
            let offset = pos + 13 + bitmap.len() as u64;
            if offset + u64::from(stored) * 4096 != pos + len {
                return Err(format!("{}: memory chunk at {at:#x} of the wrong size", file.display()));
            }
            img.chunks.push(Chunk { at, pages, origin, stored, bitmap, offset });
            f.seek(SeekFrom::Start(pos + len)).map_err(err)?;
            pos += len;
            continue;
        }
        let mut b = vec![0u8; len as usize];
        f.read_exact(&mut b).map_err(err)?;
        pos += len;
        let mut c = Cursor { b: &b, at: 0 };
        let bad = || format!("{}: chunk {tag} does not parse", file.display());
        match tag {
            C_INFO => {
                img.info = (|| {
                    Some(ImageInfo {
                        window: c.u32()?,
                        core_frame: c.u64()?,
                        time_ns: c.u64()?,
                        stall_us: c.u64()?,
                        idle: c.u8()? != 0,
                        rounds: c.u32()?,
                        queued: c.u64()?,
                    })
                })()
                .ok_or_else(bad)?
            }
            C_RESERVATIONS => {
                let n = c.u32().ok_or_else(bad)?;
                for _ in 0..n {
                    img.reservations.push(
                        (|| {
                            Some(Reservation {
                                at: c.u64()?,
                                len: c.u64()?,
                                kind: c.u32()?,
                                protect: c.u32()?,
                                flags: c.u64()?,
                                placeholder: c.u8()? != 0,
                            })
                        })()
                        .ok_or_else(bad)?,
                    );
                }
            }
            C_COMMITTED => {
                let n = c.u32().ok_or_else(bad)?;
                for _ in 0..n {
                    img.committed
                        .push((|| Some(Committed { at: c.u64()?, len: c.u64()?, protect: c.u32()? }))().ok_or_else(bad)?);
                }
            }
            C_SECTIONS => {
                let n = c.u32().ok_or_else(bad)?;
                for _ in 0..n {
                    img.sections.push((|| Some(Section { id: c.u64()?, bytes: c.u64()? }))().ok_or_else(bad)?);
                }
            }
            C_VIEWS => {
                let n = c.u32().ok_or_else(bad)?;
                for _ in 0..n {
                    img.views.push(
                        (|| Some(View { at: c.u64()?, len: c.u64()?, section: c.u64()?, offset: c.u64()? }))()
                            .ok_or_else(bad)?,
                    );
                }
            }
            C_HEAPS => {
                let n = c.u32().ok_or_else(bad)?;
                for _ in 0..n {
                    img.heaps.push(
                        (|| {
                            Some(Heap {
                                object: c.u64()?,
                                kind: c.u32()?,
                                count: c.u32()?,
                                flags: c.u32()?,
                                increment: c.u32()?,
                                start: c.u64()?,
                            })
                        })()
                        .ok_or_else(bad)?,
                    );
                }
            }
            C_SLOTS => {
                let n = c.u32().ok_or_else(bad)?;
                let mut at = c.at;
                for _ in 0..n {
                    img.slots.push(Slot::decode(&b, &mut at).ok_or_else(bad)?);
                }
            }
            C_FENCES => {
                let n = c.u32().ok_or_else(bad)?;
                for _ in 0..n {
                    img.fences
                        .push((|| Some(Fence { object: c.u64()?, address: c.u64()?, value: c.u64()? }))().ok_or_else(bad)?);
                }
            }
            C_OBJECTS => {
                let n = c.u32().ok_or_else(bad)?;
                for _ in 0..n {
                    img.objects.push(
                        (|| Some(Object { object: c.u64()?, kind: c.u8()?, address: c.u64()?, bytes: c.u64()? }))()
                            .ok_or_else(bad)?,
                    );
                }
            }
            C_SKIPPED => {
                let n = c.u32().ok_or_else(bad)?;
                for _ in 0..n {
                    img.skipped
                        .push((|| Some(Skipped { at: c.u64()?, len: c.u64()?, reason: c.u32()? }))().ok_or_else(bad)?);
                }
            }
            C_HEAP_DATA => {
                let n = c.u32().ok_or_else(bad)?;
                let mut runs = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    runs.push(
                        (|| {
                            let at = c.u64()?;
                            let len = c.u32()? as usize;
                            Some((at, c.take(len)?.to_vec()))
                        })()
                        .ok_or_else(bad)?,
                    );
                }
                img.heap_data = Some(runs);
            }
            other => img.unknown_chunks.push(other),
        }
    }
    Ok(img)
}

impl Image {
    /// The texels of subresource `s` of flushed texture `t`, rows packed.
    pub fn texture_sub(&self, t: usize, s: usize) -> Result<Vec<u8>, String> {
        use std::io::{Read, Seek, SeekFrom};
        let sub = &self.textures[t].subs[s];
        let err = |e: std::io::Error| format!("{}: {e}", self.file.display());
        let mut f = std::fs::File::open(&self.file).map_err(err)?;
        f.seek(SeekFrom::Start(sub.offset)).map_err(err)?;
        let mut data = vec![0u8; sub.bytes as usize];
        f.read_exact(&mut data).map_err(err)?;
        Ok(data)
    }

    /// Bytes of memory stored (pages not zero).
    pub fn stored_bytes(&self) -> u64 {
        self.chunks.iter().map(|c| u64::from(c.stored) * 4096).sum()
    }

    /// Bytes of memory the chunks span (zero pages too).
    pub fn spanned_bytes(&self) -> u64 {
        self.chunks.iter().map(|c| u64::from(c.pages) * 4096).sum()
    }

    /// The stored pages of chunk `i` as runs (address, bytes); pages not
    /// stored are zero.
    pub fn chunk_runs(&self, i: usize) -> Result<Vec<(u64, Vec<u8>)>, String> {
        use std::io::{Read, Seek, SeekFrom};
        let c = &self.chunks[i];
        let err = |e: std::io::Error| format!("{}: {e}", self.file.display());
        let mut f = std::fs::File::open(&self.file).map_err(err)?;
        f.seek(SeekFrom::Start(c.offset)).map_err(err)?;
        let mut data = vec![0u8; c.stored as usize * 4096];
        f.read_exact(&mut data).map_err(err)?;
        let mut runs: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut from = 0usize;
        let mut k = 0usize;
        while k < c.pages as usize {
            if !c.page_stored(k) {
                k += 1;
                continue;
            }
            let start = k;
            while k < c.pages as usize && c.page_stored(k) {
                k += 1;
            }
            let n = (k - start) * 4096;
            runs.push((c.at + start as u64 * 4096, data[from..from + n].to_vec()));
            from += n;
        }
        Ok(runs)
    }
}

// ---- Reference pictures ----

/// A present of the window as the title run showed it
/// (`reference/presents.tsv`).
#[derive(Clone, Debug)]
pub struct Reference {
    /// 1-based in the window.
    pub n: u32,
    /// The core's present count.
    pub frame: u64,
    pub width: u32,
    pub height: u32,
    /// DXGI format number of the read-back pixels.
    pub format: u32,
    /// Hex of the hash over the read-back pixels, rows packed
    /// (`width * bytes per pixel` each, no pitch padding).
    pub hash: String,
}

/// The hash algorithm of `presents.tsv`.
pub const REFERENCE_HASH: &str = "blake3";

/// Reads `reference/presents.tsv` of the capture in `dir`.
pub fn references(dir: &Path) -> Result<Vec<Reference>, String> {
    let path = dir.join("reference").join("presents.tsv");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.starts_with('#') || line.starts_with("n\t") || line.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 6 {
            return Err(format!("{}: short line {line:?}", path.display()));
        }
        let num = |s: &str| s.parse::<u64>().map_err(|e| format!("{}: {e}", path.display()));
        out.push(Reference {
            n: num(f[0])? as u32,
            frame: num(f[1])?,
            width: num(f[2])? as u32,
            height: num(f[3])? as u32,
            format: num(f[4])? as u32,
            hash: f[5].to_owned(),
        });
    }
    Ok(out)
}

// ---- The dry read ----

/// What a dry read found.
pub struct Dry {
    pub text: String,
    /// Calls (and records) that could not be read.
    pub unread: u64,
    /// Descriptor slots of unknown encoding (image and window).
    pub unknown_slots: u64,
}

/// A frame of a window.
#[derive(Default)]
struct Frame {
    calls: u64,
    list_calls: u64,
    bytes: u64,
    submissions: u64,
    dirty_pages: u64,
    dirty_parts: u64,
    writes: u64,
    write_bytes: u64,
    card_bytes: u64,
    upload_bytes: u64,
    upload_blocks: u64,
    slots: u64,
    heap_data_bytes: u64,
    core: [u64; 4],
    time_ns: u64,
}

/// Reads the capture in `path` (its folder or `calls.bin`).
pub fn dry(path: &Path) -> Result<Dry, String> {
    let mut rd = open(path)?;
    let dir = rd.file.parent().map(Path::to_owned).unwrap_or_default();
    let mut unread: BTreeMap<String, u64> = BTreeMap::new();
    let mut unread_total = 0u64;
    let mut journal: HashMap<String, u64> = HashMap::new();
    let mut window_methods: HashMap<String, u64> = HashMap::new();
    let mut notes = [0u64; 16];
    let mut pending: HashSet<u64> = HashSet::new();
    let mut orphans = 0u64;
    let (mut calls, mut returns, mut records) = (0u64, 0u64, 0u64);
    let mut journal_bytes = 0u64;
    let mut unknown_views = 0u64;
    let mut unknown_slots = 0u64;
    let mut windows: BTreeMap<u32, (Vec<Frame>, [u64; 4], u64)> = BTreeMap::new();
    let mut images: Vec<ImageRef> = Vec::new();
    let mut current: Option<(u32, Frame)> = None;
    let mut threads: HashSet<u32> = HashSet::new();
    let mut last_seq = 0u64;
    let mut order_breaks = 0u64;
    let mut first_time = None::<u64>;
    let mut open_lists: Vec<(u32, usize, usize)> = Vec::new();
    let mut preroll_calls = 0u64;

    while let Some((size, rec)) = rd.next() {
        records += 1;
        let rec = match rec {
            Ok(r) => r,
            Err(e) => {
                unread_total += 1;
                *unread.entry(e).or_default() += 1;
                journal_bytes += size;
                continue;
            }
        };
        let mut in_window = false;
        let is_return = matches!(rec, Record::Return(_));
        match rec {
            Record::Call(call) => {
                calls += 1;
                threads.insert(call.thread);
                if call.seq <= last_seq {
                    order_breaks += 1;
                }
                last_seq = call.seq;
                pending.insert(call.seq);
                in_window = call.in_window();
                if call.flags & schema::FLAG_PREROLL != 0 {
                    preroll_calls += 1;
                }
                let name = rd.name(&call);
                let family = rd.tables.get(call.table as usize).map_or("?", |t| t.family.as_str()).to_owned();
                if in_window {
                    *window_methods.entry(name.clone()).or_default() += 1;
                    if let Some((_, f)) = current.as_mut() {
                        f.calls += 1;
                        if rd.tables.get(call.table as usize).is_some_and(|t| t.kind == crate::object::LIST as u8) {
                            f.list_calls += 1;
                        }
                    }
                } else {
                    *journal.entry(name.clone()).or_default() += 1;
                }
                let flags = call.flags;
                let result = match rd.method(&call) {
                    _ if flags & schema::FLAG_MISSING != 0 => {
                        Err(format!("{family}[{}]: a slot the core has not written", call.slot))
                    }
                    _ if flags & schema::FLAG_NO_SCHEMA != 0 => {
                        Err(format!("{family}[{}]: a method of the core without a schema", call.slot))
                    }
                    None => Err(format!("{name}: not in this build's schema")),
                    Some(m) => {
                        let all = call.blobs.iter().map(|(t, b)| (*t, b.as_slice())).collect();
                        let mut blobs = Blobs { all, next: 0, flags, unknown_views: 0 };
                        let r = check(m, &call.args, &mut blobs).map_err(|e| format!("{}: {e}", m.key()));
                        unknown_views += blobs.unknown_views;
                        r.and_then(|()| {
                            if flags & schema::FLAG_STREAM_UNKNOWN != 0 {
                                Err(format!("{}: pipeline subobject or barrier group of unknown size", m.key()))
                            } else if flags & schema::FLAG_VIEW_UNKNOWN != 0 {
                                Err(format!("{}: a render target or depth view not known", m.key()))
                            } else {
                                Ok(())
                            }
                        })
                    }
                };
                if let Err(reason) = result {
                    unread_total += 1;
                    *unread.entry(reason).or_default() += 1;
                }
            }
            Record::Return(ret) => {
                returns += 1;
                if !pending.remove(&ret.seq) {
                    orphans += 1;
                }
            }
            Record::Note(n) => notes[(n.kind as usize).min(15)] += 1,
            Record::Mark(m) => {
                first_time.get_or_insert(m.time_ns);
                match m.kind {
                    MARK_START => {
                        windows.insert(m.window, (Vec::new(), m.core, m.time_ns));
                        current = Some((m.window, Frame::default()));
                    }
                    MARK_PRESENT => {
                        if let Some((w, mut f)) = current.take() {
                            f.core = m.core;
                            f.time_ns = m.time_ns;
                            f.bytes += size;
                            windows.entry(w).or_default().0.push(f);
                            current = Some((w, Frame::default()));
                        }
                    }
                    MARK_END => current = None,
                    _ => {}
                }
                continue;
            }
            Record::Dirty(d) => {
                if let Some((_, f)) = current.as_mut() {
                    f.submissions += 1;
                    f.dirty_pages += d.pages;
                    f.dirty_parts += d.parts;
                }
                in_window = true;
            }
            Record::Image(i) => {
                images.push(i);
                in_window = true;
            }
            Record::Writes(w) => {
                if let Some((_, f)) = current.as_mut() {
                    f.writes += 1;
                    f.write_bytes += w.runs.iter().map(|r| r.1.len() as u64).sum::<u64>();
                }
                in_window = true;
            }
            Record::Open(o) => {
                let inc = o.lists.iter().filter(|l| l.1 == LIST_INCOMPLETE).count();
                open_lists.push((o.window, o.lists.len(), inc));
                in_window = true;
            }
            Record::Uploads(u) => {
                if let Some((_, f)) = current.as_mut() {
                    f.upload_blocks += u.blocks.len() as u64;
                    f.upload_bytes += u.blocks.iter().map(|b| b.2.len() as u64).sum::<u64>();
                }
                in_window = true;
            }
            Record::CardWrote(c) => {
                if let Some((_, f)) = current.as_mut() {
                    f.card_bytes += c.ranges.iter().map(|r| r.1).sum::<u64>();
                }
                in_window = true;
            }
            Record::Slots(s) => {
                let unknown = s.slots.iter().filter(|s| matches!(s.view, SlotView::Unknown(_))).count() as u64;
                unknown_slots += unknown;
                if let Some((_, f)) = current.as_mut() {
                    f.slots += s.slots.len() as u64;
                }
                in_window = true;
            }
            Record::HeapData(d) => {
                if let Some((_, f)) = current.as_mut() {
                    f.heap_data_bytes += d.runs.iter().map(|r| r.1.len() as u64).sum::<u64>();
                }
                in_window = true;
            }
            Record::Unknown(t) => {
                *unread.entry(format!("(record of unknown type {t})")).or_default() += 1;
            }
        }
        match current.as_mut() {
            Some((_, f)) if in_window || is_return => f.bytes += size,
            _ if in_window => {}
            _ => journal_bytes += size,
        }
    }

    let mut t = String::new();
    let _ = writeln!(
        t,
        "title capture {} (format {}): {:.1} MB, {records} records",
        rd.file.display(),
        rd.version,
        rd.total_bytes as f64 / 1e6
    );
    let _ = writeln!(
        t,
        "header {} bytes: {} methods ({} known to this build), {} tables",
        rd.header_bytes,
        rd.methods.len(),
        rd.methods.iter().filter(|m| m.1.is_some()).count(),
        rd.tables.len()
    );
    if rd.truncated > 0 {
        let _ = writeln!(t, "the last {} bytes are a record cut short (the run ended while writing): left out", rd.truncated);
    }
    let _ = writeln!(
        t,
        "calls {calls}, returns {returns} ({} calls without one: deferred, or in flight at the end; {orphans} returns without a call), threads {}, sequence breaks {order_breaks}",
        pending.len(),
        threads.len()
    );
    let journal_secs = windows.values().next().map(|w| w.2).or(first_time).unwrap_or(0) as f64 / 1e9;
    let _ = write!(t, "journal (outside windows): {:.1} MB", journal_bytes as f64 / 1e6);
    if journal_secs > 0.0 {
        let _ = write!(t, " ({:.2} MB/s up to the first window at {journal_secs:.1} s)", journal_bytes as f64 / 1e6 / journal_secs);
    }
    let _ = writeln!(t);
    let mut j: Vec<_> = journal.into_iter().collect();
    j.sort_by(|a, b| b.1.cmp(&a.1));
    for (name, n) in j.iter().take(25) {
        let _ = writeln!(t, "  {n:10}  {name}");
    }
    if j.len() > 25 {
        let _ = writeln!(t, "  ... {} more methods", j.len() - 25);
    }
    let _ = write!(t, "title memory notifications:");
    for (k, n) in notes.iter().enumerate().skip(1) {
        if *n > 0 {
            let _ = write!(t, " {} {n};", NOTE_NAMES.get(k).copied().unwrap_or("?"));
        }
    }
    let _ = writeln!(t);
    for i in &images {
        let _ = writeln!(t, "start image of window {}: {:.1} MB file, stall {:.1} ms", i.window, i.bytes as f64 / 1e6, i.stall_us as f64 / 1e3);
        match image(&dir, i.window) {
            Ok(img) => {
                let _ = writeln!(
                    t,
                    "  idle {} (rounds {}, queued {}), core frame {}; {} reservations ({} pool), {} committed ranges, {} sections, {} views",
                    img.info.idle,
                    img.info.rounds,
                    img.info.queued,
                    img.info.core_frame,
                    img.reservations.len(),
                    img.reservations.iter().filter(|r| r.placeholder).count(),
                    img.committed.len(),
                    img.sections.len(),
                    img.views.len()
                );
                for (origin, name) in [
                    (ORIGIN_RESERVATION, "reservations"),
                    (ORIGIN_OBJECT, "resource/heap memory"),
                    (ORIGIN_VIEW, "page mappings"),
                    (ORIGIN_FLUSH, "buffers the card wrote (flush)"),
                ] {
                    let cs: Vec<&Chunk> = img.chunks.iter().filter(|c| c.origin == origin).collect();
                    let span: u64 = cs.iter().map(|c| u64::from(c.pages) * 4096).sum();
                    let stored: u64 = cs.iter().map(|c| u64::from(c.stored) * 4096).sum();
                    let _ = writeln!(t, "  memory from {name}: {} chunks, {:.1} MB spanned, {:.1} MB stored (not zero)", cs.len(), span as f64 / 1e6, stored as f64 / 1e6);
                }
                let mut kinds: BTreeMap<&str, u64> = BTreeMap::new();
                for s in &img.slots {
                    let k = match s.view {
                        SlotView::Empty => "empty",
                        SlotView::Constant { .. } => "constant",
                        SlotView::Shader { .. } => "shader",
                        SlotView::Unordered { .. } => "unordered",
                        SlotView::Sampler(_) => "sampler",
                        SlotView::ConsoleSampler(_) => "console sampler",
                        SlotView::Placed { .. } => "placed",
                        SlotView::RenderTarget { .. } => "render target",
                        SlotView::DepthStencil { .. } => "depth",
                        SlotView::Stale { .. } => "stale",
                        SlotView::Null(_) => "null (no record)",
                        SlotView::Unknown(_) => "UNKNOWN",
                    };
                    *kinds.entry(k).or_default() += 1;
                }
                let unknown = kinds.get("UNKNOWN").copied().unwrap_or(0);
                unknown_slots += unknown;
                let heap_slots: u64 = img.heaps.iter().map(|h| u64::from(h.count)).sum();
                let _ = writeln!(
                    t,
                    "  descriptor heaps {} ({heap_slots} slots); slots written {}: {}",
                    img.heaps.len(),
                    img.slots.len(),
                    kinds.iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(", ")
                );
                match &img.heap_data {
                    Some(d) => {
                        let _ = writeln!(
                            t,
                            "  other data in heap pages: {} runs, {:.1} KB",
                            d.len(),
                            d.iter().map(|r| r.1.len() as u64).sum::<u64>() as f64 / 1e3
                        );
                    }
                    None => {
                        let _ = writeln!(t, "  other data in heap pages: not in this capture (older recorder)");
                    }
                }
                let _ = writeln!(t, "  fences {}, resources/heaps {}, unreadable ranges {}", img.fences.len(), img.objects.len(), img.skipped.len());
                let tex_bytes: u64 = img.textures.iter().flat_map(|x| x.subs.iter()).map(|s| s.bytes).sum();
                let _ = writeln!(
                    t,
                    "  textures the card wrote (flush): {}, {} subresources, {:.1} MB",
                    img.textures.len(),
                    img.textures.iter().map(|x| x.subs.len()).sum::<usize>(),
                    tex_bytes as f64 / 1e6
                );
                for s in img.skipped.iter().take(10) {
                    let _ = writeln!(t, "    unreadable: {:.1} MB, reason {}", s.len as f64 / 1e6, s.reason);
                }
                if !img.unknown_chunks.is_empty() {
                    let _ = writeln!(t, "  chunks this reader does not know: {:?}", img.unknown_chunks);
                }
            }
            Err(e) => {
                unread_total += 1;
                *unread.entry(format!("start image: {e}")).or_default() += 1;
            }
        }
    }
    for (w, (frames, start, start_ns)) in &windows {
        let _ = writeln!(t, "window {w}: {} frames", frames.len());
        let _ = writeln!(
            t,
            "  frame      calls  list-calls  core-recorded  core-translated   MB  submissions  dirty-64K  dirty-4K  write-points  cpu-write-MB  card-wrote-MB  upload-blocks/KB  slots-changed  heap-data-KB  ms"
        );
        let mut last = *start;
        let mut last_ns = *start_ns;
        for (k, f) in frames.iter().enumerate() {
            let delta = |i: usize, g: usize| {
                if f.core[g] != last[g] || f.core[i] < last[i] {
                    "reset".to_owned()
                } else {
                    (f.core[i] - last[i]).to_string()
                }
            };
            let _ = writeln!(
                t,
                "  {:5} {:10} {:11} {:>14} {:>16} {:5.1} {:12} {:10} {:9} {:13} {:13.1} {:14.1} {:>16} {:14} {:13.1} {:5.1}",
                k + 1,
                f.calls,
                f.list_calls,
                delta(0, 2),
                delta(1, 3),
                f.bytes as f64 / 1e6,
                f.submissions,
                f.dirty_pages,
                f.dirty_parts,
                f.writes,
                f.write_bytes as f64 / 1e6,
                f.card_bytes as f64 / 1e6,
                format!("{}/{:.1}", f.upload_blocks, f.upload_bytes as f64 / 1e3),
                f.slots,
                f.heap_data_bytes as f64 / 1e3,
                f.time_ns.saturating_sub(last_ns) as f64 / 1e6
            );
            last = f.core;
            last_ns = f.time_ns;
        }
    }
    if !window_methods.is_empty() {
        let mut wm: Vec<_> = window_methods.into_iter().collect();
        wm.sort_by(|a, b| b.1.cmp(&a.1));
        let _ = writeln!(t, "calls by method in windows ({} methods):", wm.len());
        for (name, n) in &wm {
            let _ = writeln!(t, "  {n:10}  {name}");
        }
    }
    match references(&dir) {
        Ok(refs) => {
            let _ = writeln!(t, "reference presents: {}", refs.len());
            for r in &refs {
                let png = dir.join("reference").join(format!("present-{:04}.png", r.n));
                let _ = writeln!(t, "  {} frame {} {}x{} format {} png {}", r.n, r.frame, r.width, r.height, r.format, if png.exists() { "yes" } else { "no" });
            }
        }
        Err(_) => {
            let _ = writeln!(t, "reference presents: none");
        }
    }
    let _ = writeln!(t, "pre-roll calls: {preroll_calls}");
    for (w, n, inc) in &open_lists {
        let _ = writeln!(t, "window {w}: {n} lists to replay from the pre-roll ({inc} begun before it: incomplete)");
    }
    let _ = writeln!(t, "render target / depth views not known: {unknown_views}");
    let _ = writeln!(t, "descriptor slots of unknown encoding: {unknown_slots}");
    let _ = writeln!(t, "unread records: {unread_total}");
    for (reason, n) in &unread {
        let _ = writeln!(t, "  {n:10}  {reason}");
    }
    Ok(Dry { text: t, unread: unread_total, unknown_slots })
}
