//! Correctness check: a slow, single-threaded, byte-by-byte CSV reader is the
//! reference, and every result of the fast engine must equal its result.

use crate::engine::*;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::AtomicBool;

struct Rec {
    start: usize,
    fields: Vec<(usize, usize)>,
}

fn reference(data: &[u8]) -> Vec<Rec> {
    let n = data.len();
    let mut i = if data.starts_with(&[0xEF, 0xBB, 0xBF]) { 3 } else { 0 };
    let mut recs = Vec::new();
    let mut start = i;
    let mut fields = Vec::new();
    while i < n {
        let (s, mut e);
        if data[i] == b'"' {
            let mut j = i + 1;
            while j < n {
                if data[j] == b'"' {
                    if j + 1 < n && data[j + 1] == b'"' {
                        j += 2;
                        continue;
                    }
                    break;
                }
                j += 1;
            }
            s = i + 1;
            e = j.min(n);
            i = (j + 1).min(n);
            while i < n && data[i] != b',' && data[i] != b'\n' {
                i += 1;
            }
        } else {
            let mut j = i;
            while j < n && data[j] != b',' && data[j] != b'\n' {
                j += 1;
            }
            s = i;
            e = j;
            i = j;
            if e > s && data[e - 1] == b'\r' && (i >= n || data[i] == b'\n') {
                e -= 1;
            }
        }
        fields.push((s, e));
        if i >= n || data[i] == b'\n' {
            recs.push(Rec { start, fields: std::mem::take(&mut fields) });
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    recs
}

fn icontains(hay: &[u8], needle_lower: &[u8]) -> bool {
    memchr::memmem::find(&hay.to_ascii_lowercase(), needle_lower).is_some()
}

struct Spec {
    col: Option<usize>,
    needle: &'static str,
    negate: bool,
}

pub fn run(path: &str, direct: bool) -> io::Result<bool> {
    let data = std::fs::read(path)?;
    let recs = reference(&data);
    let cell = |r: &Rec, k: usize| r.fields.get(k).map_or(&[][..], |&(s, e)| &data[s..e]);
    let src = Source::open(path, direct)?;
    let idx = build_index(&src)?;
    let never = AtomicBool::new(false);
    let mut ok = true;
    let mut report = |name: &str, pass: bool, detail: String| {
        println!("{} {:<46} {}", if pass { "PASS" } else { "FAIL" }, name, detail);
        ok &= pass;
    };

    let ref_starts: Vec<u64> = recs.iter().map(|r| r.start as u64).collect();
    report(
        "record boundaries",
        ref_starts[..] == idx.starts[..idx.starts.len() - 1],
        format!("{} records incl. header", recs.len()),
    );
    let multiline = recs.iter().filter(|r| r.fields.iter().any(|&(s, e)| data[s..e].contains(&b'\n'))).count();

    // Every cell of every row, read back through the fast field splitter.
    let mut buf = AlignedBuf::new();
    let mut bad_cells = 0usize;
    for (lo, hi) in idx.blocks() {
        let base = idx.starts[lo];
        let block = src.read(base, idx.starts[hi], &mut buf)?;
        for r in lo..hi {
            let row = trim_eol(&block[(idx.starts[r] - base) as usize..(idx.starts[r + 1] - base) as usize]);
            let fast: Vec<&[u8]> = fields(row).collect();
            let slow: Vec<&[u8]> = (0..recs[r].fields.len()).map(|k| cell(&recs[r], k)).collect();
            if fast != slow {
                bad_cells += 1;
            }
        }
    }
    report("all cells of all rows", bad_cells == 0, format!("{} rows differ, {} rows hold a line break", bad_cells, multiline));

    let cases: Vec<(&str, Vec<Spec>)> = vec![
        ("EventId contains 4688", vec![Spec { col: Some(2), needle: "4688", negate: false }]),
        ("Payload contains powershell", vec![Spec { col: Some(5), needle: "powershell", negate: false }]),
        ("UserName NOT contains adm", vec![Spec { col: Some(4), needle: "adm", negate: true }]),
        (
            "EventId 4688 AND NOT adm AND powershell",
            vec![
                Spec { col: Some(2), needle: "4688", negate: false },
                Spec { col: Some(4), needle: "adm", negate: true },
                Spec { col: Some(5), needle: "powershell", negate: false },
            ],
        ),
        ("any column contains powershell", vec![Spec { col: None, needle: "powershell", negate: false }]),
        ("any column contains second line", vec![Spec { col: None, needle: "second line", negate: false }]),
        ("any column contains dll,Control", vec![Spec { col: None, needle: "dll,Control", negate: false }]),
        ("any column contains SRV-DC-01,adm (spans cells)", vec![Spec { col: None, needle: "SRV-DC-01,adm", negate: false }]),
        ("any column NOT contains exe", vec![Spec { col: None, needle: "exe", negate: true }]),
        ("any column contains zzqqxx (no match)", vec![Spec { col: None, needle: "zzqqxx", negate: false }]),
    ];
    for (name, specs) in &cases {
        let conds: Vec<Cond> = specs.iter().map(|s| cond(s.col, s.needle, s.negate)).collect();
        let fast = filter(&src, &idx, &conds, &never)?.unwrap();
        let lowered: Vec<Vec<u8>> = specs.iter().map(|s| s.needle.to_ascii_lowercase().into_bytes()).collect();
        let slow: Vec<u32> = (1..recs.len())
            .filter(|&r| {
                specs.iter().zip(&lowered).all(|(s, nl)| {
                    let hit = match s.col {
                        Some(k) => icontains(cell(&recs[r], k), nl),
                        None => (0..recs[r].fields.len()).any(|k| icontains(cell(&recs[r], k), nl)),
                    };
                    hit != s.negate
                })
            })
            .map(|r| r as u32)
            .collect();
        report(name, fast == slow, format!("{} rows (reference {})", fast.len(), slow.len()));
    }

    for (name, col) in [("distinct UserName", 4usize), ("distinct EventId", 2)] {
        let (fast, capped) = distinct(&src, &idx, col, 1_000_000)?;
        let mut slow: HashMap<&[u8], u64> = HashMap::new();
        for r in &recs[1..] {
            *slow.entry(cell(r, col)).or_default() += 1;
        }
        let same = !capped && fast.len() == slow.len() && fast.iter().all(|(k, v)| slow.get(&k[..]) == Some(v));
        report(name, same, format!("{} values", fast.len()));
    }

    let mut fast = extract(&src, &idx, 1, parse_time)?;
    fast.sort_unstable();
    let mut slow: Vec<(i64, u32)> = (1..recs.len()).map(|r| (parse_time(cell(&recs[r], 1)), r as u32)).collect();
    slow.sort_unstable();
    let unparsed = slow.iter().filter(|k| k.0 == i64::MIN).count();
    report("sort by TimeCreated", fast == slow, format!("{} rows, {} unparsed timestamps", fast.len(), unparsed));

    Ok(ok)
}
