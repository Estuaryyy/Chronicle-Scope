#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[allow(dead_code)]
#[path = "../../../engine-bench/src/engine.rs"]
mod engine;
mod query;

use engine::*;
use query::{Ctx, Expr, Progress};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;
use tauri::State;

type Res<T> = Result<T, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

struct Doc {
    path: String,
    src: Source,
    delim: u8,
    fingerprint: String,
    idx: OnceLock<Arc<Index>>,
    idx_error: Mutex<Option<String>>,
    /// Rows on screen, in display order. None means every row in file order.
    order: RwLock<Option<Arc<Vec<u32>>>>,
    /// One bit per column (the first 64): its dates are written month first.
    mdy: AtomicU64,
    /// One bit per column: bare numbers in it are timestamps (Unix time, FILETIME).
    epoch: AtomicU64,
    /// Set when the file is closed.
    gone: AtomicBool,
    /// Number of running requests the user is waiting for.
    busy: AtomicUsize,
    precount_ms: AtomicU64,
    /// Value lists of whole columns, counted once and kept while the file is open.
    values: Mutex<std::collections::HashMap<usize, ValueList>>,
    /// Results of recent filters, newest first. A new filter that only adds
    /// conditions to one of them scans that result, not the file.
    filtered: Mutex<Vec<Cached>>,
    tags: Mutex<BTreeSet<u32>>,
    cancel: Mutex<Arc<AtomicBool>>,
    progress: Progress,
}

/// The rows that satisfy a set of conditions (each one as JSON, sorted).
struct Cached {
    keys: Vec<String>,
    rows: Arc<Vec<u32>>,
}

/// Row ids kept across all cached filter results (4 bytes each).
const CACHE_IDS: usize = 64_000_000;

#[derive(Default)]
struct AppState {
    docs: Mutex<HashMap<u32, Arc<Doc>>>,
    next: AtomicU32,
}

fn doc(state: &State<AppState>, id: u32) -> Res<Arc<Doc>> {
    state.docs.lock().unwrap().get(&id).cloned().ok_or_else(|| "file is closed".to_string())
}

// ---------------------------------------------------------------- data folder

/// Everything the app writes lives in `data` next to the executable.
fn data_dir() -> Res<PathBuf> {
    let exe = std::env::current_exe().map_err(err)?;
    let dir = exe.parent().ok_or("no exe folder")?.join("data");
    std::fs::create_dir_all(dir.join("sessions")).map_err(err)?;
    Ok(dir)
}

fn fingerprint(path: &str, src: &Source) -> String {
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in format!("{}|{}|{}", path.to_lowercase(), src.len, mtime).bytes() {
        h = (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

fn read_recent() -> Vec<String> {
    data_dir()
        .ok()
        .and_then(|d| std::fs::read_to_string(d.join("recent.json")).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

// ---------------------------------------------------------------- cells

/// A cell as text. `limit` > 0 cuts long cells for the grid.
fn cell_text(f: &[u8], quoted: bool, limit: usize) -> String {
    let cut = limit > 0 && f.len() > limit * 4;
    let bytes = if cut { &f[..limit * 4] } else { f };
    let mut s = String::from_utf8_lossy(bytes).into_owned();
    if quoted && s.contains("\"\"") {
        s = s.replace("\"\"", "\"");
    }
    if limit > 0 && (cut || s.len() > limit) {
        let mut e = limit.min(s.len());
        while !s.is_char_boundary(e) {
            e -= 1;
        }
        s.truncate(e);
        s.push('\u{2026}');
    }
    s
}

fn row_cells(row: &[u8], limit: usize, delim: u8) -> Vec<String> {
    fields_d(row, delim)
        .map(|f| {
            let off = f.as_ptr() as usize - row.as_ptr() as usize;
            cell_text(f, off > 0 && row[off - 1] == b'"', limit)
        })
        .collect()
}

// ---------------------------------------------------------------- commands

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OpenInfo {
    doc: u32,
    path: String,
    name: String,
    size: u64,
    columns: Vec<String>,
    preview: Vec<Vec<String>>,
    session: Option<String>,
    /// Anything unusual about the file, for the status bar.
    note: String,
}

/// UTF-16 files up to this size are decoded into memory when opened.
const UTF16_LIMIT: u64 = 4 << 30;

fn decode_utf16(path: &str, big_endian: bool) -> Res<Vec<u8>> {
    let raw = std::fs::read(path).map_err(err)?;
    let units = raw[2..].chunks_exact(2).map(|c| if big_endian { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) });
    let mut out = String::with_capacity(raw.len() / 2 + 16);
    out.extend(char::decode_utf16(units).map(|r| r.unwrap_or('\u{FFFD}')));
    Ok(out.into_bytes())
}

/// The separator that splits the header into the most cells.
fn detect_delimiter(header: &[u8]) -> u8 {
    let mut best = (b',', 1);
    for d in [b',', b'\t', b';', b'|'] {
        let n = fields_d(header, d).count();
        if n > best.1 {
            best = (d, n);
        }
    }
    best.0
}

#[tauri::command(async)]
fn open_file(state: State<AppState>, path: String) -> Res<OpenInfo> {
    let mut src = Source::open(&path, false).map_err(|e| format!("Cannot open {path}: {e}"))?;
    let mut buf = AlignedBuf::new();
    let mut notes: Vec<&str> = Vec::new();
    let bom = src.read(0, src.len.min(2), &mut buf).map_err(err)?.to_vec();
    if bom == [0xFF, 0xFE] || bom == [0xFE, 0xFF] {
        if src.len > UTF16_LIMIT {
            return Err("This UTF-16 file is larger than 4 GB. Convert it to UTF-8 first.".into());
        }
        // Decoded in memory only: nothing is written to disk.
        src = Source::from_bytes(decode_utf16(&path, bom[0] == 0xFE)?);
        notes.push("UTF-16, decoded in memory");
    }
    let head = src.read(0, src.len.min(2 << 20), &mut buf).map_err(err)?;
    let body = if head.starts_with(&[0xEF, 0xBB, 0xBF]) { &head[3..] } else { head };
    let mut recs: Vec<&[u8]> = Vec::new();
    let (mut inq, mut s) = (false, 0);
    for p in memchr::memchr2_iter(b'"', b'\n', body) {
        if body[p] == b'"' {
            inq = !inq;
        } else if !inq {
            recs.push(&body[s..=p]);
            s = p + 1;
            if recs.len() == 201 {
                break;
            }
        }
    }
    if recs.is_empty() {
        recs.push(body);
    }
    let delim = detect_delimiter(trim_eol(recs[0]));
    notes.push(match delim {
        b'\t' => "tab-separated",
        b';' => "semicolon-separated",
        b'|' => "pipe-separated",
        _ => "",
    });
    let columns = row_cells(trim_eol(recs[0]), 0, delim);
    let preview = recs[1..].iter().map(|r| row_cells(trim_eol(r), 400, delim)).collect();
    let note = notes.into_iter().filter(|n| !n.is_empty()).collect::<Vec<_>>().join(", ");

    let fp = fingerprint(&path, &src);
    let mut tags = BTreeSet::new();
    let mut session = None;
    if let Ok(dir) = data_dir() {
        if let Some(v) = std::fs::read_to_string(dir.join("sessions").join(format!("{fp}.json")))
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        {
            if let Some(a) = v["tags"].as_array() {
                tags = a.iter().filter_map(|x| x.as_u64()).map(|x| x as u32).collect();
            }
            if !v["ui"].is_null() {
                session = Some(v["ui"].to_string());
            }
        }
        let mut recent = read_recent();
        recent.retain(|p| !p.eq_ignore_ascii_case(&path));
        recent.insert(0, path.clone());
        recent.truncate(15);
        let _ = std::fs::write(dir.join("recent.json"), serde_json::to_string_pretty(&recent).unwrap_or_default());
    }

    let id = state.next.fetch_add(1, Ordering::Relaxed) + 1;
    let size = src.len;
    let d = Arc::new(Doc {
        path: path.clone(),
        src,
        delim,
        fingerprint: fp,
        idx: OnceLock::new(),
        idx_error: Mutex::new(None),
        order: RwLock::new(None),
        mdy: AtomicU64::new(0),
        epoch: AtomicU64::new(0),
        gone: AtomicBool::new(false),
        busy: AtomicUsize::new(0),
        precount_ms: AtomicU64::new(0),
        values: Mutex::new(std::collections::HashMap::new()),
        filtered: Mutex::new(Vec::new()),
        tags: Mutex::new(tags),
        cancel: Mutex::new(Arc::new(AtomicBool::new(false))),
        progress: Progress::default(),
    });
    state.docs.lock().unwrap().insert(id, d.clone());
    std::thread::spawn(move || match build_index(&d.src) {
        Ok(ix) => {
            let h = detect_hints(&d.src, &ix, d.delim);
            d.mdy.store(h.mdy, Ordering::Relaxed);
            d.epoch.store(h.epoch, Ordering::Relaxed);
            let _ = d.idx.set(Arc::new(ix));
            precount(&d);
        }
        Err(e) => *d.idx_error.lock().unwrap() = Some(e.to_string()),
    });

    let name = std::path::Path::new(&path).file_name().map_or(path.clone(), |n| n.to_string_lossy().into_owned());
    Ok(OpenInfo { doc: id, path, name, size, columns, preview, session, note })
}

/// Looks at about 2,000 rows spread over the file to learn, per column,
/// whether `01-02-2026`-style dates have the month first, and whether a column
/// whose title suggests time holds timestamps written as bare numbers.
fn detect_hints(src: &Source, idx: &Index, delim: u8) -> Hints {
    let rows = idx.rows();
    if rows == 0 {
        return Hints::default();
    }
    let mut buf = AlignedBuf::new();
    let mut named = 0u64;
    if let Ok(head) = src.read(idx.starts[0], idx.starts[1], &mut buf) {
        for (c, f) in fields_d(trim_eol(head), delim).take(64).enumerate() {
            if time_like_name(f) {
                named |= 1 << c;
            }
        }
    }
    let step = (rows / 2000).max(1);
    let mut votes: Vec<Option<bool>> = Vec::new();
    // Per column: (cells seen, cells that read as a numeric timestamp).
    let mut numeric = vec![(0u32, 0u32); 64];
    for id in (1..=rows).step_by(step) {
        let Ok(row) = src.read(idx.starts[id], idx.starts[id + 1], &mut buf) else { continue };
        for (c, f) in fields_d(trim_eol(row), delim).take(64).enumerate() {
            if votes.len() <= c {
                votes.resize(c + 1, None);
            }
            if votes[c].is_none() && f.len() >= 8 && f.len() <= 48 {
                votes[c] = month_first(std::iter::once(f));
            }
            if named >> c & 1 == 1 && !f.is_empty() {
                numeric[c].0 += 1;
                numeric[c].1 += parse_digits(f).is_some() as u32;
            }
        }
    }
    Hints {
        mdy: votes.iter().enumerate().fold(0, |m, (c, v)| if *v == Some(true) { m | 1 << c } else { m }),
        epoch: numeric.iter().enumerate().fold(0, |m, (c, n)| if n.0 > 0 && n.0 == n.1 { m | 1 << c } else { m }),
    }
}

fn hints(d: &Doc) -> Hints {
    Hints { mdy: d.mdy.load(Ordering::Relaxed), epoch: d.epoch.load(Ordering::Relaxed) }
}

/// Ticks as `YYYY-MM-DDThh:mm:ss`, the form a date-and-time input takes.
fn input_time(ticks: i64) -> String {
    let secs = ticks.div_euclid(10_000_000);
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
}

/// Returns the number of data rows once the row index is built.
#[tauri::command(async)]
fn wait_index(state: State<AppState>, doc: u32) -> Res<u64> {
    loop {
        let d = self::doc(&state, doc)?;
        if let Some(ix) = d.idx.get() {
            return Ok(ix.rows() as u64);
        }
        if let Some(e) = d.idx_error.lock().unwrap().clone() {
            return Err(e);
        }
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
}

#[derive(Serialize)]
struct RowOut {
    id: u32,
    tagged: bool,
    cells: Vec<String>,
}

#[tauri::command(async)]
fn fetch_rows(state: State<AppState>, doc: u32, start: u64, count: u32) -> Res<Vec<RowOut>> {
    let d = self::doc(&state, doc)?;
    let idx = d.idx.get().ok_or("index is not ready")?;
    let order = d.order.read().unwrap().clone();
    let total = order.as_ref().map_or(idx.rows(), |o| o.len()) as u64;
    let end = (start + count as u64).min(total);
    let mut buf = AlignedBuf::new();
    let mut out = Vec::with_capacity(end.saturating_sub(start) as usize);
    for i in start..end {
        let id = order.as_ref().map_or(i as u32 + 1, |o| o[i as usize]);
        let row = d.src.read(idx.starts[id as usize], idx.starts[id as usize + 1], &mut buf).map_err(err)?;
        let tagged = d.tags.lock().unwrap().contains(&id);
        out.push(RowOut { id, tagged, cells: row_cells(trim_eol(row), 400, d.delim) });
    }
    Ok(out)
}

#[tauri::command(async)]
fn fetch_cell(state: State<AppState>, doc: u32, row_id: u32, col: usize) -> Res<String> {
    let d = self::doc(&state, doc)?;
    let idx = d.idx.get().ok_or("index is not ready")?;
    if row_id as usize + 1 >= idx.starts.len() {
        return Err("no such row".into());
    }
    let mut buf = AlignedBuf::new();
    let row = d.src.read(idx.starts[row_id as usize], idx.starts[row_id as usize + 1], &mut buf).map_err(err)?;
    Ok(row_cells(trim_eol(row), 0, d.delim).into_iter().nth(col).unwrap_or_default())
}

#[derive(Deserialize)]
struct SortSpec {
    col: usize,
    desc: bool,
}

#[derive(Serialize)]
struct ViewInfo {
    rows: u64,
    ms: f64,
    cancelled: bool,
}

/// Applies filter and sort. A newer call cancels the one in flight.
#[tauri::command(async)]
fn set_view(state: State<AppState>, doc: u32, expr: Option<Expr>, global: String, tagged: bool, sort: Vec<SortSpec>) -> Res<ViewInfo> {
    let d = self::doc(&state, doc)?;
    let _busy = Busy::new(&d.busy);
    let idx = d.idx.get().ok_or("index is not ready")?.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    std::mem::replace(&mut *d.cancel.lock().unwrap(), cancel.clone()).store(true, Ordering::Relaxed);
    let t = Instant::now();
    let stopped = || Ok(ViewInfo { rows: 0, ms: 0.0, cancelled: true });
    let mdy = hints(&d);
    let cx = Ctx { src: &d.src, idx: &idx, delim: d.delim, hints: mdy, cancel: &cancel, prog: &d.progress };

    // The filter as a list of conditions that must all hold.
    let mut conds: Vec<(String, Expr)> = Vec::new();
    let mut add = |e: Expr| -> Res<()> {
        let key = serde_json::to_string(&e).map_err(err)?;
        if !conds.iter().any(|c| c.0 == key) {
            conds.push((key, e));
        }
        Ok(())
    };
    match expr {
        Some(Expr::And { items }) => {
            for e in items {
                add(e)?;
            }
        }
        Some(e) => add(e)?,
        None => {}
    }
    if !global.is_empty() {
        add(Expr::Leaf { col: None, op: "contains".into(), value: global })?;
    }
    let mut keys: Vec<String> = conds.iter().map(|c| c.0.clone()).collect();
    keys.sort();

    // An earlier result with the same conditions is reused as it is. One with
    // fewer conditions is narrowed by the rest, which only reads its rows.
    let (exact, base) = {
        let cache = d.filtered.lock().unwrap();
        let exact = cache.iter().find(|c| c.keys == keys).map(|c| c.rows.clone());
        let base = cache
            .iter()
            .filter(|c| c.rows.len() <= idx.rows() / 4 && c.keys.iter().all(|k| keys.binary_search(k).is_ok()))
            .min_by_key(|c| c.rows.len())
            .map(|c| (c.keys.clone(), c.rows.clone()));
        (exact, base)
    };
    // Shares of the progress bar: one part for the filter scan, more for each sort column.
    let scan_w = if exact.is_none() && !conds.is_empty() { 1.0 } else { 0.0 };
    let all_w: f64 = scan_w + 1.6 * sort.len().min(3) as f64;
    d.progress.stage(0.0, if all_w > 0.0 { scan_w / all_w } else { 1.0 });
    let mut rows: Option<Arc<Vec<u32>>> = match exact {
        Some(r) => Some(r),
        None if conds.is_empty() => None,
        None => {
            let found = match base {
                Some((have, rows)) => {
                    let rest: Vec<Expr> = conds.iter().filter(|c| !have.contains(&c.0)).map(|c| c.1.clone()).collect();
                    let node = query::compile(&Expr::And { items: rest }, d.delim, mdy)?;
                    query::scan(cx, Some(&rows), None, |id, row| query::eval(&node, row, d.delim).then_some(id)).map_err(err)?
                }
                None => {
                    let node = query::compile(&Expr::And { items: conds.iter().map(|c| c.1.clone()).collect() }, d.delim, mdy)?;
                    query::scan(cx, None, query::driver(&node), |id, row| query::eval(&node, row, d.delim).then_some(id)).map_err(err)?
                }
            };
            let Some(found) = found else { return stopped() };
            let found = Arc::new(found);
            let mut cache = d.filtered.lock().unwrap();
            cache.insert(0, Cached { keys, rows: found.clone() });
            let mut ids = 0;
            cache.retain(|c| {
                ids += c.rows.len();
                ids <= CACHE_IDS || c.rows.len() == found.len() && Arc::ptr_eq(&c.rows, &found)
            });
            cache.truncate(6);
            Some(found)
        }
    };
    if cancel.load(Ordering::Relaxed) {
        return stopped();
    }

    if tagged {
        let tags = d.tags.lock().unwrap();
        rows = Some(Arc::new(match &rows {
            Some(r) => r.iter().copied().filter(|id| tags.contains(id)).collect(),
            None => tags.iter().copied().filter(|&id| (id as usize) <= idx.rows()).collect(),
        }));
    }
    if !sort.is_empty() {
        d.progress.stage(scan_w / all_w, 1.0);
        let specs: Vec<(usize, bool)> = sort.iter().map(|s| (s.col, s.desc)).collect();
        let sorted = query::sort_view(cx, rows.as_deref().map(|v| v.as_slice()), &specs).map_err(err)?;
        let Some(sorted) = sorted else { return stopped() };
        rows = Some(Arc::new(sorted));
    }
    if cancel.load(Ordering::Relaxed) {
        return stopped();
    }
    let n = rows.as_ref().map_or(idx.rows(), |r| r.len()) as u64;
    *d.order.write().unwrap() = rows;
    Ok(ViewInfo { rows: n, ms: t.elapsed().as_secs_f64() * 1000.0, cancelled: false })
}

#[derive(Serialize)]
#[derive(Clone)]
struct ValueList {
    /// (value, rows) pairs, most frequent first.
    values: Vec<(String, u64)>,
    /// More distinct values exist than were collected.
    capped: bool,
    /// For a column of timestamps: (`YYYY-MM-DD`, rows) in date order, and
    /// `values` then holds only what is not a date (blank cells).
    days: Option<Vec<(String, u64)>>,
    /// The timestamps give a time of day, so a from-to range by hour and minute makes sense.
    clock: bool,
    /// Earliest and latest timestamp of the column, as `YYYY-MM-DDThh:mm:ss`.
    span: Option<(String, String)>,
    ms: f64,
}

/// Distinct values of one column with counts. With `all`, over the whole file:
/// counted once per column and then answered from memory (the header's value
/// list). Otherwise over the rows on screen (the group panel).
#[tauri::command(async)]
fn column_values(state: State<AppState>, doc: u32, col: usize, all: bool) -> Res<ValueList> {
    let d = self::doc(&state, doc)?;
    let _busy = Busy::new(&d.busy);
    if all {
        if let Some(list) = d.values.lock().unwrap().get(&col) {
            return Ok(ValueList { ms: 0.0, ..list.clone() });
        }
        let list = count_column(&d, col, None)?;
        d.values.lock().unwrap().insert(col, list.clone());
        return Ok(list);
    }
    let order = d.order.read().unwrap().clone();
    // The scan wants ascending row ids; a sorted view is put back in file order.
    let view: Option<Vec<u32>> = order.map(|o| {
        let mut v = o.to_vec();
        if !v.windows(2).all(|w| w[0] < w[1]) {
            v.sort_unstable();
        }
        v
    });
    count_column(&d, col, view)
}

fn days_list(found: query::DayCount, t: Instant) -> ValueList {
    let span = (found.min <= found.max).then(|| (input_time(found.min), input_time(found.max)));
    let days = found
        .days
        .into_iter()
        .map(|(day, n)| {
            let (y, m, dd) = civil_from_days(day);
            (format!("{y:04}-{m:02}-{dd:02}"), n)
        })
        .collect();
    let values = if found.other > 0 { vec![(String::new(), found.other)] } else { Vec::new() };
    ValueList { values, capped: false, days: Some(days), clock: found.clock, span, ms: t.elapsed().as_secs_f64() * 1000.0 }
}

fn values_list(list: Vec<(Box<[u8]>, u64)>, capped: bool, t: Instant) -> ValueList {
    let values = list.into_iter().take(VALUE_CAP).map(|(v, n)| (cell_text(&v, true, 2000), n)).collect();
    ValueList { values, capped, days: None, clock: false, span: None, ms: t.elapsed().as_secs_f64() * 1000.0 }
}

/// Most distinct values a column may have and still get a value list.
const VALUE_CAP: usize = 50_000;

fn count_column(d: &Doc, col: usize, view: Option<Vec<u32>>) -> Res<ValueList> {
    let idx = d.idx.get().ok_or("index is not ready")?.clone();
    let t = Instant::now();
    let never = AtomicBool::new(false);
    let quiet = Progress::default();
    let cx = Ctx { src: &d.src, idx: &idx, delim: d.delim, hints: hints(d), cancel: &never, prog: &quiet };
    if query::column_kind(cx, view.as_deref(), col).map_err(err)?.0 {
        return Ok(days_list(query::count_days(cx, view.as_deref(), col).map_err(err)?, t));
    }
    let (list, capped) = query::count_values(cx, view.as_deref(), col, VALUE_CAP).map_err(err)?;
    Ok(values_list(list, capped, t))
}

/// Counts every column once, right after the file is opened, so that the
/// filter popup of any column opens at once. Runs on its own threads (half of
/// the cores), waits while a filter, sort or count the user asked for is
/// running, and stops when the file is closed.
fn precount(d: &Doc) {
    let Some(idx) = d.idx.get().cloned() else { return };
    let t = Instant::now();
    let quiet = Progress::default();
    let cx = Ctx { src: &d.src, idx: &idx, delim: d.delim, hints: hints(d), cancel: &d.gone, prog: &quiet };
    let mut buf = AlignedBuf::new();
    let Ok(head) = d.src.read(idx.starts[0], idx.starts[1], &mut buf) else { return };
    let n = fields_d(trim_eol(head), d.delim).count();
    let time: Vec<bool> = (0..n).map(|c| idx.rows() > 0 && query::column_kind(cx, None, c).map_or(false, |k| k.0)).collect();
    let threads = (std::thread::available_parallelism().map_or(2, |p| p.get()) / 2).max(1);
    let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(threads).build() else { return };
    let pause = || {
        while d.busy.load(Ordering::Relaxed) > 0 && !d.gone.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    };
    let Ok(Some(all)) = pool.install(|| query::count_all(cx, &time, VALUE_CAP, &pause)) else { return };
    let mut keep = d.values.lock().unwrap();
    for (c, found) in all.into_iter().enumerate() {
        let list = match found {
            query::ColCount::Days(days) => days_list(days, t),
            query::ColCount::Values(list, capped) => values_list(list, capped, t),
        };
        keep.entry(c).or_insert(list);
    }
    d.precount_ms.store(t.elapsed().as_millis() as u64, Ordering::Relaxed);
}

/// Marks the file as busy with something the user is waiting for.
struct Busy<'a>(&'a AtomicUsize);

impl<'a> Busy<'a> {
    fn new(n: &'a AtomicUsize) -> Self {
        n.fetch_add(1, Ordering::Relaxed);
        Busy(n)
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Milliseconds the count of all columns took, 0 while it has not finished.
#[tauri::command]
fn precount_ms(state: State<AppState>, doc: u32) -> Res<u64> {
    Ok(self::doc(&state, doc)?.precount_ms.load(Ordering::Relaxed))
}
#[tauri::command]
fn cancel(state: State<AppState>, doc: u32) -> Res<()> {
    self::doc(&state, doc)?.cancel.lock().unwrap().store(true, Ordering::Relaxed);
    Ok(())
}

#[tauri::command]
fn progress(state: State<AppState>, doc: u32) -> Res<f64> {
    Ok(self::doc(&state, doc)?.progress.fraction())
}

/// Largest selection that can go to the clipboard.
const COPY_ROWS: u64 = 200_000;
const COPY_BYTES: usize = 64 << 20;

/// Rows `start..start+count` of the view, the given columns only, as
/// tab-separated text for the clipboard (cells with a tab, a line break or a
/// quote are quoted, the way Excel expects them).
#[tauri::command(async)]
fn copy_rows(state: State<AppState>, doc: u32, start: u64, count: u64, cols: Vec<usize>, header: bool) -> Res<String> {
    let d = self::doc(&state, doc)?;
    let idx = d.idx.get().ok_or("index is not ready")?;
    let too_big = || format!("Selection is too large to copy (limit {COPY_ROWS} rows or 64 MB). Use Export rows on screen instead.");
    if count > COPY_ROWS {
        return Err(too_big());
    }
    let order = d.order.read().unwrap().clone();
    let total = order.as_ref().map_or(idx.rows(), |o| o.len()) as u64;
    let end = (start + count).min(total);
    let mut buf = AlignedBuf::new();
    let mut out = String::new();
    let mut put = |out: &mut String, cells: Vec<String>| {
        for (k, &c) in cols.iter().enumerate() {
            if k > 0 {
                out.push('\t');
            }
            let v = cells.get(c).map_or("", |s| s.as_str());
            if v.contains(['\t', '\n', '\r', '"']) {
                out.push('"');
                out.push_str(&v.replace('"', "\"\""));
                out.push('"');
            } else {
                out.push_str(v);
            }
        }
        out.push_str("\r\n");
    };
    if header {
        let row = d.src.read(idx.starts[0], idx.starts[1], &mut buf).map_err(err)?;
        let row = row.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(row);
        put(&mut out, row_cells(trim_eol(row), 0, d.delim));
    }
    for i in start..end {
        let id = order.as_ref().map_or(i as u32 + 1, |o| o[i as usize]) as usize;
        let row = d.src.read(idx.starts[id], idx.starts[id + 1], &mut buf).map_err(err)?;
        put(&mut out, row_cells(trim_eol(row), 0, d.delim));
        if out.len() > COPY_BYTES {
            return Err(too_big());
        }
    }
    Ok(out)
}

/// App-wide settings (theme, sizes), kept next to the executable.
#[tauri::command]
fn load_settings() -> Option<String> {
    std::fs::read_to_string(data_dir().ok()?.join("settings.json")).ok()
}

#[tauri::command(async)]
fn save_settings(json: String) -> Res<()> {
    serde_json::from_str::<serde_json::Value>(&json).map_err(err)?;
    std::fs::write(data_dir()?.join("settings.json"), json).map_err(err)
}

/// Flips the tag of one row. Returns (now tagged, number of tagged rows).
#[tauri::command]
fn toggle_tag(state: State<AppState>, doc: u32, row_id: u32) -> Res<(bool, usize)> {
    let d = self::doc(&state, doc)?;
    let mut tags = d.tags.lock().unwrap();
    let on = if tags.remove(&row_id) { false } else { tags.insert(row_id) };
    Ok((on, tags.len()))
}

#[tauri::command]
fn tag_count(state: State<AppState>, doc: u32) -> Res<usize> {
    Ok(self::doc(&state, doc)?.tags.lock().unwrap().len())
}

/// Saves the UI state and the tags of one file next to the executable.
#[tauri::command(async)]
fn save_session(state: State<AppState>, doc: u32, ui: String) -> Res<()> {
    let d = self::doc(&state, doc)?;
    let ui: serde_json::Value = serde_json::from_str(&ui).map_err(err)?;
    let tags: Vec<u32> = d.tags.lock().unwrap().iter().copied().collect();
    let v = serde_json::json!({ "path": d.path, "ui": ui, "tags": tags });
    let file = data_dir()?.join("sessions").join(format!("{}.json", d.fingerprint));
    let tmp = file.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(&v).map_err(err)?).map_err(err)?;
    std::fs::rename(&tmp, &file).map_err(err)
}

/// Writes the rows on screen, in display order, as they are in the source.
#[tauri::command(async)]
fn export_view(state: State<AppState>, doc: u32, path: String) -> Res<u64> {
    let d = self::doc(&state, doc)?;
    if path.eq_ignore_ascii_case(&d.path) {
        return Err("Refusing to overwrite the source file.".into());
    }
    let idx = d.idx.get().ok_or("index is not ready")?;
    let order = d.order.read().unwrap().clone();
    let st = &idx.starts;
    let mut w = std::io::BufWriter::with_capacity(4 << 20, std::fs::File::create(&path).map_err(err)?);
    let mut buf = AlignedBuf::new();
    let mut put = |a: u64, b: u64| -> Res<()> {
        let mut at = a;
        while at < b {
            let end = (at + BLOCK).min(b);
            let data = d.src.read(at, end, &mut buf).map_err(err)?;
            w.write_all(data).map_err(err)?;
            at = end;
        }
        Ok(())
    };
    put(st[0], st[1])?;
    let n = match &order {
        None => {
            put(st[1], st[st.len() - 1])?;
            idx.rows()
        }
        Some(ids) => {
            // Runs of consecutive rows are copied with one read.
            let mut i = 0;
            while i < ids.len() {
                let mut j = i + 1;
                while j < ids.len() && ids[j] == ids[j - 1] + 1 && st[ids[j] as usize + 1] - st[ids[i] as usize] <= BLOCK {
                    j += 1;
                }
                put(st[ids[i] as usize], st[ids[j - 1] as usize + 1])?;
                i = j;
            }
            ids.len()
        }
    };
    drop(put);
    w.flush().map_err(err)?;
    Ok(n as u64)
}

#[tauri::command]
fn close_doc(state: State<AppState>, doc: u32) {
    if let Some(d) = state.docs.lock().unwrap().remove(&doc) {
        d.cancel.lock().unwrap().store(true, Ordering::Relaxed);
        d.gone.store(true, Ordering::Relaxed);
    }
}

#[tauri::command]
fn recent_files() -> Vec<String> {
    read_recent()
}

/// A file passed on the command line ("Open with").
#[tauri::command]
fn initial_file() -> Option<String> {
    std::env::args().nth(1).filter(|a| !a.starts_with('-'))
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            open_file,
            wait_index,
            fetch_rows,
            fetch_cell,
            set_view,
            column_values,
            precount_ms,
            cancel,
            progress,
            copy_rows,
            load_settings,
            save_settings,
            toggle_tag,
            tag_count,
            save_session,
            export_view,
            close_doc,
            recent_files,
            initial_file
        ])
        .run(tauri::generate_context!())
        .expect("error while running Chronicle Scope");
}
