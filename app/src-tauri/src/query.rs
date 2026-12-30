//! Filter expressions, the generic parallel scan, sorting and value counts.

use crate::engine::*;
use rayon::prelude::*;
use regex::bytes::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering as Cmp;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

/// The filter as the UI sends it.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Expr {
    And { items: Vec<Expr> },
    Or { items: Vec<Expr> },
    Not { item: Box<Expr> },
    /// `col` None means "any column".
    Leaf { col: Option<usize>, op: String, value: String },
}

enum Val {
    Time(i64),
    Num(f64),
    Text(Vec<u8>),
}

enum Test {
    Re(Regex),
    Cmp(Val, fn(Cmp) -> bool),
    /// The cell is a timestamp whose wall-clock time lies in `lo..hi` (ticks).
    Date(i64, i64),
    Empty,
}

pub struct Leaf {
    col: Option<usize>,
    /// Dates of this column are written month first.
    mdy: bool,
    /// Bare numbers in this column are timestamps.
    epoch: bool,
    test: Test,
    /// A hit anywhere in the row is a hit inside one cell.
    simple: bool,
    /// A literal every matching row must contain, and its length.
    lit: Option<(Regex, usize)>,
}

pub enum Node {
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    Leaf(Leaf),
}

fn re(pattern: &str) -> Result<Regex, String> {
    RegexBuilder::new(pattern).case_insensitive(true).dot_matches_new_line(true).build().map_err(|e| e.to_string())
}

fn parse_val(s: &[u8]) -> Val {
    if let Some(t) = parse_stamp(s, false) {
        return Val::Time(t.wall);
    }
    match std::str::from_utf8(s).ok().and_then(|x| x.trim().parse::<f64>().ok()) {
        Some(n) => Val::Num(n),
        None => Val::Text(s.to_ascii_lowercase()),
    }
}

/// A year, a month or a day as days since 1970: (first day, day after the last).
/// Accepts `2026`, `2026-01`, `2026-01-31`, `01/2026`, `31/01/2026` (day first).
fn date_span(text: &str) -> Option<(i64, i64)> {
    let parts: Vec<&str> = text.trim().split(['-', '/', '.']).map(str::trim).collect();
    let n = |s: &str| s.parse::<i64>().ok().filter(|_| s.len() <= 4 && !s.is_empty());
    let (y, m, d) = match parts.as_slice() {
        [y] if y.len() == 4 => (n(y)?, None, None),
        [y, m] if y.len() == 4 => (n(y)?, Some(n(m)?), None),
        [m, y] if y.len() == 4 => (n(y)?, Some(n(m)?), None),
        [y, m, d] if y.len() == 4 => (n(y)?, Some(n(m)?), Some(n(d)?)),
        [d, m, y] if y.len() == 4 => (n(y)?, Some(n(m)?), Some(n(d)?)),
        _ => return None,
    };
    if m.is_some_and(|m| !(1..=12).contains(&m)) || d.is_some_and(|d| !(1..=31).contains(&d)) {
        return None;
    }
    Some(match (m, d) {
        (None, _) => (days_from_civil(y, 1, 1), days_from_civil(y + 1, 1, 1)),
        (Some(m), None) => (days_from_civil(y, m, 1), if m == 12 { days_from_civil(y + 1, 1, 1) } else { days_from_civil(y, m + 1, 1) }),
        (Some(m), Some(d)) => (days_from_civil(y, m, d), days_from_civil(y, m, d) + 1),
    })
}

/// A time of day as (ticks since midnight, ticks of the unit it names):
/// `15`, `15h`, `15:30`, `15:30:20`, `15:30:20.5`, `3pm`, `3:30 PM`.
fn clock_span(text: &str) -> Option<(i64, i64)> {
    let t = text.trim().to_ascii_lowercase();
    let (t, half) = match t.strip_suffix("am").or_else(|| t.strip_suffix("pm")) {
        Some(rest) => (rest.trim_end().to_string(), Some(t.ends_with("pm"))),
        None => (t, None),
    };
    let t = t.strip_suffix('h').unwrap_or(&t);
    let mut parts = t.split(':');
    let two = |s: &str| s.parse::<i64>().ok().filter(|_| !s.is_empty() && s.len() <= 2 && s.bytes().all(|b| b.is_ascii_digit()));
    let mut h = two(parts.next()?)?;
    if let Some(pm) = half {
        if !(1..=12).contains(&h) {
            return None;
        }
        h = h % 12 + if pm { 12 } else { 0 };
    }
    const SEC: i64 = 10_000_000;
    let (mut at, mut unit) = (h * 3600 * SEC, 3600 * SEC);
    if let Some(m) = parts.next() {
        let m = two(m)?;
        (at, unit) = (at + m * 60 * SEC, 60 * SEC);
        if let Some(s) = parts.next() {
            let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
            let sec = two(whole)?;
            if m > 59 || sec > 59 || frac.len() > 7 || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let ticks = if frac.is_empty() { 0 } else { frac.parse::<i64>().ok()? * 10i64.pow(7 - frac.len() as u32) };
            (at, unit) = (at + sec * SEC + ticks, if frac.is_empty() { SEC } else { 10i64.pow(7 - frac.len() as u32) });
        }
        if m > 59 {
            return None;
        }
    }
    (h < 24 && parts.next().is_none()).then_some((at, unit))
}

/// One end of a date filter as ticks (first, one past the last, a time of day was given):
/// a year, a month, a day, or a day with a time (`2026-12-30 12:00`, `30/12/2026 15h`).
fn moment(text: &str) -> Option<(i64, i64, bool)> {
    let text = text.trim();
    if let Some((a, b)) = date_span(text) {
        return Some((a * TICKS_PER_DAY, b * TICKS_PER_DAY, false));
    }
    let cut = text.find([' ', 'T', 't'])?;
    let (day, end) = date_span(&text[..cut])?;
    let (at, unit) = clock_span(&text[cut + 1..])?;
    (end == day + 1).then_some((day * TICKS_PER_DAY + at, day * TICKS_PER_DAY + at + unit, true))
}

/// The tick range of a date filter. One value covers the whole unit it names
/// (a year, a month, a day, an hour, a minute, a second). `first..last` runs
/// from the start of `first` to the end of `last`; a `last` that gives a time
/// of day ends at exactly that time, which is included.
pub fn date_range(value: &str) -> Result<(i64, i64), String> {
    let bad = || format!("'{value}' is not a date. Use 2026, 2026-01, 2026-01-31, 31/01/2026, 2026-01-31 15:30, or first..last.");
    match value.split_once("..") {
        Some((a, b)) => {
            let (a, b) = (moment(a).ok_or_else(bad)?, moment(b).ok_or_else(bad)?);
            let hi = if b.2 { b.0 + 1 } else { b.1 };
            if hi <= a.0 {
                return Err(format!("'{value}' ends before it starts."));
            }
            Ok((a.0, hi))
        }
        None => moment(value).map(|m| (m.0, m.1)).ok_or_else(bad),
    }
}

pub fn compile(e: &Expr, delim: u8, hints: Hints) -> Result<Node, String> {
    Ok(match e {
        Expr::And { items } => Node::And(items.iter().map(|i| compile(i, delim, hints)).collect::<Result<_, _>>()?),
        Expr::Or { items } => Node::Or(items.iter().map(|i| compile(i, delim, hints)).collect::<Result<_, _>>()?),
        Expr::Not { item } => Node::Not(Box::new(compile(item, delim, hints)?)),
        Expr::Leaf { col, op, value } => {
            // Cells are compared as they are stored in the file, where a
            // quote inside a quoted cell is doubled.
            let v = value.replace('"', "\"\"");
            let esc = regex::escape(&v);
            let simple = !v.bytes().any(|b| b == delim || b == b'"' || b == b'\n' || b == b'\r');
            let lit = |on: bool| if on { re(&esc).ok().map(|r| (r, v.len())) } else { None };
            let (month_first, epoch) = col.map_or((false, false), |c| hints.of(c));
            let leaf = |test: Test, simple: bool, lit: Option<(Regex, usize)>| Node::Leaf(Leaf { col: *col, mdy: month_first, epoch, test, simple, lit });
            let not = |n: Node| Node::Not(Box::new(n));
            match op.as_str() {
                "contains" => leaf(Test::Re(re(&esc)?), simple, lit(true)),
                "notcontains" => not(leaf(Test::Re(re(&esc)?), simple, None)),
                "equals" => leaf(Test::Re(re(&format!(r"\A{esc}\z"))?), false, lit(true)),
                "notequals" => not(leaf(Test::Re(re(&format!(r"\A{esc}\z"))?), false, None)),
                "starts" => leaf(Test::Re(re(&format!(r"\A{esc}"))?), false, lit(true)),
                "ends" => leaf(Test::Re(re(&format!(r"{esc}\z"))?), false, lit(true)),
                "regex" => leaf(Test::Re(re(value)?), false, None),
                "date" => {
                    let (lo, hi) = date_range(value)?;
                    leaf(Test::Date(lo, hi), false, None)
                }
                "empty" => leaf(Test::Empty, false, None),
                "notempty" => not(leaf(Test::Empty, false, None)),
                "gt" => leaf(Test::Cmp(parse_val(value.as_bytes()), |o| o == Cmp::Greater), false, None),
                "ge" => leaf(Test::Cmp(parse_val(value.as_bytes()), |o| o != Cmp::Less), false, None),
                "lt" => leaf(Test::Cmp(parse_val(value.as_bytes()), |o| o == Cmp::Less), false, None),
                "le" => leaf(Test::Cmp(parse_val(value.as_bytes()), |o| o != Cmp::Greater), false, None),
                other => return Err(format!("unknown operator '{other}'")),
            }
        }
    })
}

impl Leaf {
    fn test(&self, f: &[u8]) -> bool {
        match &self.test {
            Test::Re(r) => r.is_match(f),
            Test::Empty => f.is_empty(),
            Test::Date(lo, hi) => parse_cell(f, self.mdy, self.epoch).is_some_and(|s| s.wall >= *lo && s.wall < *hi),
            Test::Cmp(v, ok) => match v {
                // Compared as written (wall clock), like the value the user typed.
                Val::Time(t) => parse_cell(f, self.mdy, self.epoch).is_some_and(|s| ok(s.wall.cmp(t))),
                Val::Num(n) => std::str::from_utf8(f)
                    .ok()
                    .and_then(|s| s.trim().parse::<f64>().ok())
                    .and_then(|x| x.partial_cmp(n))
                    .is_some_and(|o| ok(o)),
                Val::Text(t) => !f.is_empty() && ok(f.to_ascii_lowercase().as_slice().cmp(t.as_slice())),
            },
        }
    }
}

pub fn eval(n: &Node, row: &[u8], delim: u8) -> bool {
    match n {
        Node::And(v) => v.iter().all(|x| eval(x, row, delim)),
        Node::Or(v) => v.iter().any(|x| eval(x, row, delim)),
        Node::Not(x) => !eval(x, row, delim),
        Node::Leaf(l) => match l.col {
            Some(k) => l.test(field_d(row, k, delim)),
            None if l.simple => matches!(&l.test, Test::Re(r) if r.is_match(row)),
            None => fields_d(row, delim).any(|f| l.test(f)),
        },
    }
}

/// The longest literal that every matching row must contain. It is searched
/// over raw blocks so that only rows with a hit are split into cells.
pub fn driver(n: &Node) -> Option<&Regex> {
    fn go(n: &Node) -> Option<&(Regex, usize)> {
        match n {
            Node::Leaf(l) => l.lit.as_ref().filter(|x| x.1 > 0),
            Node::And(v) => v.iter().filter_map(go).max_by_key(|x| x.1),
            _ => None,
        }
    }
    go(n).map(|x| &x.0)
}

/// Progress of one request. A request is a chain of scans; each scan fills
/// its own share (`lo`..`hi`) of the whole, so the fraction only moves forward.
#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    lo: AtomicU64,
    hi: AtomicU64,
}

impl Progress {
    /// The next scan fills the share `lo`..`hi` of the request.
    pub fn stage(&self, lo: f64, hi: f64) {
        self.done.store(0, Ordering::Relaxed);
        self.lo.store(lo.to_bits(), Ordering::Relaxed);
        self.hi.store(hi.to_bits(), Ordering::Relaxed);
    }

    pub fn window(&self) -> (f64, f64) {
        let (lo, hi) = (f64::from_bits(self.lo.load(Ordering::Relaxed)), f64::from_bits(self.hi.load(Ordering::Relaxed)));
        if hi <= 0.0 {
            (0.0, 1.0)
        } else {
            (lo, hi)
        }
    }

    pub fn fraction(&self) -> f64 {
        let (lo, hi) = self.window();
        let part = self.done.load(Ordering::Relaxed) as f64 / self.total.load(Ordering::Relaxed).max(1) as f64;
        (lo + (hi - lo) * part.min(1.0)).clamp(0.0, 1.0)
    }
}

/// What every scan needs: the file, its row index, its delimiter, and the
/// cancel flag and progress counter of the request being served.
#[derive(Clone, Copy)]
pub struct Ctx<'a> {
    pub src: &'a Source,
    pub idx: &'a Index,
    pub delim: u8,
    /// How the dates of each column are written.
    pub hints: Hints,
    pub cancel: &'a AtomicBool,
    pub prog: &'a Progress,
}

/// Calls `f(acc, row_id, row)` for every row (or for the rows of `view`,
/// which must be ascending) in parallel. Each unit of work gets its own
/// accumulator from `make` and hands it to `finish`; the results come back
/// in row order. With `pre`, only rows containing a match of it reach `f`.
/// Returns `None` when cancelled.
pub fn scan_parts<A, B, M, F, G>(cx: Ctx, view: Option<&[u32]>, pre: Option<&Regex>, make: M, f: F, finish: G) -> io::Result<Option<Vec<B>>>
where
    B: Send,
    M: Fn() -> A + Sync,
    F: Fn(&mut A, u32, &[u8]) + Sync,
    G: Fn(A) -> B + Sync,
{
    let Ctx { src, idx, cancel, prog, .. } = cx;
    let st = &idx.starts;
    prog.done.store(0, Ordering::Relaxed);
    match view {
        None => {
            prog.total.store(src.len.max(1), Ordering::Relaxed);
            idx.blocks()
                .par_iter()
                .map_init(AlignedBuf::new, |buf, &(lo, hi)| {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok::<_, io::Error>(None);
                    }
                    let base = st[lo];
                    let data = src.read(base, st[hi], buf)?;
                    let rs = &st[lo..=hi];
                    let n = hi - lo;
                    let row = |r: usize| trim_eol(&data[(rs[r] - base) as usize..(rs[r + 1] - base) as usize]);
                    let mut acc = make();
                    if let Some(re) = pre {
                        let (mut at, mut r) = (0usize, 0usize);
                        while r < n {
                            let Some(m) = re.find_at(data, at) else { break };
                            let pos = base + m.start() as u64;
                            r += rs[r + 1..].partition_point(|&s| s <= pos);
                            f(&mut acc, (lo + r) as u32, row(r));
                            at = (rs[r + 1] - base) as usize;
                            r += 1;
                        }
                    } else {
                        for r in 0..n {
                            f(&mut acc, (lo + r) as u32, row(r));
                        }
                    }
                    prog.done.fetch_add(st[hi] - base, Ordering::Relaxed);
                    Ok(Some(finish(acc)))
                })
                .collect::<io::Result<Option<Vec<B>>>>()
        }
        Some(v) => {
            prog.total.store(v.len().max(1) as u64, Ordering::Relaxed);
            let mut groups = Vec::new();
            let mut a = 0;
            while a < v.len() {
                let start = st[v[a] as usize];
                let mut b = a + 1;
                // Rows far apart go to separate reads, so a sparse view does
                // not drag the bytes between its rows off the disk.
                while b < v.len()
                    && b - a < 65536
                    && st[v[b] as usize + 1] - start <= 2 * BLOCK
                    && st[v[b] as usize].saturating_sub(st[v[b - 1] as usize + 1]) <= 256 << 10
                {
                    b += 1;
                }
                groups.push((a, b));
                a = b;
            }
            groups
                .par_iter()
                .map_init(AlignedBuf::new, |buf, &(a, b)| {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok::<_, io::Error>(None);
                    }
                    let base = st[v[a] as usize];
                    let data = src.read(base, st[v[b - 1] as usize + 1], buf)?;
                    let mut acc = make();
                    for &id in &v[a..b] {
                        let row = trim_eol(&data[(st[id as usize] - base) as usize..(st[id as usize + 1] - base) as usize]);
                        f(&mut acc, id, row);
                    }
                    prog.done.fetch_add((b - a) as u64, Ordering::Relaxed);
                    Ok(Some(finish(acc)))
                })
                .collect::<io::Result<Option<Vec<B>>>>()
        }
    }
}

/// `scan_parts` for the common case of at most one value per row.
pub fn scan<T, F>(cx: Ctx, view: Option<&[u32]>, pre: Option<&Regex>, f: F) -> io::Result<Option<Vec<T>>>
where
    T: Send,
    F: Fn(u32, &[u8]) -> Option<T> + Sync,
{
    let parts = scan_parts(
        cx,
        view,
        pre,
        Vec::new,
        |acc: &mut Vec<T>, id, row| {
            if let Some(t) = f(id, row) {
                acc.push(t);
            }
        },
        |acc| acc,
    )?;
    Ok(parts.map(|p| {
        let mut all = Vec::with_capacity(p.iter().map(|x| x.len()).sum());
        for part in p {
            all.extend(part);
        }
        all
    }))
}

// ---------------------------------------------------------------- sorting

fn num_key(f: &[u8]) -> i64 {
    match std::str::from_utf8(f).ok().and_then(|s| s.trim().parse::<f64>().ok()) {
        Some(x) if !x.is_nan() => {
            let b = x.to_bits() as i64;
            b ^ (((b >> 63) as u64) >> 1) as i64
        }
        _ => i64::MIN,
    }
}

/// Sort key of cell `x` relative to a reference cell `r` (already
/// lower-cased): which side of `r` it falls on, how many leading bytes it
/// shares with `r`, then the bytes that follow. Keys of cells compared with
/// the same reference order exactly like the cells, as far as the key reaches.
fn rel_key<const W: usize>(x: &[u8], r: &[u8]) -> [u8; W] {
    let mut k = [0u8; W];
    let n = x.len().min(r.len());
    let mut l = 0;
    while l < n && x[l].to_ascii_lowercase() == r[l] {
        l += 1;
    }
    if l == x.len() && l == r.len() {
        k[0] = 1;
        return k;
    }
    let less = l == x.len() || (l < r.len() && x[l].to_ascii_lowercase() < r[l]);
    let lc = l.min(0xFF_FFFF) as u32;
    // Below the reference a longer shared prefix sorts later; above it, earlier.
    let lk = if less { lc } else { 0xFF_FFFF - lc };
    k[0] = if less { 0 } else { 2 };
    k[1..4].copy_from_slice(&lk.to_be_bytes()[1..]);
    for (d, s) in k[4..].iter_mut().zip(&x[l..]) {
        *d = s.to_ascii_lowercase();
    }
    k
}

/// One pass of the text sort. Every run in `runs` is a range of `order`
/// whose rows are still tied; each is re-sorted against a reference row of
/// its own, and the ranges that remain tied replace `runs`. `breaks[i]`
/// becomes true where row `i` is known to differ from row `i - 1`.
/// Returns false when cancelled.
fn refine<const W: usize>(
    cx: Ctx,
    col: usize,
    whole_file: bool,
    order: &mut [u32],
    breaks: &mut [bool],
    runs: &mut Vec<(usize, usize)>,
) -> io::Result<bool> {
    let d = cx.delim;
    let quiet = Progress::default();
    let mut ref_ids: Vec<(u32, u32)> = runs.iter().enumerate().map(|(i, r)| (order[r.0], i as u32)).collect();
    ref_ids.par_sort_unstable();
    let ids: Vec<u32> = ref_ids.iter().map(|x| x.0).collect();
    let Some(texts) = scan(Ctx { prog: &quiet, ..cx }, Some(&ids), None, |_, row| {
        Some(field_d(row, col, d).to_ascii_lowercase().into_boxed_slice())
    })?
    else {
        return Ok(false);
    };
    let mut refs: Vec<Box<[u8]>> = vec![Box::default(); runs.len()];
    for ((_, ri), t) in ref_ids.iter().zip(texts) {
        refs[*ri as usize] = t;
    }

    let keys = if whole_file {
        scan(cx, None, None, |id, row| Some((0u32, rel_key::<W>(field_d(row, col, d), &refs[0]), id)))?
    } else {
        let mut tied: Vec<(u32, u32)> = Vec::with_capacity(runs.iter().map(|r| r.1 - r.0).sum());
        for (i, &(a, b)) in runs.iter().enumerate() {
            tied.extend(order[a..b].iter().map(|&id| (id, i as u32)));
        }
        tied.par_sort_unstable();
        let ids: Vec<u32> = tied.iter().map(|x| x.0).collect();
        let one = runs.len() == 1;
        scan(cx, Some(&ids), None, |id, row| {
            let ri = if one { 0 } else { tied[tied.binary_search_by_key(&id, |x| x.0).unwrap_or(0)].1 };
            Some((ri, rel_key::<W>(field_d(row, col, d), &refs[ri as usize]), id))
        })?
    };
    let Some(mut keys) = keys else { return Ok(false) };
    keys.par_sort_unstable();

    let mut next = Vec::new();
    let mut k = 0;
    for &(a, b) in runs.iter() {
        let seg = &keys[k..k + (b - a)];
        for (j, e) in seg.iter().enumerate() {
            order[a + j] = e.2;
        }
        let mut s = 0;
        while s < seg.len() {
            let mut t = s + 1;
            while t < seg.len() && seg[t].1 == seg[s].1 {
                t += 1;
            }
            breaks[a + s] = true;
            // Still tied only if the key was cut short; equal whole cells stay in row order.
            if t - s > 1 && seg[s].1[0] != 1 && seg[s].1[W - 1] != 0 {
                next.push((a + s, a + t));
            }
            s = t;
        }
        k += b - a;
    }
    *runs = next;
    Ok(true)
}

/// Orders rows by the full text of one column, case ignored, without ever
/// holding whole cells in memory: each pass keeps a fixed-size key per row
/// that starts at the first byte where the row differs from a reference row.
fn text_sort(cx: Ctx, view: Option<&[u32]>, col: usize, wide: bool) -> io::Result<Option<(Vec<u32>, Vec<bool>)>> {
    let mut order: Vec<u32> = match view {
        Some(v) => v.to_vec(),
        None => (1..=cx.idx.rows() as u32).collect(),
    };
    let mut breaks = vec![false; order.len()];
    let mut runs = if order.len() > 1 { vec![(0, order.len())] } else { Vec::new() };
    if let Some(b) = breaks.first_mut() {
        *b = true;
    }
    let (mut at, end) = cx.prog.window();
    for pass in 0..24 {
        if runs.is_empty() {
            break;
        }
        // Later passes are not known in advance: each takes most of what is left.
        let to = at + (end - at) * if pass > 0 { 0.3 } else if wide { 0.28 } else { 0.7 };
        cx.prog.stage(at, to);
        at = to;
        let tied: usize = runs.iter().map(|r| r.1 - r.0).sum();
        let whole = pass == 0 && view.is_none();
        // Wider keys settle long cells in fewer passes; they are used while they fit in about 3 GB.
        let ok = if wide && tied <= 45_000_000 {
            refine::<64>(cx, col, whole, &mut order, &mut breaks, &mut runs)?
        } else {
            refine::<32>(cx, col, whole, &mut order, &mut breaks, &mut runs)?
        };
        if !ok {
            return Ok(None);
        }
    }
    Ok(Some((order, breaks)))
}

/// What a column holds, judged from the first 300 rows of the view that have
/// a value: (all timestamps, all numbers, some cell longer than a sort key).
pub fn column_kind(cx: Ctx, view: Option<&[u32]>, col: usize) -> io::Result<(bool, bool, bool)> {
    let d = cx.delim;
    let (mdy, epoch) = cx.hints.of(col);
    let sample: Vec<u32> = match view {
        Some(v) => v.iter().take(300).copied().collect(),
        None => (1..=cx.idx.rows().min(300) as u32).collect(),
    };
    let never = AtomicBool::new(false);
    let quiet = Progress::default();
    let kinds = scan(Ctx { cancel: &never, prog: &quiet, ..cx }, Some(&sample), None, |_, row| {
        let f = field_d(row, col, d);
        if f.is_empty() {
            None
        } else {
            Some((parse_cell(f, mdy, epoch).is_some(), num_key(f) != i64::MIN, f.len()))
        }
    })?
    .unwrap_or_default();
    Ok((!kinds.is_empty() && kinds.iter().all(|k| k.0), !kinds.is_empty() && kinds.iter().all(|k| k.1), kinds.iter().any(|k| k.2 > 26)))
}

/// Rows of `view` in ascending order of one column, plus a flag per position
/// that is true where the value differs from the one before it. The column
/// is treated as timestamps, numbers or text, decided from a sample.
fn sorted(cx: Ctx, view: Option<&[u32]>, col: usize) -> io::Result<Option<(Vec<u32>, Vec<bool>)>> {
    let d = cx.delim;
    let (mdy, epoch) = cx.hints.of(col);
    let (is_time, is_num, wide) = column_kind(cx, view, col)?;
    if !(is_time || is_num) {
        return text_sort(cx, view, col, wide);
    }
    let time_key = |f: &[u8]| parse_cell(f, mdy, epoch).map_or(i64::MIN, |s| s.wall - s.offset.unwrap_or(0) as i64 * 600_000_000);
    let key = |f: &[u8]| if is_time { time_key(f) } else { num_key(f) };
    // The scan fills most of this column's share; ordering the keys takes the rest.
    let (lo, hi) = cx.prog.window();
    cx.prog.stage(lo, lo + (hi - lo) * 0.9);
    let Some(mut keys) = scan(cx, view, None, |id, row| Some((key(field_d(row, col, d)), id)))? else {
        return Ok(None);
    };
    keys.par_sort_unstable();
    let breaks = (0..keys.len()).into_par_iter().map(|i| i == 0 || keys[i].0 != keys[i - 1].0).collect();
    Ok(Some((keys.into_iter().map(|k| k.1).collect(), breaks)))
}

/// Row ids of `view` (all rows when None) ordered by up to three columns,
/// each ascending or descending. Rows equal on every column stay in file order
/// (reversed for a single descending column).
pub fn sort_view(cx: Ctx, view: Option<&[u32]>, specs: &[(usize, bool)]) -> io::Result<Option<Vec<u32>>> {
    let specs = &specs[..specs.len().min(3)];
    if let [(col, desc)] = specs {
        let Some((mut order, _)) = sorted(cx, view, *col)? else { return Ok(None) };
        if *desc {
            order.reverse();
        }
        return Ok(Some(order));
    }
    // Several columns: rank every row in each column, then sort by the ranks.
    let n = view.map_or(cx.idx.rows(), |v| v.len());
    let mut ranks: Vec<Vec<u32>> = Vec::new();
    let (lo, hi) = cx.prog.window();
    let share = (hi - lo) * 0.92 / specs.len() as f64;
    for (j, &(col, desc)) in specs.iter().enumerate() {
        cx.prog.stage(lo + share * j as f64, lo + share * (j + 1) as f64);
        let Some((order, breaks)) = sorted(cx, view, col)? else { return Ok(None) };
        let mut rank_at = vec![0u32; n];
        let mut r = 0u32;
        for i in 0..n {
            if breaks[i] && i > 0 {
                r += 1;
            }
            rank_at[i] = if desc { !r } else { r };
        }
        let mut by_pos = vec![0u32; n];
        match view {
            None => {
                for i in 0..n {
                    by_pos[order[i] as usize - 1] = rank_at[i];
                }
            }
            Some(v) => {
                let pairs: Vec<(u32, u32)> =
                    (0..n).into_par_iter().map(|i| (v.binary_search(&order[i]).unwrap_or(0) as u32, rank_at[i])).collect();
                for (p, rk) in pairs {
                    by_pos[p as usize] = rk;
                }
            }
        }
        ranks.push(by_pos);
    }
    let mut keys: Vec<([u32; 3], u32)> = (0..n)
        .into_par_iter()
        .map(|p| {
            let mut k = [0u32; 3];
            for (j, r) in ranks.iter().enumerate() {
                k[j] = r[p];
            }
            (k, view.map_or(p as u32 + 1, |v| v[p]))
        })
        .collect();
    keys.par_sort_unstable();
    Ok(Some(keys.into_iter().map(|k| k.1).collect()))
}

// ---------------------------------------------------------------- value counts

/// What a column of timestamps holds among the rows of `view`.
pub struct DayCount {
    /// (days since 1970, rows) in date order, by the date as written in the cell.
    pub days: Vec<(i64, u64)>,
    /// Rows with no readable date.
    pub other: u64,
    /// Some cell gives a time of day, so the column can be filtered by hour and minute.
    pub clock: bool,
    /// Earliest and latest wall-clock time, in ticks (`min > max` when there is none).
    pub min: i64,
    pub max: i64,
}

pub fn count_days(cx: Ctx, view: Option<&[u32]>, col: usize) -> io::Result<DayCount> {
    let d = cx.delim;
    let (mdy, epoch) = cx.hints.of(col);
    type Acc = (std::collections::HashMap<i64, u64>, bool, i64, i64);
    let parts = scan_parts(
        cx,
        view,
        None,
        || (std::collections::HashMap::new(), false, i64::MAX, i64::MIN),
        |a: &mut Acc, _, row| {
            let day = match parse_cell(field_d(row, col, d), mdy, epoch) {
                Some(s) => {
                    a.1 |= s.clock;
                    a.2 = a.2.min(s.wall);
                    a.3 = a.3.max(s.wall);
                    s.wall.div_euclid(TICKS_PER_DAY)
                }
                None => i64::MIN,
            };
            *a.0.entry(day).or_insert(0) += 1;
        },
        |a| a,
    )?
    .unwrap_or_default();
    let mut all = std::collections::BTreeMap::<i64, u64>::new();
    let (mut clock, mut min, mut max) = (false, i64::MAX, i64::MIN);
    for part in parts {
        clock |= part.1;
        min = min.min(part.2);
        max = max.max(part.3);
        for (k, n) in part.0 {
            *all.entry(k).or_insert(0) += n;
        }
    }
    let other = all.remove(&i64::MIN).unwrap_or(0);
    Ok(DayCount { days: all.into_iter().collect(), other, clock, min, max })
}

/// Distinct values of one column among the rows of `view`, with row counts,
/// most frequent first. Stops once more than `cap` values are seen; the flag
/// says whether that happened, and the list is then incomplete.
pub fn count_values(cx: Ctx, view: Option<&[u32]>, col: usize, cap: usize) -> io::Result<(Vec<(Box<[u8]>, u64)>, bool)> {
    let d = cx.delim;
    let over = AtomicBool::new(false);
    let merged: Mutex<Counts> = Mutex::new(Counts::default());
    scan_parts(
        Ctx { cancel: &over, ..cx },
        view,
        None,
        Counts::default,
        |m: &mut Counts, _, row| {
            let f = field_d(row, col, d);
            if let Some(v) = m.get_mut(f) {
                *v += 1;
            } else {
                m.insert(f.into(), 1);
            }
        },
        |m| {
            let mut all = merged.lock().unwrap();
            for (k, n) in m {
                *all.entry(k).or_insert(0) += n;
            }
            if all.len() > cap {
                over.store(true, Ordering::Relaxed);
            }
        },
    )?;
    let mut list: Vec<(Box<[u8]>, u64)> = merged.into_inner().unwrap().into_iter().collect();
    list.par_sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok((list, over.load(Ordering::Relaxed)))
}

/// What one column holds: rows per day for a column of timestamps, otherwise
/// its distinct values (most frequent first; the flag says the list was cut
/// off because there are more than the cap).
pub enum ColCount {
    Days(DayCount),
    Values(Vec<(Box<[u8]>, u64)>, bool),
}

enum Slot {
    Days(std::collections::HashMap<i64, u64>, bool, i64, i64),
    Values(Counts),
    Off,
}

/// Counts every column in one pass over the file: the same answers as
/// `count_days` (for the columns flagged in `time`) and `count_values`, at
/// the cost of reading the file once. `pause` is called before each block and
/// may block while something more urgent runs. `None` when cancelled.
pub fn count_all(cx: Ctx, time: &[bool], cap: usize, pause: &(dyn Fn() + Sync)) -> io::Result<Option<Vec<ColCount>>> {
    let d = cx.delim;
    let n = time.len();
    let hints = cx.hints;
    let dead: Vec<AtomicBool> = (0..n).map(|_| AtomicBool::new(false)).collect();
    let fresh = |c: usize| if time[c] { Slot::Days(Default::default(), false, i64::MAX, i64::MIN) } else { Slot::Values(Counts::default()) };
    let merged: Vec<Mutex<Slot>> = (0..n).map(|c| Mutex::new(fresh(c))).collect();
    let put = |slot: &mut Slot, c: usize, f: &[u8]| match slot {
        Slot::Days(days, clock, min, max) => {
            let (mdy, epoch) = hints.of(c);
            let day = match parse_cell(f, mdy, epoch) {
                Some(s) => {
                    *clock |= s.clock;
                    *min = (*min).min(s.wall);
                    *max = (*max).max(s.wall);
                    s.wall.div_euclid(TICKS_PER_DAY)
                }
                None => i64::MIN,
            };
            *days.entry(day).or_insert(0) += 1;
        }
        Slot::Values(m) => {
            if let Some(v) = m.get_mut(f) {
                *v += 1;
            } else if m.len() > cap {
                dead[c].store(true, Ordering::Relaxed);
                *slot = Slot::Off;
            } else {
                m.insert(f.into(), 1);
            }
        }
        Slot::Off => {}
    };
    let done = scan_parts(
        cx,
        None,
        None,
        || {
            pause();
            (0..n).map(|c| if dead[c].load(Ordering::Relaxed) { Slot::Off } else { fresh(c) }).collect::<Vec<Slot>>()
        },
        |acc: &mut Vec<Slot>, _, row| {
            let mut c = 0;
            for f in fields_d(row, d).take(n) {
                put(&mut acc[c], c, f);
                c += 1;
            }
            // A short row has empty cells in the columns it lacks.
            for c in c..n {
                put(&mut acc[c], c, b"");
            }
        },
        |acc| {
            for (c, part) in acc.into_iter().enumerate() {
                let mut all = merged[c].lock().unwrap();
                match (&mut *all, part) {
                    (Slot::Days(days, clock, min, max), Slot::Days(d2, c2, lo, hi)) => {
                        *clock |= c2;
                        *min = (*min).min(lo);
                        *max = (*max).max(hi);
                        for (k, v) in d2 {
                            *days.entry(k).or_insert(0) += v;
                        }
                    }
                    (Slot::Values(m), Slot::Values(m2)) => {
                        for (k, v) in m2 {
                            *m.entry(k).or_insert(0) += v;
                        }
                        if m.len() > cap {
                            dead[c].store(true, Ordering::Relaxed);
                            *all = Slot::Off;
                        }
                    }
                    (slot, _) => *slot = Slot::Off,
                }
            }
        },
    )?;
    if done.is_none() {
        return Ok(None);
    }
    Ok(Some(
        merged
            .into_iter()
            .map(|slot| match slot.into_inner().unwrap() {
                Slot::Days(days, clock, min, max) => {
                    let mut all: std::collections::BTreeMap<i64, u64> = days.into_iter().collect();
                    let other = all.remove(&i64::MIN).unwrap_or(0);
                    ColCount::Days(DayCount { days: all.into_iter().collect(), other, clock, min, max })
                }
                Slot::Values(m) => {
                    let mut list: Vec<(Box<[u8]>, u64)> = m.into_iter().collect();
                    list.par_sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    ColCount::Values(list, false)
                }
                Slot::Off => ColCount::Values(Vec::new(), true),
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Counting every column in one pass gives what counting each column alone gives.
    #[test]
    fn one_pass_counts_match_per_column_counts() {
        with_file(|cx| {
            let mut buf = AlignedBuf::new();
            let n = fields_d(trim_eol(cx.src.read(cx.idx.starts[0], cx.idx.starts[1], &mut buf).unwrap()), b',').count();
            let time: Vec<bool> = (0..n).map(|c| column_kind(cx, None, c).unwrap().0).collect();
            assert!(n >= 4 && time.iter().any(|t| *t) && time.iter().any(|t| !*t));
            let all = count_all(cx, &time, 50_000, &|| {}).unwrap().unwrap();
            assert_eq!(all.len(), n);
            let (mut full, mut cut) = (0, 0);
            for (c, got) in all.into_iter().enumerate() {
                match got {
                    ColCount::Days(g) => {
                        let w = count_days(cx, None, c).unwrap();
                        assert!(g.days == w.days && (g.other, g.clock, g.min, g.max) == (w.other, w.clock, w.min, w.max), "column {c}");
                    }
                    ColCount::Values(list, capped) => {
                        let (want, want_capped) = count_values(cx, None, c, 50_000).unwrap();
                        assert_eq!(capped, want_capped, "column {c}");
                        if capped {
                            cut += 1;
                        } else {
                            full += 1;
                            assert!(list == want, "column {c}");
                        }
                    }
                }
            }
            assert!(full >= 1 && cut >= 1, "{full} full, {cut} cut");
        });
    }

    /// Needs CS_TEST_CSV to point at a test file (a few hundred MB at most)
    /// with the columns of the generated benchmark data.
    fn with_file(f: impl Fn(Ctx)) {
        let Ok(path) = std::env::var("CS_TEST_CSV") else { return };
        let src = Source::open(&path, false).unwrap();
        let idx = build_index(&src).unwrap();
        let never = AtomicBool::new(false);
        let prog = Progress::default();
        f(Ctx { src: &src, idx: &idx, delim: b',', hints: Hints::default(), cancel: &never, prog: &prog });
    }

    /// Text sort must give the same order as sorting whole lower-cased cells.
    #[test]
    fn text_sort_matches_reference() {
        with_file(|cx| {
            let every_third: Vec<u32> = (1..=cx.idx.rows() as u32).filter(|i| i % 3 == 0).collect();
            for col in [5usize, 4, 3] {
                for view in [None, Some(every_third.as_slice())] {
                    for wide in [false, true] {
                        let (fast, breaks) = text_sort(cx, view, col, wide).unwrap().unwrap();
                        let mut slow = scan(cx, view, None, |id, row| Some((field(row, col).to_ascii_lowercase(), id))).unwrap().unwrap();
                        slow.par_sort_unstable();
                        let want: Vec<bool> = (0..slow.len()).map(|i| i == 0 || slow[i].0 != slow[i - 1].0).collect();
                        let slow: Vec<u32> = slow.into_iter().map(|x| x.1).collect();
                        assert!(fast == slow, "order: col {col}, view {}, wide {wide}", view.is_some());
                        assert!(breaks == want, "breaks: col {col}, view {}, wide {wide}", view.is_some());
                    }
                }
            }
        });
    }

    /// Computer ascending, then UserName descending, then EventId ascending.
    #[test]
    fn multi_column_sort_matches_reference() {
        with_file(|cx| {
            let every_third: Vec<u32> = (1..=cx.idx.rows() as u32).filter(|i| i % 3 == 0).collect();
            for view in [None, Some(every_third.as_slice())] {
                let fast = sort_view(cx, view, &[(3, false), (4, true), (2, false)]).unwrap().unwrap();
                let mut slow = scan(cx, view, None, |id, row| {
                    let cell = |k| field(row, k).to_ascii_lowercase();
                    Some((cell(3), std::cmp::Reverse(cell(4)), num_key(field(row, 2)), id))
                })
                .unwrap()
                .unwrap();
                slow.par_sort_unstable();
                let slow: Vec<u32> = slow.into_iter().map(|x| x.3).collect();
                assert!(fast == slow, "view {}", view.is_some());
            }
        });
    }

    /// A day filter keeps exactly the rows whose timestamp text starts with that day,
    /// and the per-day counts add up to the same numbers.
    #[test]
    fn date_filter_and_day_counts_match_reference() {
        with_file(|cx| {
            let DayCount { days, other, clock, min, max } = count_days(cx, None, 1).unwrap();
            assert_eq!(other, 0);
            assert!(clock && min <= max && min.div_euclid(TICKS_PER_DAY) == days[0].0 && max.div_euclid(TICKS_PER_DAY) == days[days.len() - 1].0);
            // From 12:00 of the first day to 15:00 of the second, checked against the text of the cells.
            let day_text = |k: usize| {
                let (y, m, d) = civil_from_days(days[k].0);
                format!("{y:04}-{m:02}-{d:02}")
            };
            let (a, b) = (day_text(0), day_text(1));
            let (lo, hi) = (format!("{a} 12:00:00.0000000"), format!("{b} 15:00:00.0000000"));
            let want = scan(cx, None, None, |id, row| {
                let f = std::str::from_utf8(field(row, 1)).unwrap();
                (f >= lo.as_str() && f <= hi.as_str()).then_some(id)
            })
            .unwrap()
            .unwrap();
            assert!(!want.is_empty());
            for value in [format!("{a} 12:00..{b} 15:00"), format!("{a} 12h..{b} 3pm"), format!("{a}T12:00:00..{b} 15:00:00")] {
                let node = compile(&Expr::Leaf { col: Some(1), op: "date".into(), value: value.clone() }, b',', Hints::default()).unwrap();
                let got = scan(cx, None, None, |id, row| eval(&node, row, b',').then_some(id)).unwrap().unwrap();
                assert!(got == want, "{value}: {} rows, want {}", got.len(), want.len());
            }
            // One value names its whole unit: the hour 12:00 to 12:59:59.9999999.
            let node = compile(&Expr::Leaf { col: Some(1), op: "date".into(), value: format!("{a} 12") }, b',', Hints::default()).unwrap();
            let hour = scan(cx, None, None, |id, row| eval(&node, row, b',').then_some(id)).unwrap().unwrap();
            let prefix = format!("{a} 12:");
            let hour_want = scan(cx, None, None, |id, row| field(row, 1).starts_with(prefix.as_bytes()).then_some(id)).unwrap().unwrap();
            assert!(hour == hour_want && !hour.is_empty());
            assert!(date_range("2026-01-02 10:00..2026-01-01 09:00").is_err() && date_range("2026-01 10:00").is_err() && date_range("2026-01-01 25:00").is_err());
            assert_eq!(days.iter().map(|d| d.1).sum::<u64>(), cx.idx.rows() as u64);
            for &(day, n) in days.iter().take(3) {
                let (y, m, d) = civil_from_days(day);
                let text = format!("{y:04}-{m:02}-{d:02}");
                let by_text = scan(cx, None, None, |id, row| field(row, 1).starts_with(text.as_bytes()).then_some(id)).unwrap().unwrap();
                for value in [text.clone(), format!("{d:02}/{m:02}/{y:04}"), format!("{text}..{text}")] {
                    let node = compile(&Expr::Leaf { col: Some(1), op: "date".into(), value: value.clone() }, b',', Hints::default()).unwrap();
                    let by_date = scan(cx, None, None, |id, row| eval(&node, row, b',').then_some(id)).unwrap().unwrap();
                    assert!(by_date == by_text && by_date.len() as u64 == n, "{value}");
                }
            }
            let (y, m, _) = civil_from_days(days[0].0);
            let node = compile(&Expr::Leaf { col: Some(1), op: "date".into(), value: format!("{y:04}-{m:02}") }, b',', Hints::default()).unwrap();
            let month = scan(cx, None, None, |id, row| eval(&node, row, b',').then_some(id)).unwrap().unwrap();
            let want: u64 = days.iter().filter(|d| civil_from_days(d.0).0 == y && civil_from_days(d.0).1 == m).map(|d| d.1).sum();
            assert_eq!(month.len() as u64, want);
            assert!(compile(&Expr::Leaf { col: Some(1), op: "date".into(), value: "yesterday".into() }, b',', Hints::default()).is_err());
        });
    }

    #[test]
    fn value_counts_match_reference() {
        with_file(|cx| {
            let (fast, capped) = count_values(cx, None, 4, 100_000).unwrap();
            let mut slow = std::collections::HashMap::<Vec<u8>, u64>::new();
            for v in scan(cx, None, None, |_, row| Some(field(row, 4).to_vec())).unwrap().unwrap() {
                *slow.entry(v).or_default() += 1;
            }
            assert!(!capped && fast.len() == slow.len());
            assert!(fast.iter().all(|(k, n)| slow.get(&k[..]) == Some(n)));
            assert!(fast.windows(2).all(|w| w[0].1 >= w[1].1));
        });
    }
}
