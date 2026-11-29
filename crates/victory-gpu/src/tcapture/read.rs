//! Reading a title-side capture back (`victory tplay --dry`): every record
//! parsed against [`super::schema`], every call that cannot be read named,
//! and per-frame call counts.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use super::schema::{self, A, Method, Nested, St};
use super::{MAGIC, MARK_END, MARK_PRESENT, MARK_START, NOTE_NAMES, R_CALL, R_DIRTY, R_MARK, R_NOTE, R_RETURN};

/// What a dry read found.
pub struct Dry {
    pub text: String,
    /// Calls that could not be read.
    pub unread: u64,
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
    core: [u64; 4],
}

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

/// Reads the capture in `path` (its folder or `calls.bin`).
pub fn dry(path: &Path) -> Result<Dry, String> {
    let file = if path.is_dir() { path.join("calls.bin") } else { path.to_owned() };
    use std::io::{Read, Seek};
    let err = |e: std::io::Error| format!("{}: {e}", file.display());
    let mut f = std::fs::File::open(&file).map_err(err)?;
    let total = f.metadata().map_err(err)?.len();
    // The header is a few kilobytes; records are read one at a time.
    let mut data = vec![0; total.min(1 << 20) as usize];
    f.read_exact(&mut data).map_err(err)?;
    let mut c = Cursor { b: &data, at: 0 };
    if c.take(8) != Some(&MAGIC[..]) {
        return Err("not a title capture".into());
    }
    let version = c.u32().ok_or("short header")?;
    let n = c.u32().ok_or("short header")? as usize;
    let mut methods: Vec<(String, Option<&'static Method>)> = Vec::with_capacity(n);
    for _ in 0..n {
        let len = c.u16().ok_or("short header")? as usize;
        let key = String::from_utf8_lossy(c.take(len).ok_or("short header")?).into_owned();
        let m = schema::by_key(&key);
        methods.push((key, m));
    }
    let nt = c.u32().ok_or("short header")? as usize;
    let mut tables: Vec<(String, u8, u8)> = Vec::with_capacity(nt);
    for _ in 0..nt {
        let len = c.u16().ok_or("short header")? as usize;
        let family = String::from_utf8_lossy(c.take(len).ok_or("short header")?).into_owned();
        let layout = c.u8().ok_or("short header")?;
        let kind = c.u8().ok_or("short header")?;
        tables.push((family, layout, kind));
    }
    let header = c.at;

    let mut unread: BTreeMap<String, u64> = BTreeMap::new();
    let mut unread_total = 0u64;
    let mut journal: HashMap<String, u64> = HashMap::new();
    let mut window_methods: HashMap<String, u64> = HashMap::new();
    let mut notes = [0u64; 12];
    let mut pending: HashSet<u64> = HashSet::new();
    let mut orphans = 0u64;
    let (mut calls, mut returns, mut records) = (0u64, 0u64, 0u64);
    let mut journal_bytes = 0u64;
    let mut unknown_views = 0u64;
    // Windows: frames, the core counters at the window's start.
    let mut windows: BTreeMap<u32, (Vec<Frame>, [u64; 4])> = BTreeMap::new();
    let mut current: Option<(u32, Frame)> = None;
    let mut threads: HashSet<u32> = HashSet::new();
    let mut last_seq = 0u64;
    let mut order_breaks = 0u64;
    let mut truncated = 0usize;

    f.seek(std::io::SeekFrom::Start(header as u64)).map_err(err)?;
    let mut rd = std::io::BufReader::with_capacity(16 << 20, f);
    let mut pos = header as u64;
    let mut buf = Vec::new();
    while pos < total {
        let mut len = [0u8; 4];
        if rd.read_exact(&mut len).is_err() {
            truncated = (total - pos) as usize;
            break;
        }
        let len = u32::from_le_bytes(len);
        buf.resize(len as usize, 0);
        if rd.read_exact(&mut buf).is_err() {
            truncated = (total - pos) as usize;
            break;
        }
        pos += 4 + u64::from(len);
        let body = &buf[..];
        records += 1;
        let size = 4 + len as u64;
        let mut r = Cursor { b: body, at: 0 };
        let kind = r.u8().ok_or("empty record")?;
        let mut in_window = false;
        match kind {
            R_CALL => {
                calls += 1;
                let parsed = (|| {
                    let seq = r.u64()?;
                    let thread = r.u32()?;
                    let table = r.u16()?;
                    let slot = r.u16()?;
                    let ix = r.u16()?;
                    let flags = r.u8()?;
                    let nargs = r.u8()? as usize;
                    let args: Vec<u64> = (0..nargs).map(|_| r.u64()).collect::<Option<_>>()?;
                    let nblobs = r.u16()? as usize;
                    let mut all = Vec::with_capacity(nblobs);
                    for _ in 0..nblobs {
                        let tag = r.u16()?;
                        let len = r.u32()? as usize;
                        all.push((tag, r.take(len)?));
                    }
                    r.done().then_some((seq, thread, table, slot, ix, flags, args, all))
                })();
                let Some((seq, thread, table, slot, ix, flags, args, all)) = parsed else {
                    unread_total += 1;
                    *unread.entry("(call record cut short)".into()).or_default() += 1;
                    continue;
                };
                threads.insert(thread);
                if seq <= last_seq {
                    order_breaks += 1;
                }
                last_seq = seq;
                pending.insert(seq);
                in_window = flags & schema::FLAG_WINDOW != 0;
                let family = tables.get(table as usize).map_or("?", |t| t.0.as_str());
                let entry = methods.get(ix as usize);
                let name = entry.map_or_else(|| format!("{family}[{slot}]"), |e| e.0.clone());
                if in_window {
                    *window_methods.entry(name.clone()).or_default() += 1;
                    if let Some((_, f)) = current.as_mut() {
                        f.calls += 1;
                        let list = tables.get(table as usize).is_some_and(|t| t.2 == crate::object::LIST as u8);
                        if list {
                            f.list_calls += 1;
                        }
                    }
                } else {
                    *journal.entry(name.clone()).or_default() += 1;
                }
                let result = match entry.and_then(|e| e.1) {
                    _ if flags & schema::FLAG_MISSING != 0 => {
                        Err(format!("{family}[{slot}]: a slot the core has not written"))
                    }
                    _ if flags & schema::FLAG_NO_SCHEMA != 0 => {
                        Err(format!("{family}[{slot}]: a method of the core without a schema"))
                    }
                    None => Err(match entry {
                        Some(e) => format!("{}: not in this build's schema", e.0),
                        None => format!("{family}[{slot}]: no method"),
                    }),
                    Some(m) => {
                        let mut blobs = Blobs { all, next: 0, flags, unknown_views: 0 };
                        let r = check(m, &args, &mut blobs).map_err(|e| format!("{}: {e}", m.key()));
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
            R_RETURN => {
                returns += 1;
                let parsed = (|| {
                    let seq = r.u64()?;
                    let _rax = r.u64()?;
                    let nouts = r.u8()? as usize;
                    for _ in 0..nouts {
                        r.u8()?;
                        r.u64()?;
                    }
                    let nblobs = r.u16()? as usize;
                    for _ in 0..nblobs {
                        r.u16()?;
                        let len = r.u32()? as usize;
                        r.take(len)?;
                    }
                    r.done().then_some(seq)
                })();
                match parsed {
                    Some(seq) => {
                        if !pending.remove(&seq) {
                            orphans += 1;
                        }
                    }
                    None => {
                        unread_total += 1;
                        *unread.entry("(return record cut short)".into()).or_default() += 1;
                    }
                }
            }
            R_NOTE => {
                let parsed = (|| {
                    let _seq = r.u64()?;
                    let _thread = r.u32()?;
                    let kind = r.u8()?;
                    for _ in 0..4 {
                        r.u64()?;
                    }
                    r.done().then_some(kind)
                })();
                match parsed {
                    Some(k) => notes[(k as usize).min(11)] += 1,
                    None => *unread.entry("(note record cut short)".into()).or_default() += 1,
                }
            }
            R_MARK => {
                let parsed = (|| {
                    let _seq = r.u64()?;
                    let kind = r.u8()?;
                    let window = r.u32()?;
                    let _frame = r.u32()?;
                    let core = [r.u64()?, r.u64()?, r.u64()?, r.u64()?];
                    r.done().then_some((kind, window, core))
                })();
                let Some((kind, window, core)) = parsed else {
                    *unread.entry("(marker record cut short)".into()).or_default() += 1;
                    continue;
                };
                match kind {
                    MARK_START => {
                        windows.insert(window, (Vec::new(), core));
                        current = Some((window, Frame::default()));
                    }
                    MARK_PRESENT => {
                        if let Some((w, mut f)) = current.take() {
                            f.core = core;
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
            R_DIRTY => {
                let parsed = (|| {
                    let _seq = r.u64()?;
                    let _w = r.u32()?;
                    let _f = r.u32()?;
                    let pages = r.u64()?;
                    let parts = r.u64()?;
                    r.done().then_some((pages, parts))
                })();
                if let (Some((pages, parts)), Some((_, f))) = (parsed, current.as_mut()) {
                    f.submissions += 1;
                    f.dirty_pages += pages;
                    f.dirty_parts += parts;
                }
                in_window = true;
            }
            other => {
                *unread.entry(format!("(record of unknown type {other})")).or_default() += 1;
            }
        }
        match current.as_mut() {
            Some((_, f)) if in_window || kind == R_RETURN => f.bytes += size,
            _ => journal_bytes += size,
        }
    }

    let mut t = String::new();
    let _ = writeln!(t, "title capture {} (format {version}): {:.1} MB, {records} records", file.display(), total as f64 / 1e6);
    let _ = writeln!(
        t,
        "header {header} bytes: {} methods ({} known to this build), {} tables",
        methods.len(),
        methods.iter().filter(|m| m.1.is_some()).count(),
        tables.len()
    );
    if truncated > 0 {
        let _ = writeln!(t, "the last {truncated} bytes are a record cut short (the run ended while writing): left out");
    }
    let _ = writeln!(
        t,
        "calls {calls}, returns {returns} ({} calls without one: deferred, or in flight at the end; {orphans} returns without a call), threads {}, sequence breaks {order_breaks}",
        pending.len(),
        threads.len()
    );
    let _ = writeln!(t, "journal (outside windows): {:.1} MB", journal_bytes as f64 / 1e6);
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
            let _ = write!(t, " {} {n};", NOTE_NAMES[k]);
        }
    }
    let _ = writeln!(t);
    for (w, (frames, start)) in &windows {
        let _ = writeln!(t, "window {w}: {} frames", frames.len());
        let _ = writeln!(
            t,
            "  frame      calls  list-calls  core-recorded  core-translated   MB  submissions  dirty-64K  dirty-4K"
        );
        let mut last = *start;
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
                "  {:5} {:10} {:11} {:>14} {:>16} {:5.1} {:12} {:10} {:9}",
                k + 1,
                f.calls,
                f.list_calls,
                delta(0, 2),
                delta(1, 3),
                f.bytes as f64 / 1e6,
                f.submissions,
                f.dirty_pages,
                f.dirty_parts
            );
            last = f.core;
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
    let _ = writeln!(t, "render target / depth views not known: {unknown_views}");
    let _ = writeln!(t, "unread calls: {unread_total}");
    for (reason, n) in &unread {
        let _ = writeln!(t, "  {n:10}  {reason}");
    }
    Ok(Dry { text: t, unread: unread_total })
}
