//! The player's own reading of a title capture's `calls.bin`: records one at
//! a time, as owned values (the recorder's format, `tcapture.rs`).

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use anyhow::{Context, Result, bail};
use victory_hle::tcapture::schema::{self, Method};
use victory_hle::tcapture::{MAGIC, R_CALL, R_DIRTY, R_MARK, R_NOTE, R_RETURN};

pub(crate) struct Call {
    pub seq: u64,
    pub thread: u32,
    pub table: u16,
    pub slot: u16,
    pub ix: u16,
    pub flags: u8,
    pub args: Vec<u64>,
    pub blobs: Vec<(u16, Vec<u8>)>,
}

pub(crate) struct Return {
    pub seq: u64,
    pub rax: u64,
    pub outs: Vec<(u8, u64)>,
    pub blobs: Vec<(u16, Vec<u8>)>,
}

pub(crate) enum Rec {
    Call(Call),
    Return(Return),
    Note { thread: u32, kind: u8, v: [u64; 4] },
    Mark { kind: u8, window: u32, frame: u32 },
    Dirty,
    Other,
}

/// The capture's header: methods by index, tables by index.
pub(crate) struct Header {
    pub methods: Vec<(String, Option<&'static Method>)>,
    pub tables: Vec<(String, u8, u8)>,
}

pub(crate) struct Reader {
    rd: BufReader<File>,
    pub pos: u64,
    pub total: u64,
    buf: Vec<u8>,
}

struct Cur<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Cur<'a> {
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
    fn blobs(&mut self) -> Option<Vec<(u16, Vec<u8>)>> {
        let n = self.u16()? as usize;
        let mut all = Vec::with_capacity(n);
        for _ in 0..n {
            let tag = self.u16()?;
            let len = self.u32()? as usize;
            all.push((tag, self.take(len)?.to_vec()));
        }
        Some(all)
    }
}

/// The `calls.bin` of `path` (a folder or the file).
pub(crate) fn calls_file(path: &Path) -> std::path::PathBuf {
    if path.is_dir() { path.join("calls.bin") } else { path.to_owned() }
}

impl Reader {
    pub(crate) fn open(path: &Path) -> Result<(Reader, Header)> {
        let file = calls_file(path);
        let mut f = File::open(&file).with_context(|| file.display().to_string())?;
        let total = f.metadata()?.len();
        let mut head = vec![0; total.min(1 << 20) as usize];
        f.read_exact(&mut head)?;
        let mut c = Cur { b: &head, at: 0 };
        if c.take(8) != Some(&MAGIC[..]) {
            bail!("{}: not a title capture", file.display());
        }
        let short = || anyhow::anyhow!("short header");
        let _version = c.u32().ok_or_else(short)?;
        let n = c.u32().ok_or_else(short)? as usize;
        let mut methods = Vec::with_capacity(n);
        for _ in 0..n {
            let len = c.u16().ok_or_else(short)? as usize;
            let key = String::from_utf8_lossy(c.take(len).ok_or_else(short)?).into_owned();
            let m = schema::by_key(&key);
            methods.push((key, m));
        }
        let nt = c.u32().ok_or_else(short)? as usize;
        let mut tables = Vec::with_capacity(nt);
        for _ in 0..nt {
            let len = c.u16().ok_or_else(short)? as usize;
            let family = String::from_utf8_lossy(c.take(len).ok_or_else(short)?).into_owned();
            let layout = c.u8().ok_or_else(short)?;
            let kind = c.u8().ok_or_else(short)?;
            tables.push((family, layout, kind));
        }
        let header = c.at as u64;
        use std::io::Seek;
        f.seek(std::io::SeekFrom::Start(header))?;
        Ok((
            Reader { rd: BufReader::with_capacity(16 << 20, f), pos: header, total, buf: Vec::new() },
            Header { methods, tables },
        ))
    }

    /// The next record; `None` at the end (or at a record cut short).
    pub(crate) fn next(&mut self) -> Option<Rec> {
        if self.pos >= self.total {
            return None;
        }
        let mut len = [0u8; 4];
        self.rd.read_exact(&mut len).ok()?;
        let len = u32::from_le_bytes(len) as usize;
        self.buf.resize(len, 0);
        self.rd.read_exact(&mut self.buf).ok()?;
        self.pos += 4 + len as u64;
        let mut r = Cur { b: &self.buf, at: 0 };
        let kind = r.u8()?;
        Some(match kind {
            R_CALL => (|| {
                let seq = r.u64()?;
                let thread = r.u32()?;
                let table = r.u16()?;
                let slot = r.u16()?;
                let ix = r.u16()?;
                let flags = r.u8()?;
                let n = r.u8()? as usize;
                let args = (0..n).map(|_| r.u64()).collect::<Option<Vec<_>>>()?;
                let blobs = r.blobs()?;
                Some(Rec::Call(Call { seq, thread, table, slot, ix, flags, args, blobs }))
            })()
            .unwrap_or(Rec::Other),
            R_RETURN => (|| {
                let seq = r.u64()?;
                let rax = r.u64()?;
                let n = r.u8()? as usize;
                let mut outs = Vec::with_capacity(n);
                for _ in 0..n {
                    outs.push((r.u8()?, r.u64()?));
                }
                let blobs = r.blobs()?;
                Some(Rec::Return(Return { seq, rax, outs, blobs }))
            })()
            .unwrap_or(Rec::Other),
            R_NOTE => (|| {
                let _seq = r.u64()?;
                let thread = r.u32()?;
                let kind = r.u8()?;
                let v = [r.u64()?, r.u64()?, r.u64()?, r.u64()?];
                Some(Rec::Note { thread, kind, v })
            })()
            .unwrap_or(Rec::Other),
            R_MARK => (|| {
                let _seq = r.u64()?;
                let kind = r.u8()?;
                let window = r.u32()?;
                let frame = r.u32()?;
                Some(Rec::Mark { kind, window, frame })
            })()
            .unwrap_or(Rec::Other),
            R_DIRTY => Rec::Dirty,
            _ => Rec::Other,
        })
    }
}
