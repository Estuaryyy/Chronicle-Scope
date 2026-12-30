//! Scan engine: everything is answered by reading the original CSV.
//! Nothing derived from the file is ever written to disk.

use memchr::{memchr, memchr2_iter};
use rayon::prelude::*;
use regex::bytes::{Regex, RegexBuilder};
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::collections::HashMap;
use std::fs::File;
use std::hash::{BuildHasherDefault, Hasher};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

/// Target size of one unit of work, in bytes.
pub const BLOCK: u64 = 16 << 20;
const ALIGN: usize = 4096;

// ---------------------------------------------------------------- file access

/// A read buffer aligned to the sector size, so the same code works with
/// buffered reads and with unbuffered (direct) reads.
pub struct AlignedBuf {
    ptr: *mut u8,
    cap: usize,
}

unsafe impl Send for AlignedBuf {}

impl AlignedBuf {
    pub fn new() -> Self {
        Self { ptr: std::ptr::null_mut(), cap: 0 }
    }

    fn reserve(&mut self, n: usize) {
        if n <= self.cap {
            return;
        }
        self.free();
        let cap = n.div_ceil(ALIGN) * ALIGN;
        let p = unsafe { alloc_zeroed(Layout::from_size_align(cap, ALIGN).unwrap()) };
        assert!(!p.is_null(), "out of memory");
        self.ptr = p;
        self.cap = cap;
    }

    fn free(&mut self) {
        if !self.ptr.is_null() {
            unsafe { dealloc(self.ptr, Layout::from_size_align(self.cap, ALIGN).unwrap()) };
            self.ptr = std::ptr::null_mut();
            self.cap = 0;
        }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        self.free();
    }
}

#[cfg(windows)]
fn pread(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    f.seek_read(buf, off)
}

#[cfg(unix)]
fn pread(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    f.read_at(buf, off)
}

/// The source file, opened read-only.
pub struct Source {
    file: Option<File>,
    /// Set when the content was decoded into memory (UTF-16 files).
    mem: Option<Vec<u8>>,
    pub len: u64,
}

impl Source {
    /// `direct` bypasses the OS file cache (Windows only), which gives the
    /// speed of a first read from disk even when the file was read before.
    pub fn open(path: &str, direct: bool) -> io::Result<Self> {
        let mut o = std::fs::OpenOptions::new();
        o.read(true);
        #[cfg(windows)]
        if direct {
            use std::os::windows::fs::OpenOptionsExt;
            o.custom_flags(0x2000_0000); // FILE_FLAG_NO_BUFFERING
        }
        #[cfg(not(windows))]
        let _ = direct;
        let file = o.open(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file: Some(file), mem: None, len })
    }

    /// A source held in memory, for content that had to be decoded first.
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        let len = bytes.len() as u64;
        Self { file: None, mem: Some(bytes), len }
    }

    /// Bytes `start..end` of the file. Reads are sector-aligned.
    pub fn read<'a>(&self, start: u64, end: u64, buf: &'a mut AlignedBuf) -> io::Result<&'a [u8]> {
        if end <= start {
            return Ok(&[]);
        }
        let mask = ALIGN as u64 - 1;
        let a0 = start & !mask;
        let a1 = (end + mask) & !mask;
        let want = (a1 - a0) as usize;
        let need = (end - a0) as usize;
        buf.reserve(want);
        let s = unsafe { std::slice::from_raw_parts_mut(buf.ptr, want) };
        let Some(file) = &self.file else {
            let m = self.mem.as_deref().unwrap_or(&[]);
            if end as usize > m.len() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "read past the end"));
            }
            let n = (end - start) as usize;
            s[..n].copy_from_slice(&m[start as usize..end as usize]);
            return Ok(&s[..n]);
        };
        let mut got = 0;
        while got < need {
            let n = pread(file, &mut s[got..], a0 + got as u64)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "file is shorter than expected"));
            }
            got += n;
        }
        Ok(&s[(start - a0) as usize..need])
    }
}

// ---------------------------------------------------------------- row index

/// Start offset of every record. `starts[0]` is the header, `starts[i]` is
/// data row `i` (row ids start at 1), and the last entry is the end of file.
pub struct Index {
    pub starts: Vec<u64>,
}

impl Index {
    /// Number of data rows, header excluded.
    pub fn rows(&self) -> usize {
        self.starts.len().saturating_sub(2)
    }

    /// Data rows grouped into ranges `[lo, hi)` of about `BLOCK` bytes each.
    pub fn blocks(&self) -> Vec<(usize, usize)> {
        let n = self.starts.len() - 1;
        let mut out = Vec::new();
        let mut lo = 1;
        while lo < n {
            let target = self.starts[lo] + BLOCK;
            let hi = (lo + self.starts[lo..n].partition_point(|&s| s < target)).max(lo + 1);
            out.push((lo, hi));
            lo = hi;
        }
        out
    }
}

/// Finds every record boundary, in parallel. A line break inside a quoted
/// field is not a boundary. Each chunk records its line breaks under both
/// assumptions (chunk starts outside or inside quotes); the right one is
/// picked when the chunks are stitched together in order.
pub fn build_index(src: &Source) -> io::Result<Index> {
    let mut b = AlignedBuf::new();
    let head = src.read(0, src.len.min(4), &mut b)?;
    if head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "UTF-16 is not handled by this benchmark"));
    }
    let bom: u64 = if head.starts_with(&[0xEF, 0xBB, 0xBF]) { 3 } else { 0 };

    let chunks = src.len.div_ceil(BLOCK) as usize;
    let parts = (0..chunks)
        .into_par_iter()
        .map_init(AlignedBuf::new, |buf, i| {
            let s = i as u64 * BLOCK;
            let data = src.read(s, (s + BLOCK).min(src.len), buf)?;
            let mut inq = false;
            let mut even = Vec::with_capacity(data.len() / 128);
            let mut odd = Vec::new();
            for p in memchr2_iter(b'"', b'\n', data) {
                if data[p] == b'"' {
                    inq = !inq;
                } else if inq {
                    odd.push(p as u32 + 1);
                } else {
                    even.push(p as u32 + 1);
                }
            }
            Ok::<_, io::Error>((inq, even, odd))
        })
        .collect::<io::Result<Vec<_>>>()?;

    let total: usize = parts.iter().map(|p| p.1.len() + p.2.len()).sum();
    let mut starts = Vec::with_capacity(total + 2);
    starts.push(bom);
    let mut inq = false;
    for (i, (flip, even, odd)) in parts.into_iter().enumerate() {
        let base = i as u64 * BLOCK;
        let list = if inq { odd } else { even };
        starts.extend(list.into_iter().map(|v| base + v as u64));
        inq ^= flip;
    }
    if *starts.last().unwrap() != src.len {
        starts.push(src.len);
    }
    Ok(Index { starts })
}

// ---------------------------------------------------------------- rows and fields

#[inline]
pub fn trim_eol(mut r: &[u8]) -> &[u8] {
    if r.last() == Some(&b'\n') {
        r = &r[..r.len() - 1];
    }
    if r.last() == Some(&b'\r') {
        r = &r[..r.len() - 1];
    }
    r
}

/// Iterates the fields of one record. A quoted field is returned without its
/// outer quotes; doubled quotes inside it are left as they are in the file.
pub struct Fields<'a> {
    row: &'a [u8],
    p: usize,
    done: bool,
    delim: u8,
}

pub fn fields(row: &[u8]) -> Fields<'_> {
    fields_d(row, b',')
}

/// Fields of a record separated by `delim` (comma, tab, semicolon, pipe).
pub fn fields_d(row: &[u8], delim: u8) -> Fields<'_> {
    Fields { row, p: 0, done: false, delim }
}

#[inline]
pub fn field_d(row: &[u8], k: usize, delim: u8) -> &[u8] {
    fields_d(row, delim).nth(k).unwrap_or(&[])
}

impl<'a> Iterator for Fields<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.done {
            return None;
        }
        let row = self.row;
        let n = row.len();
        let p = self.p;
        let (s, e, after);
        if p < n && row[p] == b'"' {
            let mut q = p + 1;
            loop {
                match memchr(b'"', &row[q..]) {
                    None => {
                        q = n;
                        break;
                    }
                    Some(o) => {
                        q += o;
                        if q + 1 < n && row[q + 1] == b'"' {
                            q += 2;
                        } else {
                            break;
                        }
                    }
                }
            }
            s = p + 1;
            e = q;
            after = (q + 1).min(n);
        } else {
            s = p;
            e = memchr(self.delim, &row[p..]).map_or(n, |o| p + o);
            after = e;
        }
        match memchr(self.delim, &row[after..]) {
            Some(o) => self.p = after + o + 1,
            None => self.done = true,
        }
        Some(&row[s..e])
    }
}

#[inline]
pub fn field(row: &[u8], k: usize) -> &[u8] {
    fields(row).nth(k).unwrap_or(&[])
}

// ---------------------------------------------------------------- filter

/// One condition: `col` contains `needle` (any column when `col` is None),
/// ASCII and Unicode case ignored, optionally negated.
pub struct Cond {
    pub col: Option<usize>,
    pub re: Regex,
    pub negate: bool,
    needle_len: usize,
    /// The needle cannot span two fields, so a hit anywhere in the row is a
    /// hit inside one field.
    simple: bool,
}

pub fn cond(col: Option<usize>, needle: &str, negate: bool) -> Cond {
    let re = RegexBuilder::new(&regex::escape(needle)).case_insensitive(true).build().unwrap();
    Cond { col, re, negate, needle_len: needle.len(), simple: !needle.contains([',', '"', '\n', '\r']) }
}

fn row_ok(row: &[u8], conds: &[Cond], skip: Option<usize>) -> bool {
    conds.iter().enumerate().all(|(i, c)| {
        if Some(i) == skip {
            return true;
        }
        let hit = match c.col {
            Some(k) => c.re.is_match(field(row, k)),
            None if c.simple => c.re.is_match(row),
            None => fields(row).any(|f| c.re.is_match(f)),
        };
        hit != c.negate
    })
}

/// Row ids (ascending) that satisfy all conditions. `None` if cancelled.
///
/// The longest positive needle drives the scan: it is searched over the raw
/// bytes of a whole block, and only rows with a hit are split into fields.
/// With no positive condition every row is split.
pub fn filter(src: &Source, idx: &Index, conds: &[Cond], cancel: &AtomicBool) -> io::Result<Option<Vec<u32>>> {
    let driver = conds.iter().enumerate().filter(|(_, c)| !c.negate).max_by_key(|(_, c)| c.needle_len).map(|(i, _)| i);
    let skip = driver.filter(|&d| conds[d].col.is_none() && conds[d].simple);

    let parts = idx
        .blocks()
        .par_iter()
        .map_init(AlignedBuf::new, |buf, &(lo, hi)| {
            if cancel.load(Ordering::Relaxed) {
                return Ok::<_, io::Error>(None);
            }
            let base = idx.starts[lo];
            let data = src.read(base, idx.starts[hi], buf)?;
            let rs = &idx.starts[lo..=hi];
            let n = hi - lo;
            let row = |r: usize| trim_eol(&data[(rs[r] - base) as usize..(rs[r + 1] - base) as usize]);
            let mut out = Vec::new();
            match driver {
                Some(d) => {
                    let re = &conds[d].re;
                    let (mut at, mut r) = (0usize, 0usize);
                    while r < n {
                        let Some(m) = re.find_at(data, at) else { break };
                        let pos = base + m.start() as u64;
                        r += rs[r + 1..].partition_point(|&s| s <= pos);
                        if row_ok(row(r), conds, skip) {
                            out.push((lo + r) as u32);
                        }
                        at = (rs[r + 1] - base) as usize;
                        r += 1;
                    }
                }
                None => {
                    for r in 0..n {
                        if row_ok(row(r), conds, None) {
                            out.push((lo + r) as u32);
                        }
                    }
                }
            }
            Ok(Some(out))
        })
        .collect::<io::Result<Option<Vec<Vec<u32>>>>>()?;
    Ok(parts.map(|p| p.concat()))
}

// ---------------------------------------------------------------- column extraction, sort keys

/// Reads one column of every row and turns each cell into a key.
pub fn extract<K, F>(src: &Source, idx: &Index, col: usize, f: F) -> io::Result<Vec<(K, u32)>>
where
    K: Send,
    F: Fn(&[u8]) -> K + Sync,
{
    let parts = idx
        .blocks()
        .par_iter()
        .map_init(AlignedBuf::new, |buf, &(lo, hi)| {
            let base = idx.starts[lo];
            let data = src.read(base, idx.starts[hi], buf)?;
            let rs = &idx.starts[lo..=hi];
            let mut out = Vec::with_capacity(hi - lo);
            for r in 0..hi - lo {
                let row = trim_eol(&data[(rs[r] - base) as usize..(rs[r + 1] - base) as usize]);
                out.push((f(field(row, col)), (lo + r) as u32));
            }
            Ok::<_, io::Error>(out)
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut all = Vec::with_capacity(idx.rows());
    for p in parts {
        all.extend(p);
    }
    Ok(all)
}

/// First 16 bytes of the cell, lower-cased: the sort key for text columns.
pub fn prefix_key(f: &[u8]) -> [u8; 16] {
    let mut k = [0u8; 16];
    for (d, s) in k.iter_mut().zip(f) {
        *d = s.to_ascii_lowercase();
    }
    k
}

pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

/// A timestamp as it is written in a cell.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stamp {
    /// Wall-clock time as written, in 100 ns ticks since 1970-01-01.
    pub wall: i64,
    /// Offset from UTC in minutes, when the cell states one.
    pub offset: Option<i32>,
    /// The cell gives a time of day, not only a date.
    pub clock: bool,
}

/// What is known about the columns of a file, one bit per column (the first 64).
#[derive(Clone, Copy, Default)]
pub struct Hints {
    /// Dates like `01-02-2026` have the month first.
    pub mdy: u64,
    /// The column holds timestamps written as bare numbers (see `parse_digits`).
    pub epoch: u64,
}

impl Hints {
    /// (month first, numbers are timestamps) for one column.
    pub fn of(&self, col: usize) -> (bool, bool) {
        (col < 64 && self.mdy >> col & 1 == 1, col < 64 && self.epoch >> col & 1 == 1)
    }
}

pub const TICKS_PER_DAY: i64 = 86_400 * 10_000_000;

/// Reads the timestamp formats log tools write:
/// `2026-01-31 13:02:03.1234567` (EZ Tools), `2026-01-31 13:02:03.123 +07:00`
/// (Hayabusa), ISO 8601 / RFC 3339 with `T` and `Z`, RFC 2822
/// (`Sat, 31 Jan 2026 13:02:03 +0700`), `31-01-2026 13:02:03.123 +02:00`
/// (European), `01-31-2026 01:02:03.123 PM -07:00` (US), the same with `/`
/// or `.`, with or without seconds, fraction and zone, and a date alone.
/// Also `Jan 31, 2026 1:02:03 PM`, `31-Jan-2026 13:02:03` and the compact
/// `20260131T130203Z`.
/// `mdy` says a day-and-month-first date has the month first; a value above
/// 12 in either place settles it regardless.
pub fn parse_stamp(f: &[u8], mdy: bool) -> Option<Stamp> {
    let mut f = f;
    while let [b' ' | b'\t', rest @ ..] = f {
        f = rest;
    }
    while let [rest @ .., b' ' | b'\t'] = f {
        f = rest;
    }
    if f.len() < 8 || f.len() > 48 {
        return None;
    }
    if f.len() >= 15 && f[8].eq_ignore_ascii_case(&b't') && f[..8].iter().all(u8::is_ascii_digit) {
        return compact_iso(f);
    }
    let mut p = 0usize;
    // Up to `max` digits: (value, how many).
    let digits = |p: &mut usize, max: usize| -> Option<(i64, usize)> {
        let s = *p;
        let mut v = 0i64;
        while *p < f.len() && *p - s < max && f[*p].is_ascii_digit() {
            v = v * 10 + (f[*p] - b'0') as i64;
            *p += 1;
        }
        (*p > s).then_some((v, *p - s))
    };
    let spaces = |p: &mut usize| {
        while *p < f.len() && f[*p] == b' ' {
            *p += 1;
        }
    };
    let month_name = |p: &mut usize| -> Option<i64> {
        const NAMES: [&[u8; 3]; 12] = [b"jan", b"feb", b"mar", b"apr", b"may", b"jun", b"jul", b"aug", b"sep", b"oct", b"nov", b"dec"];
        let w = f.get(*p..*p + 3)?.to_ascii_lowercase();
        let m = NAMES.iter().position(|n| n[..] == w[..])? as i64 + 1;
        while *p < f.len() && f[*p].is_ascii_alphabetic() {
            *p += 1;
        }
        Some(m)
    };
    // "Sat, " in front of an RFC 2822 date.
    // Or a month name in front: "Jan 31, 2026".
    let mut named = None;
    if f[0].is_ascii_alphabetic() {
        if let Some(c) = f.iter().take(5).position(|&c| c == b',') {
            p = c + 1;
            spaces(&mut p);
        }
        if f.get(p)?.is_ascii_alphabetic() {
            let m = month_name(&mut p)?;
            if f.get(p) == Some(&b'.') {
                p += 1;
            }
            spaces(&mut p);
            let d = digits(&mut p, 2)?.0;
            if f.get(p) == Some(&b',') {
                p += 1;
            }
            spaces(&mut p);
            let (yy, ly) = digits(&mut p, 4)?;
            if ly != 4 {
                return None;
            }
            named = Some((yy, m, d));
        }
    }
    let is_sep = |c: u8| c == b'-' || c == b'/' || c == b'.';
    let (a, la) = if named.is_some() { (0, 0) } else { digits(&mut p, 4)? };
    let (y, m, d);
    if let Some(n) = named {
        (y, m, d) = n;
    } else if la == 4 {
        y = a;
        if !is_sep(*f.get(p)?) {
            return None;
        }
        p += 1;
        m = digits(&mut p, 2)?.0;
        if !is_sep(*f.get(p)?) {
            return None;
        }
        p += 1;
        d = digits(&mut p, 2)?.0;
    } else if la <= 2 {
        spaces(&mut p);
        if is_sep(*f.get(p)?) && f.get(p + 1).is_some_and(|c| c.is_ascii_alphabetic()) {
            p += 1;
        }
        if f.get(p)?.is_ascii_alphabetic() {
            d = a;
            m = month_name(&mut p)?;
            spaces(&mut p);
            if p < f.len() && is_sep(f[p]) {
                p += 1;
            }
            let (yy, ly) = digits(&mut p, 4)?;
            if ly != 4 {
                return None;
            }
            y = yy;
        } else {
            if !is_sep(f[p]) {
                return None;
            }
            p += 1;
            let b = digits(&mut p, 2)?.0;
            if !is_sep(*f.get(p)?) {
                return None;
            }
            p += 1;
            let (yy, ly) = digits(&mut p, 4)?;
            if ly != 4 {
                return None;
            }
            y = yy;
            let month_first = if a > 12 { false } else if b > 12 { true } else { mdy };
            (m, d) = if month_first { (a, b) } else { (b, a) };
        }
    } else {
        return None;
    }
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let mut secs = days_from_civil(y, m, d) * 86_400;
    let mut frac = 0i64;
    let mut offset = None;
    let clock = p < f.len();
    if p < f.len() {
        if f[p] == b',' {
            p += 1;
        }
        if p >= f.len() || f[p] != b' ' && f[p] != b'T' && f[p] != b't' {
            return None;
        }
        p += 1;
        spaces(&mut p);
        let mut h = digits(&mut p, 2)?.0;
        if *f.get(p)? != b':' {
            return None;
        }
        p += 1;
        let (mi, lm) = digits(&mut p, 2)?;
        let mut s = 0;
        if f.get(p) == Some(&b':') {
            p += 1;
            s = digits(&mut p, 2)?.0;
            if matches!(f.get(p), Some(b'.' | b',')) && f.get(p + 1).is_some_and(|c| c.is_ascii_digit()) {
                p += 1;
                let (v, n) = digits(&mut p, 7)?;
                frac = v * 10i64.pow(7 - n as u32);
                while p < f.len() && f[p].is_ascii_digit() {
                    p += 1;
                }
            }
        }
        if lm != 2 || h > 24 || mi > 59 || s > 60 {
            return None;
        }
        spaces(&mut p);
        if let Some(w) = f.get(p..p + 2) {
            let pm = w.eq_ignore_ascii_case(b"pm");
            if pm || w.eq_ignore_ascii_case(b"am") {
                if h == 0 || h > 12 {
                    return None;
                }
                h = h % 12 + if pm { 12 } else { 0 };
                p += 2;
                spaces(&mut p);
            }
        }
        secs += h * 3600 + mi * 60 + s;
        let rest = &f[p..];
        if rest.eq_ignore_ascii_case(b"z") || rest.eq_ignore_ascii_case(b"utc") || rest.eq_ignore_ascii_case(b"gmt") {
            offset = Some(0);
        } else if let [sign @ (b'+' | b'-'), ..] = rest {
            p += 1;
            let (oh, lh) = digits(&mut p, 2)?;
            if f.get(p) == Some(&b':') {
                p += 1;
            }
            let om = if p < f.len() { digits(&mut p, 2)?.0 } else { 0 };
            if lh != 2 || p != f.len() || oh > 14 || om > 59 {
                return None;
            }
            offset = Some((oh * 60 + om) as i32 * if *sign == b'-' { -1 } else { 1 });
        } else if !rest.is_empty() {
            return None;
        }
    }
    Some(Stamp { wall: secs * 10_000_000 + frac, offset, clock })
}

fn num(s: &[u8]) -> i64 {
    s.iter().fold(0, |v, b| v * 10 + (b - b'0') as i64)
}

/// `YYYYMMDD` and `hhmmss` as seconds since 1970, when they name a real moment.
fn compact_secs(date: &[u8], time: &[u8]) -> Option<i64> {
    let (y, m, d) = (num(&date[..4]), num(&date[4..6]), num(&date[6..8]));
    let (h, mi, s) = if time.is_empty() { (0, 0, 0) } else { (num(&time[..2]), num(&time[2..4]), num(&time[4..6])) };
    let ok = (1990..=2100).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d) && h < 24 && mi < 60 && s <= 60;
    ok.then(|| days_from_civil(y, m, d) * 86_400 + h * 3600 + mi * 60 + s)
}

/// `20260131T130203`, optionally with a fraction and `Z` or an offset.
fn compact_iso(f: &[u8]) -> Option<Stamp> {
    if !f[9..15].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let secs = compact_secs(&f[..8], &f[9..15])?;
    let mut rest = &f[15..];
    let mut frac = 0;
    if let [b'.' | b',', tail @ ..] = rest {
        let n = tail.iter().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 {
            return None;
        }
        frac = num(&tail[..n.min(7)]) * 10i64.pow(7 - n.min(7) as u32);
        rest = &tail[n..];
    }
    let offset = match rest {
        [] => None,
        [b'Z' | b'z'] => Some(0),
        [sign @ (b'+' | b'-'), o @ ..] if (o.len() == 4 || o.len() == 2) && o.iter().all(u8::is_ascii_digit) => {
            let mins = num(&o[..2]) * 60 + if o.len() == 4 { num(&o[2..]) } else { 0 };
            Some(mins as i32 * if *sign == b'-' { -1 } else { 1 })
        }
        _ => return None,
    };
    Some(Stamp { wall: secs * 10_000_000 + frac, offset, clock: true })
}

/// Timestamps written as a bare number: Unix time in seconds (10 digits,
/// optionally with a fraction), milliseconds (13), microseconds (16) or
/// nanoseconds (19); Windows FILETIME (18 digits, 100 ns since 1601); WebKit
/// time (17 digits, microseconds since 1601); `YYYYMMDDhhmmss` (14) and
/// `YYYYMMDD` (8). Only moments between 2000 and 2100 count, and only a
/// column known to hold times is read this way: a number is otherwise a number.
pub fn parse_digits(f: &[u8]) -> Option<Stamp> {
    const LO: i64 = 946_684_800; // 2000-01-01
    const HI: i64 = 4_102_444_800; // 2100-01-01
    const TO_1601: i64 = 11_644_473_600; // seconds from 1601 to 1970
    let f = f.trim_ascii();
    let n = f.iter().take_while(|c| c.is_ascii_digit()).count();
    let utc = |ticks: i64| (LO * 10_000_000..HI * 10_000_000).contains(&ticks).then_some(Stamp { wall: ticks, offset: Some(0), clock: true });
    if n == 10 && f.len() > 11 && f[10] == b'.' && f[11..].iter().all(u8::is_ascii_digit) {
        let d = &f[11..11 + (f.len() - 11).min(7)];
        return utc(num(&f[..10]) * 10_000_000 + num(d) * 10i64.pow(7 - d.len() as u32));
    }
    if n != f.len() {
        return None;
    }
    let v = || num(f);
    match n {
        10 => utc(v() * 10_000_000),
        13 => utc(v() * 10_000),
        16 => utc(v() * 10),
        19 => utc(v() / 100),
        18 => utc(v() - TO_1601 * 10_000_000),
        17 => utc((v() - TO_1601 * 1_000_000) * 10),
        14 => compact_secs(&f[..8], &f[8..]).map(|s| Stamp { wall: s * 10_000_000, offset: None, clock: true }),
        8 => compact_secs(f, &[]).map(|s| Stamp { wall: s * 10_000_000, offset: None, clock: false }),
        _ => None,
    }
}

/// A cell of a column of timestamps: `parse_stamp`, and for a column of
/// numeric timestamps (`epoch`) also `parse_digits`.
pub fn parse_cell(f: &[u8], mdy: bool, epoch: bool) -> Option<Stamp> {
    parse_stamp(f, mdy).or_else(|| if epoch { parse_digits(f) } else { None })
}

/// True when a column title suggests timestamps ("TimeCreated", "LastModified", "epoch").
pub fn time_like_name(name: &[u8]) -> bool {
    let n = name.to_ascii_lowercase();
    [&b"time"[..], b"date", b"stamp", b"epoch", b"created", b"modified", b"accessed", b"written", b"utc", b"when", b"seen"].iter().any(|w| n.windows(w.len()).any(|x| x == *w))
}

/// A cell as a point in time for sorting: 100 ns ticks since 1970-01-01, in
/// UTC when the cell states its offset. Anything unreadable sorts first.
pub fn parse_time_as(f: &[u8], mdy: bool) -> i64 {
    match parse_stamp(f, mdy) {
        Some(s) => s.wall - s.offset.unwrap_or(0) as i64 * 600_000_000,
        None => i64::MIN,
    }
}

pub fn parse_time(f: &[u8]) -> i64 {
    parse_time_as(f, false)
}

/// Which side of a `12-01-2026`-style date holds the month, judged from
/// sample cells of one column: Some(true) month first, Some(false) day
/// first, None when no cell settles it.
pub fn month_first<'a>(cells: impl Iterator<Item = &'a [u8]>) -> Option<bool> {
    for c in cells {
        let c = c.iter().position(|b| !b.is_ascii_whitespace()).map_or(&c[..0], |i| &c[i..]);
        let num = |s: &[u8]| -> Option<(u32, usize)> {
            let n = s.iter().take_while(|b| b.is_ascii_digit()).count();
            (n > 0 && n <= 2).then(|| (s[..n].iter().fold(0, |v, b| v * 10 + (b - b'0') as u32), n))
        };
        let Some((a, la)) = num(c) else { continue };
        if !matches!(c.get(la), Some(b'-' | b'/' | b'.')) {
            continue;
        }
        let Some((b, _)) = num(&c[la + 1..]) else { continue };
        if c.len() > 20 && c[c.len().min(40) - 12..].windows(2).any(|w| w.eq_ignore_ascii_case(b"am") || w.eq_ignore_ascii_case(b"pm")) {
            return Some(true);
        }
        if a > 12 && b <= 12 {
            return Some(false);
        }
        if b > 12 && a <= 12 {
            return Some(true);
        }
    }
    None
}

#[cfg(test)]
mod time_tests {
    use super::*;

    fn at(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64, ticks: i64) -> i64 {
        (days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s) * 10_000_000 + ticks
    }

    #[test]
    fn reads_more_shapes_and_knows_when_there_is_no_clock() {
        let sec = at(2026, 1, 31, 13, 2, 3, 0);
        for (text, offset) in [
            ("Jan 31, 2026 1:02:03 PM", None),
            ("January 31 2026 13:02:03", None),
            ("31-Jan-2026 13:02:03", None),
            ("31 Jan 2026 13:02:03 UTC", Some(0)),
            ("20260131T130203Z", Some(0)),
            ("20260131T130203+0700", Some(420)),
            ("2026/01/31 13:02:03", None),
        ] {
            let s = parse_stamp(text.as_bytes(), false).unwrap_or_else(|| panic!("{text}"));
            assert_eq!((s.wall, s.offset, s.clock), (sec, offset, true), "{text}");
        }
        for text in ["2026-01-31", "31/01/2026", "Jan 31, 2026", "31-Jan-2026"] {
            let s = parse_stamp(text.as_bytes(), false).unwrap_or_else(|| panic!("{text}"));
            assert_eq!((s.wall, s.clock), (at(2026, 1, 31, 0, 0, 0, 0), false), "{text}");
        }
        // Bare numbers are read only through parse_digits.
        let unix = days_from_civil(2026, 1, 31) * 86_400 + 13 * 3600 + 2 * 60 + 3;
        let filetime = (unix + 11_644_473_600) * 10_000_000 + 1_234_567;
        for (text, ticks) in [
            (format!("{unix}"), 0),
            (format!("{unix}.5"), 5_000_000),
            (format!("{unix}123"), 1_230_000),
            (format!("{unix}123456"), 1_234_560),
            (format!("{unix}123456789"), 1_234_567),
            (format!("{filetime}"), 1_234_567),
            (format!("{}", (unix + 11_644_473_600) * 1_000_000 + 123_456), 1_234_560),
            ("20260131130203".to_string(), 0),
        ] {
            assert!(parse_stamp(text.as_bytes(), false).is_none(), "{text}");
            let s = parse_digits(text.as_bytes()).unwrap_or_else(|| panic!("{text}"));
            assert_eq!((s.wall, s.clock), (sec + ticks, true), "{text}");
            assert_eq!(parse_cell(text.as_bytes(), false, true), Some(s));
            assert_eq!(parse_cell(text.as_bytes(), false, false), None);
        }
        assert_eq!(parse_digits(b"20260131").map(|s| (s.wall, s.clock)), Some((at(2026, 1, 31, 0, 0, 0, 0), false)));
        for text in ["4688", "123456789", "1234567890123456789012", "20261341", "0000000001", "99999999999999"] {
            assert!(parse_digits(text.as_bytes()).is_none(), "{text}");
        }
        assert!(time_like_name(b"TimeCreated") && time_like_name(b"LastModified0x10") && !time_like_name(b"EventId"));
    }

    #[test]
    fn reads_the_formats_log_tools_write() {
        let want = at(2026, 1, 31, 13, 2, 3, 1_234_567);
        let ms = at(2026, 1, 31, 13, 2, 3, 1_230_000);
        let sec = at(2026, 1, 31, 13, 2, 3, 0);
        let cases: &[(&str, bool, i64, Option<i32>)] = &[
            ("2026-01-31 13:02:03.1234567", false, want, None),          // EZ Tools
            ("2026-01-31 13:02:03", false, sec, None),                   // EZ Tools, no fraction
            ("2026-01-31 13:02:03.123 +07:00", false, ms, Some(420)),    // Hayabusa default
            ("2026-01-31 13:02:03.123 +00:00", false, ms, Some(0)),      // Hayabusa --UTC
            ("2026-01-31T13:02:03.123456Z", false, at(2026, 1, 31, 13, 2, 3, 1_234_560), Some(0)), // ISO 8601
            ("2026-01-31T13:02:03.123456+07:00", false, at(2026, 1, 31, 13, 2, 3, 1_234_560), Some(420)), // RFC 3339
            ("2026-01-31T13:02:03.123456789Z", false, want, Some(0)),    // more digits than a tick
            ("Sat, 31 Jan 2026 13:02:03 +0700", false, sec, Some(420)),  // RFC 2822
            ("31-01-2026 13:02:03.123 +02:00", false, ms, Some(120)),    // Hayabusa European
            ("01-31-2026 13:02:03.123 -07:00", false, ms, Some(-420)),   // Hayabusa US military
            ("01-31-2026 01:02:03.123 PM -07:00", true, ms, Some(-420)), // Hayabusa US
            ("31/01/2026 13:02:03", false, sec, None),
            ("1/31/2026 1:02:03 PM", true, sec, None),
            ("2026/01/31 13:02", false, at(2026, 1, 31, 13, 2, 0, 0), None),
            ("2026-01-31", false, at(2026, 1, 31, 0, 0, 0, 0), None),
            (" 2026-01-31 13:02:03 UTC ", false, sec, Some(0)),
            ("12-01-2026 00:00:00", false, at(2026, 1, 12, 0, 0, 0, 0), None),
            ("12-01-2026 00:00:00", true, at(2026, 12, 1, 0, 0, 0, 0), None),
            ("01-01-2026 12:00:00 AM", true, at(2026, 1, 1, 0, 0, 0, 0), None),
        ];
        for &(text, mdy, wall, offset) in cases {
            assert_eq!(parse_stamp(text.as_bytes(), mdy).map(|s| (s.wall, s.offset)), Some((wall, offset)), "{text}");
        }
        for text in ["", "4688", "20260131", "10.0.19041", "192.168.1.10", "2026-13-01 00:00:00", "2026-01-31 25:00:00", "2026-01-31 13:02:03 xyz", "C:\\Windows\\System32", "user1999", "2026-01-31 13", "31-01-26 13:02:03"] {
            assert_eq!(parse_stamp(text.as_bytes(), false), None, "{text}");
        }
        // With an offset, sorting uses the instant, not the wall clock.
        assert_eq!(parse_time(b"2026-01-31 13:02:03 +07:00"), parse_time(b"2026-01-31 06:02:03 +00:00"));
    }

    #[test]
    fn tells_which_side_the_month_is_on() {
        let cells = |v: &'static [&'static str]| v.iter().map(|s| s.as_bytes());
        assert_eq!(month_first(cells(&["01-02-2026 00:00:00", "31-01-2026 00:00:00"])), Some(false));
        assert_eq!(month_first(cells(&["01-02-2026 00:00:00", "01-31-2026 00:00:00"])), Some(true));
        assert_eq!(month_first(cells(&["01-02-2026 01:00:00.000 PM -07:00"])), Some(true));
        assert_eq!(month_first(cells(&["01-02-2026 00:00:00", "2026-01-31 00:00:00", ""])), None);
    }
}
// ---------------------------------------------------------------- distinct values

#[derive(Default, Clone, Copy)]
pub struct Fx(u64);

impl Hasher for Fx {
    fn write(&mut self, b: &[u8]) {
        for c in b.chunks(8) {
            let mut v = [0u8; 8];
            v[..c.len()].copy_from_slice(c);
            self.0 = (self.0.rotate_left(5) ^ u64::from_le_bytes(v)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

pub type Counts = HashMap<Box<[u8]>, u64, BuildHasherDefault<Fx>>;

/// Distinct values of one column with their row counts. Stops adding new
/// values once `cap` is reached; the flag says whether that happened.
pub fn distinct(src: &Source, idx: &Index, col: usize, cap: usize) -> io::Result<(Counts, bool)> {
    let capped = AtomicBool::new(false);
    let add = |m: &mut Counts, k: &[u8], n: u64| {
        if let Some(v) = m.get_mut(k) {
            *v += n;
        } else if m.len() < cap {
            m.insert(k.into(), n);
        } else {
            capped.store(true, Ordering::Relaxed);
        }
    };
    let map = idx
        .blocks()
        .par_iter()
        .map_init(AlignedBuf::new, |buf, &(lo, hi)| {
            // Over the cap the answer is "too many values to list", so the
            // rest of the file is not read.
            if capped.load(Ordering::Relaxed) {
                return Ok(Counts::default());
            }
            let base = idx.starts[lo];
            let data = src.read(base, idx.starts[hi], buf)?;
            let rs = &idx.starts[lo..=hi];
            let mut m = Counts::default();
            for r in 0..hi - lo {
                let row = trim_eol(&data[(rs[r] - base) as usize..(rs[r + 1] - base) as usize]);
                add(&mut m, field(row, col), 1);
            }
            Ok::<_, io::Error>(m)
        })
        .try_reduce(Counts::default, |a, b| {
            let (mut big, small) = if a.len() >= b.len() { (a, b) } else { (b, a) };
            for (k, n) in small {
                add(&mut big, &k, n);
            }
            Ok(big)
        })?;
    Ok((map, capped.load(Ordering::Relaxed)))
}
