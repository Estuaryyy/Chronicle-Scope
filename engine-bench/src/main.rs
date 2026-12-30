mod check;
mod engine;
mod gen;

use engine::*;
use rayon::prelude::*;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const USAGE: &str = "\
csbench gen   <file> <size-GB> [--seed N]
csbench check <file> [--direct]
csbench bench <file> [--direct] [--threads N]
              [--num-col EventId --num-val 4688] [--text-col Payload --text-val powershell]
              [--user-col UserName --user-val adm] [--time-col TimeCreated]

--direct   read without the Windows file cache (speed of a first read from disk)";

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(|s| s.as_str())
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn line(name: &str, d: Duration, detail: String) {
    println!("{:<46} {:>9.1} ms   {}", name, ms(d), detail);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match (args.first().map(|s| s.as_str()), args.get(1)) {
        (Some("gen"), Some(path)) => run_gen(path, &args),
        (Some("check"), Some(path)) => check::run(path, args.iter().any(|a| a == "--direct")).map(|ok| {
            println!("{}", if ok { "\nAll checks passed." } else { "\nSOME CHECKS FAILED." });
            if !ok {
                std::process::exit(1);
            }
        }),
        (Some("bench"), Some(path)) => run_bench(path, &args),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    if let Err(e) = r {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run_gen(path: &str, args: &[String]) -> io::Result<()> {
    let gb: f64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1.0);
    let seed: u64 = opt(args, "--seed").and_then(|s| s.parse().ok()).unwrap_or(2026);
    let t = Instant::now();
    let (rows, bytes) = gen::generate(path, (gb * (1u64 << 30) as f64) as u64, seed)?;
    println!("{rows} rows, {bytes} bytes, {:.1} s", t.elapsed().as_secs_f64());
    Ok(())
}

fn run_bench(path: &str, args: &[String]) -> io::Result<()> {
    let direct = args.iter().any(|a| a == "--direct");
    if let Some(n) = opt(args, "--threads").and_then(|s| s.parse().ok()) {
        rayon::ThreadPoolBuilder::new().num_threads(n).build_global().unwrap();
    }
    let never = AtomicBool::new(false);

    // Open and show the first screen.
    let t = Instant::now();
    let src = Source::open(path, direct)?;
    let mut buf = AlignedBuf::new();
    let head = src.read(0, src.len.min(1 << 20), &mut buf)?;
    let (mut inq, mut lines, mut end) = (false, 0, 0);
    for p in memchr::memchr2_iter(b'"', b'\n', head) {
        if head[p] == b'"' {
            inq = !inq;
        } else if !inq {
            lines += 1;
            end = p + 1;
            if lines == 101 {
                break;
            }
        }
    }
    let first_screen = String::from_utf8_lossy(&head[..end]).len();
    let d_open = t.elapsed();

    let gib = src.len as f64 / (1u64 << 30) as f64;
    println!("file     {path}");
    println!("size     {:.2} GiB", gib);
    println!("threads  {}", rayon::current_num_threads());
    println!("reads    {}\n", if direct { "direct, Windows file cache bypassed" } else { "through the Windows file cache" });
    let rate = |d: Duration| format!("{:.2} GiB/s", gib / d.as_secs_f64());
    line("open + first 100 rows", d_open, format!("{first_screen} bytes decoded"));

    let t = Instant::now();
    let idx = build_index(&src)?;
    let d = t.elapsed();
    line("row index", d, format!("{} rows, {} MB in RAM, {}", idx.rows(), idx.starts.len() * 8 >> 20, rate(d)));

    // Columns by name.
    let hdr = src.read(idx.starts[0], idx.starts[1], &mut buf)?;
    let names: Vec<String> = fields(trim_eol(hdr)).map(|f| String::from_utf8_lossy(f).into_owned()).collect();
    let col = |flag: &str, default: &str| -> io::Result<usize> {
        let want = opt(args, flag).unwrap_or(default);
        names.iter().position(|n| n.eq_ignore_ascii_case(want)).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("no column '{want}' (set {flag}); columns: {}", names.join(", ")))
        })
    };
    let (c_num, c_text, c_user, c_time) =
        (col("--num-col", "EventId")?, col("--text-col", "Payload")?, col("--user-col", "UserName")?, col("--time-col", "TimeCreated")?);
    let v_num = opt(args, "--num-val").unwrap_or("4688");
    let v_text = opt(args, "--text-val").unwrap_or("powershell");
    let v_user = opt(args, "--user-val").unwrap_or("adm");

    let run = |name: String, conds: Vec<Cond>| -> io::Result<()> {
        let t = Instant::now();
        let hits = filter(&src, &idx, &conds, &never)?.unwrap();
        let d = t.elapsed();
        line(&name, d, format!("{} rows match, {}", hits.len(), rate(d)));
        Ok(())
    };
    println!();
    run(format!("{} contains {v_num}", names[c_num]), vec![cond(Some(c_num), v_num, false)])?;
    run(format!("{} contains {v_text}", names[c_text]), vec![cond(Some(c_text), v_text, false)])?;
    run(format!("{} NOT contains {v_user}", names[c_user]), vec![cond(Some(c_user), v_user, true)])?;
    run(
        "the three conditions above, AND".to_string(),
        vec![cond(Some(c_num), v_num, false), cond(Some(c_user), v_user, true), cond(Some(c_text), v_text, false)],
    )?;
    run(format!("any column contains {v_text}"), vec![cond(None, v_text, false)])?;
    run("any column contains zzqqxx (no match)".to_string(), vec![cond(None, "zzqqxx", false)])?;

    println!();
    let t = Instant::now();
    let mut keys = extract(&src, &idx, c_time, parse_time)?;
    let d1 = t.elapsed();
    let t = Instant::now();
    keys.par_sort_unstable();
    let d2 = t.elapsed();
    let unparsed = keys.iter().take_while(|k| k.0 == i64::MIN).count();
    line(
        &format!("sort by {} (all rows)", names[c_time]),
        d1 + d2,
        format!("read {:.0} ms + sort {:.0} ms, {} MB keys, {} unparsed", ms(d1), ms(d2), keys.len() * 16 >> 20, unparsed),
    );
    drop(keys);

    let t = Instant::now();
    let mut keys = extract(&src, &idx, c_user, prefix_key)?;
    let d1 = t.elapsed();
    let t = Instant::now();
    keys.par_sort_unstable();
    let d2 = t.elapsed();
    let ties = keys.windows(2).filter(|w| w[0].0 == w[1].0).count();
    line(
        &format!("sort by {} (16-byte prefix)", names[c_user]),
        d1 + d2,
        format!("read {:.0} ms + sort {:.0} ms, {} rows share a prefix with a neighbour", ms(d1), ms(d2), ties),
    );
    drop(keys);

    println!();
    for c in [c_user, c_num, c_text] {
        let t = Instant::now();
        let (map, capped) = distinct(&src, &idx, c, 1_000_000)?;
        let d = t.elapsed();
        line(
            &format!("distinct values of {}", names[c]),
            d,
            format!("{} values{}", map.len(), if capped { " (stopped at the 1,000,000 cap)" } else { "" }),
        );
    }

    // Scrolling: 100 consecutive rows at 50 random places.
    println!();
    let mut rng = gen::Rng(7);
    let (mut total, mut worst) = (Duration::ZERO, Duration::ZERO);
    if idx.rows() > 100 {
        for _ in 0..50 {
            let lo = 1 + rng.below(idx.rows() as u64 - 100) as usize;
            let t = Instant::now();
            let data = src.read(idx.starts[lo], idx.starts[lo + 100], &mut buf)?;
            let mut cells = 0;
            for r in lo..lo + 100 {
                let row = &data[(idx.starts[r] - idx.starts[lo]) as usize..(idx.starts[r + 1] - idx.starts[lo]) as usize];
                cells += fields(trim_eol(row)).map(|f| String::from_utf8_lossy(f).len()).count();
            }
            std::hint::black_box(cells);
            let d = t.elapsed();
            total += d;
            worst = worst.max(d);
        }
        line("fetch 100 rows at a random place", total / 50, format!("average of 50, worst {:.2} ms", ms(worst)));
    }

    // Cancel: stop a full scan 150 ms after it starts.
    let stop = AtomicBool::new(false);
    let conds = vec![cond(Some(c_user), "zzqqxx", true)];
    let (done, d) = std::thread::scope(|s| {
        let h = s.spawn(|| filter(&src, &idx, &conds, &stop));
        std::thread::sleep(Duration::from_millis(150));
        let t = Instant::now();
        stop.store(true, Ordering::Relaxed);
        let r = h.join().unwrap();
        (r, t.elapsed())
    });
    let done = done?;
    line("cancel a running scan", d, if done.is_some() { "scan had already finished".into() } else { "time from cancel to stop".into() });
    Ok(())
}
