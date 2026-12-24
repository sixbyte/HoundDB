use hounddb::{db::*, feed, fields, search, server};
use std::{io::Write, path::Path, sync::{atomic::AtomicBool, Arc}, time::{Duration, Instant}};

fn die(e: impl std::fmt::Display) -> ! { eprintln!("error: {e}"); std::process::exit(1) }
/// Run `f` 11 times including open; print the median and the bytes read by one run.
fn bench<T>(dir: &str, f: impl Fn(&Db) -> T) -> (T, String) {
    let mut last = None;
    let mut ts: Vec<f64> = (0..11).map(|_| {
        let t = Instant::now();
        let s = Db::open(Path::new(dir)).unwrap_or_else(|e| die(e));
        let r = f(&s);
        let q = t.elapsed().as_secs_f64() * 1e3;
        last = Some((r, s.bytes(), s.reads()));
        q
    }).collect();
    ts.sort_by(|a, b| a.total_cmp(b));
    let (r, b, n) = last.unwrap();
    (r, format!("time={:.2}ms bytes={b} reads={n}", ts[5]))
}
/// A partial answer is still printed, but the exit code and stderr say so.
fn report(bad: &[String]) { if !bad.is_empty() { bad.iter().for_each(|b| eprintln!("DAMAGED: {b}")); std::process::exit(2) } }

/// Options that say what `serve` and `expire` may remove, taken out of the arguments. The other options are returned.
fn keep(a: &mut Vec<String>) -> (Keep, Vec<(String, Option<f64>)>) {
    let (mut k, mut rest, mut i) = (Keep::default(), vec![], 0);
    while i < a.len() {
        if !a[i].starts_with("--") { i += 1; continue }
        let o = a.remove(i);
        if o == "--dry-run" { rest.push((o, None)); continue }
        if i == a.len() { die(format!("{o} needs a value")) }
        let v = a.remove(i);
        let n = || v.parse::<f64>().ok().filter(|x| *x > 0.0 && x.is_finite()).unwrap_or_else(|| die(format!("{o}: bad number: {v}")));
        match &o[..] {
            "--keep-days" => k.age = Some(Duration::try_from_secs_f64(n() * 86400.0).unwrap_or_else(|_| die(format!("{o}: bad number: {v}")))),
            "--max-gb" => k.bytes = Some((n() * 1e9) as u64),
            "--guard" => k.guard = Some(v.into()),
            "--min-free-gb" => { let x = n(); rest.push((o, Some(x))) }
            _ => die(format!("unknown option {o}")),
        }
    }
    (k, rest)
}

fn main() {
    let mut a: Vec<String> = std::env::args().collect();
    let (keep, opts) = if matches!(a.get(1).map(|s| &s[..]), Some("serve" | "expire")) { keep(&mut a) } else { Default::default() };
    let num = |i: usize, d: f64| a.get(i).map_or(d, |x| x.parse().unwrap_or_else(|_| die(format!("bad number: {x}"))));
    match (a.get(1).map(|s| s.as_str()), a.len()) {
        (Some("ingest"), 4..) => { Writer::open(Path::new(&a[3]), (num(4, 16.0) * 1048576.0) as usize).and_then(|mut w| { if a.len() > 5 { w.threads = num(5, 1.0) as usize } w.ingest(Path::new(&a[2])) }).unwrap_or_else(|e| die(e)); }
        (Some("serve"), 4..) => {
            let l = std::net::TcpListener::bind(&a[3]).unwrap_or_else(|e| die(e));
            let cfg = server::Cfg { part: (num(4, 128.0) * 1048576.0) as u64, cell: (num(5, 16.0) * 1048576.0) as usize, age: Duration::from_secs_f64(num(6, 60.0)), fan: num(7, 8.0) as usize, keep, min_free: opts.iter().find_map(|o| o.1).map_or(0, |x| (x * 1e9) as u64) };
            if opts.iter().any(|o| o.0 == "--dry-run") { die("--dry-run is for expire") }
            if cfg.keep.guard.is_some() && !cfg.keep.any() { die("--guard needs --keep-days or --max-gb") }
            server::serve(Path::new(&a[2]), l, cfg, Arc::new(AtomicBool::new(false))).unwrap_or_else(|e| die(e));
        }
        (Some("send"), 5..) => {
            let d = std::fs::read(&a[4]).unwrap_or_else(|e| die(e));
            if d.last().is_some_and(|&c| c != b'\n') { die("the log must end with a newline") }
            let t = Instant::now();
            let r = server::send(&a[2], num(3, 0.0) as u64, &server::batches(&d, (num(5, 1024.0) * 1024.0) as usize), num(6, 8.0) as u64, &AtomicBool::new(false));
            println!("{r:?} {:.0} MB/s", d.len() as f64 / 1e6 / t.elapsed().as_secs_f64());
        }
        (Some("feed"), 4..) => {
            let l = std::net::TcpListener::bind(&a[3]).unwrap_or_else(|e| die(e));
            feed::serve(Path::new(&a[2]), l, Arc::new(AtomicBool::new(false))).unwrap_or_else(|e| die(e));
        }
        (Some("tail"), 3..) => {
            let mut pos = a.get(3).map_or(0, |p| if p == "end" { feed::END } else { p.parse().unwrap_or_else(|_| die(format!("bad position: {p}"))) });
            let mut id = a.get(4).map(|x| u64::from_str_radix(x, 16).unwrap_or_else(|_| die(format!("bad store id: {x}"))));
            let (mut o, mut told) = (std::io::stdout().lock(), None);
            loop {
                let e = (|| -> Result<(), feed::Error> {
                    let mut c = feed::Client::open(&a[2], pos, id)?;
                    (pos, id) = (c.start, Some(c.store));
                    loop {
                        match c.next()? {
                            feed::Event::Lines(at, d) => { o.write_all(&d).and_then(|_| o.flush()).unwrap_or_else(|e| die(e)); pos = at + d.len() as u64 }
                            feed::Event::Idle(_) => if told != Some(pos) { eprintln!("store={:016x} position={pos}", c.store); told = Some(pos) },
                        }
                    }
                })().unwrap_err();
                match e {
                    feed::Error::Stop(s) => {
                        eprintln!("stopped at {}: {}{}", s.at, s.msg, if s.next > 0 { format!(" (readable again from {})", s.next) } else { String::new() });
                        std::process::exit(if s.code == feed::DAMAGED { 2 } else { 1 })
                    }
                    feed::Error::Lost(_) => std::thread::sleep(Duration::from_millis(200)),
                }
            }
        }
        (Some("verify"), 4..) => {
            let raw = std::fs::read(&a[2]).unwrap_or_else(|e| die(e));
            let (mut p, t, mut same) = (0, Instant::now(), true);
            report(&Db::open(Path::new(&a[3])).unwrap_or_else(|e| die(e)).dump(|b| { same &= raw.get(p..p + b.len()) == Some(b); p += b.len() }));
            if !same || p != raw.len() { die("content differs") }
            println!("verify: OK, {p} bytes identical, {:.0} MB/s", p as f64 / 1e6 / t.elapsed().as_secs_f64());
        }
        (Some("dump"), 3..) => { let mut o = std::io::stdout().lock(); report(&Db::open(Path::new(&a[2])).unwrap_or_else(|e| die(e)).dump(|b| o.write_all(b).unwrap_or_else(|e| die(e)))) }
        (Some("find"), 4..) => for t in &a[3..] {
            let (f, s) = bench(&a[2], |s| s.find(t.as_bytes()));
            println!("find {t}: rows={} cells={} {s}", f.lines.len(), f.cells);
            if std::env::var("SHOW").is_ok() { f.lines.iter().for_each(|l| println!("{}", String::from_utf8_lossy(l))) }
            report(&f.damaged);
        },
        (Some("count"), 5..) => {
            let ((n, o, bad), s) = bench(&a[2], |s| s.count(&a[3], a[4].as_bytes()));
            println!("count {}={}: {n} cells_opened={o} {s}", a[3], a[4]);
            report(&bad);
        }
        (Some("search"), 4..) => {
            let mut o = search::Options::default();
            let (mut json, mut time, mut defs) = (false, false, None);
            let mut it = a[4..].iter();
            while let Some(k) = it.next() {
                let mut v = || it.next().unwrap_or_else(|| die(format!("{k} needs a value"))).as_str();
                let n = |v: &str| v.parse::<f64>().ok().filter(|x| *x >= 0.0).unwrap_or_else(|| die(format!("bad number: {v}")));
                match &k[..] {
                    "--json" => json = true,
                    "--ignore-case" => o.ignore_case = true,
                    "--time" => time = true,
                    "--fields" => defs = Some(v().to_string()),
                    "--temp" => o.temp = Some(v().into()),
                    "--temp-keep-free-gb" => o.temp_keep_free = (n(v()) * 1e9) as u64,
                    "--temp-max-gb" => o.temp_max = (n(v()) * 1e9) as u64,
                    "--max-held" => o.max_held = v().parse().unwrap_or_else(|_| die("--max-held needs a number")),
                    "--lookups" => o.lookups = Some(v().into()),
                    "--threads" => o.threads = n(v()) as usize,
                    "--limit" => o.max_rows = match n(v()) as usize { 0 => usize::MAX, n => n },
                    "--timeout" => o.timeout = Some(Duration::from_secs_f64(n(v()))),
                    "--now" => { let t = v(); o.now = fields::parse_when(t.as_bytes()).unwrap_or_else(|| die(format!("bad time: {t}"))) }
                    "--tz" => { let t = v(); o.tz = fields::zone_offset(t).unwrap_or_else(|| die(format!("bad offset: {t}; use for example +09:00"))) }
                    _ => die(format!("unknown option {k}")),
                }
            }
            // A file next to the data describes it for every search.
            let file = defs.as_ref().map_or(Path::new(&a[2]).join("fields.conf"), |f| f.into());
            match std::fs::read_to_string(&file) {
                Ok(t) => o.defs = fields::Defs::parse(&t).unwrap_or_else(|e| die(format!("{}: {e}", file.display()))),
                Err(e) => if defs.is_some() || e.kind() != std::io::ErrorKind::NotFound { die(format!("{}: {e}", file.display())) },
            }
            let run = || Db::open(Path::new(&a[2])).and_then(|db| search::search(&db, &a[3], &o)).unwrap_or_else(|e| die(e));
            let r = if time {
                let mut last = None;
                let mut t: Vec<f64> = (0..11).map(|_| { let t = Instant::now(); last = Some(run()); t.elapsed().as_secs_f64() * 1e3 }).collect();
                t.sort_by(|a, b| a.total_cmp(b));
                eprintln!("time={:.2}ms", t[5]);
                last.unwrap()
            } else { run() };
            std::io::stdout().lock().write_all(&if json { r.json().into_bytes() } else { r.tsv() }).unwrap_or_else(|e| die(e));
            eprintln!("rows={} cells={}/{} bytes={}{}{}", r.rows.len(), r.cells_read, r.cells, r.bytes_read, if r.truncated { " TRUNCATED: there are more rows, see --limit" } else { "" }, if r.untimed > 0 { format!(" lines without a time, left out: {}", r.untimed) } else { String::new() });
            if let Some(s) = r.stopped { eprintln!("INCOMPLETE: {s}") }
            report(&r.damaged);
            if !r.complete() { std::process::exit(2) }
        }
        (Some("scrub"), 3..) => {
            let (n, fixed, bad) = scrub(Path::new(&a[2]), a.get(3).map(Path::new)).unwrap_or_else(|e| die(e));
            println!("scrub: files={n} repaired={} damaged={}", fixed.len(), bad.len());
            fixed.iter().for_each(|f| println!("repaired {f}"));
            report(&bad);
        }
        (Some("expire"), 3) => {
            if !keep.any() { die("say what to keep: --keep-days or --max-gb") }
            if opts.iter().any(|o| o.0 == "--min-free-gb") { die("--min-free-gb is for serve") }
            let dir = Path::new(&a[2]);
            // Opening for writing would create a store.
            if Manifest::load(dir).unwrap_or_else(|e| die(e)).is_none() { die("not a store") }
            let dry = !opts.is_empty();
            let x = Writer::open(dir, 16 << 20).and_then(|mut w| w.expire(&keep, now_ms(), dry)).unwrap_or_else(|e| die(e));
            println!("{}: parts={} rows={} raw={} stored={} start={}", if dry { "would remove" } else { "removed" }, x.parts, x.rows, x.raw, x.stored, x.start);
        }
        (Some("merge"), 3..) => {
            let mut w = Writer::open(Path::new(&a[2]), 16 << 20).unwrap_or_else(|e| die(e));
            let fan = num(3, 8.0) as usize;
            let (t, from, mut runs) = (Instant::now(), w.man.parts.len(), 0);
            if fan < 2 { die("fan must be at least 2") }
            while let Some(src) = w.merge_plan(fan, &Keep::default()) {
                let r = merge_parts(&w.dir, &src, &w.merge_name());
                if let Err(e) = &r { eprintln!("merge skipped: {e}") }
                w.install(&src, r.ok());
                runs += 1;
            }
            println!("merge: parts {from} -> {} in {runs} merges, {:.2}s", w.man.parts.len(), t.elapsed().as_secs_f64());
        }
        (Some("info"), 3..) => {
            let m = Manifest::load(Path::new(&a[2])).unwrap_or_else(|e| die(e)).unwrap_or_else(|| die("not a store"));
            println!("generation={} start={} parts={} rows={} raw={} stored={} next_wal={} clients={:?}", m.gen, m.start, m.parts.len(), m.parts.iter().map(|p| p.rows).sum::<u64>(), m.parts.iter().map(|p| p.raw).sum::<u64>(), m.parts.iter().flat_map(|p| &p.files).map(|f| f.1).sum::<u64>(), m.next_wal, m.clients);
        }
        _ => die("usage:
  ingest <log> <store> [cell_mb] [threads]               append a file as one atomic part (2 threads by default)
  serve  <store> <addr> [part_mb] [cell_mb] [max_age_s] [merge_fan]
         [--keep-days n] [--max-gb n] [--guard file] [--min-free-gb n]
                                                         receive batches with durable acknowledgements, remove old parts
  expire <store> [--keep-days n] [--max-gb n] [--guard file] [--dry-run]
                                                         remove old parts now
  send   <addr> <client_id> <log> [batch_kb] [window]
  feed   <store> <addr>                                  offer all durable lines, in order, to other programs
  tail   <addr> [position|end] [store_id]                print a feed from a position on and keep following it
  merge  <store> [fan]                                   join adjacent parts until none are left to join
  find   <store> <text>.. | count <store> <key> <value>
  search <store> <search> [--json] [--fields file] [--lookups dir] [--tz +09:00] [--now time] [--limit rows] [--ignore-case] [--timeout s] [--threads n] [--temp dir] [--temp-keep-free-gb n] [--temp-max-gb n] [--max-held n] [--time]
                                                         filter and aggregate with an SPL-like language, see docs/search.md
  verify <log> <store> | dump <store> | info <store> | scrub <store> [replica]"),
    }
}
