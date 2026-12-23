//! Power-loss and bit-rot tests.
//!
//! `crash power <states> <seed> [skip]`: record every write and sync of a real run, cut it at a random point,
//! keep synced data, and drop, tear or reorder everything that was not synced. Then recover and compare
//! with what clients were told. `skip` removes one kind of sync from the record (wal, dir, part, manifest)
//! to show that the test would notice a missing one.
//! A feed reader follows the store until the cut: nothing it was given may be lost or change place afterwards.
//! `crash expire <states> <seed>`: the same as `power`, while the oldest parts are removed.
//! `crash rot <flips> <seed>`: damage one place at a time; every answer must be right or flagged.
use hounddb::{db::*, disk::{self, Op}, feed, server};
use std::{collections::{BTreeMap, HashMap}, net::TcpListener, panic, path::{Path, PathBuf}, sync::{atomic::{AtomicBool, Ordering}, Arc}, time::Duration};

struct R(u64);
impl R {
    fn n(&mut self, m: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        ((z ^ (z >> 31)) % m.max(1) as u64) as usize
    }
}

#[derive(Clone, Default)]
struct Inode { durable: Vec<u8>, pend: Vec<Op> }
#[derive(Clone, Debug)]
enum Ent { Link(PathBuf, Option<usize>), Unlink(PathBuf), Rename(PathBuf, PathBuf) }
/// `None` as an inode number means a directory.
type Names = BTreeMap<PathBuf, Option<usize>>;
#[derive(Clone, Default)]
struct Sim { inodes: Vec<Inode>, now: Names, durable: Names, pend: Vec<(PathBuf, Ent)> }

fn write(v: &mut Vec<u8>, op: &Op) {
    match op {
        Op::Write(_, o, d) => { let o = *o as usize; if v.len() < o + d.len() { v.resize(o + d.len(), 0) } v[o..o + d.len()].copy_from_slice(d) }
        Op::Truncate(_, n) => v.resize(*n as usize, 0),
        _ => {}
    }
}
fn ent(m: &mut Names, e: &Ent) {
    match e {
        Ent::Link(p, i) => { m.insert(p.clone(), *i); }
        Ent::Unlink(p) => { m.remove(p); }
        Ent::Rename(a, b) => if let Some(i) = m.remove(a) { m.insert(b.clone(), i); },
    }
}
impl Sim {
    fn entry(&mut self, e: Ent) {
        ent(&mut self.now, &e);
        let p = match &e { Ent::Link(p, _) | Ent::Unlink(p) | Ent::Rename(_, p) => p.parent().unwrap().to_path_buf() };
        self.pend.push((p, e));
    }
    fn apply(&mut self, op: &Op) {
        match op {
            Op::Create(p) => match self.now.get(p).copied().flatten() {
                Some(i) => self.inodes[i].pend.push(Op::Truncate(p.clone(), 0)),
                None => { self.inodes.push(Inode::default()); let i = self.inodes.len() - 1; self.entry(Ent::Link(p.clone(), Some(i))) }
            },
            Op::Write(p, ..) | Op::Truncate(p, _) => { let i = self.now[p].unwrap(); self.inodes[i].pend.push(op.clone()) }
            Op::Sync(p) => { let i = &mut self.inodes[self.now[p].unwrap()]; for o in std::mem::take(&mut i.pend) { write(&mut i.durable, &o) } }
            Op::Mkdir(p) => if !self.now.contains_key(p) { self.entry(Ent::Link(p.clone(), None)) },
            Op::Rename(a, b) => self.entry(Ent::Rename(a.clone(), b.clone())),
            Op::Remove(p) => self.entry(Ent::Unlink(p.clone())),
            Op::SyncDir(d) => {
                let (yes, no) = std::mem::take(&mut self.pend).into_iter().partition(|(p, _)| p == d);
                self.pend = no;
                let yes: Vec<(PathBuf, Ent)> = yes;
                yes.iter().for_each(|(_, e)| ent(&mut self.durable, e));
            }
            Op::Ack(..) => {}
        }
    }
    fn emit(&self, root: &Path, names: &Names, data: impl Fn(usize) -> Vec<u8>) {
        let _ = std::fs::remove_dir_all(root);
        std::fs::create_dir_all(root).unwrap();
        for (p, i) in names {
            // An entry whose parent directory was lost is lost as well.
            if p != root && !names.get(p.parent().unwrap()).is_some_and(|x| x.is_none()) && p.parent() != Some(root) { continue }
            match i { None => std::fs::create_dir_all(p).unwrap(), Some(i) => std::fs::write(p, data(*i)).unwrap() }
        }
    }
    /// The process died but the machine kept running: everything written is visible.
    fn killed(&self, root: &Path) { self.emit(root, &self.now, |i| { let n = &self.inodes[i]; let mut v = n.durable.clone(); n.pend.iter().for_each(|o| write(&mut v, o)); v }) }
    /// The machine lost power: unsynced changes survive arbitrarily.
    fn power(&self, root: &Path, r: &mut R) {
        let mut names = self.durable.clone();
        let mode = r.n(4);
        let cut = r.n(self.pend.len() + 1);
        for (k, (_, e)) in self.pend.iter().enumerate() {
            if match mode { 0 => false, 1 => true, 2 => k < cut, _ => r.n(2) == 0 } { ent(&mut names, e) }
        }
        let bits: Vec<(usize, usize, u64)> = self.inodes.iter().map(|n| (r.n(5), r.n(n.pend.len() + 1), r.0)).collect();
        self.emit(root, &names, |i| {
            let (n, (mode, cut, s)) = (&self.inodes[i], bits[i]);
            let (mut v, mut r) = (n.durable.clone(), R(s));
            for (k, o) in n.pend.iter().enumerate() {
                match mode {
                    0 => {}
                    1 => write(&mut v, o),
                    2 => if k < cut { write(&mut v, o) },
                    // Reordered: later writes may survive without earlier ones, leaving zeros behind.
                    3 => if r.n(2) == 0 { write(&mut v, o) },
                    // Torn: 512-byte sectors survive individually.
                    _ => if let Op::Write(p, at, d) = o { for (j, c) in d.chunks(512).enumerate() { if r.n(3) > 0 { write(&mut v, &Op::Write(p.clone(), at + j as u64 * 512, c.to_vec())) } } } else { write(&mut v, o) },
                }
            }
            v
        });
    }
}

fn batch(client: u64, seq: u64, r: &mut R) -> Vec<u8> {
    let n = 5 + r.n(60);
    let mut o = String::new();
    for i in 0..n {
        let u = r.n(40);
        o += &format!("{{\"time\":\"2025-12-{:02}T{:02}:{:02}:00.000Z\",\"event\":\"{}\",\"session\":\"{:08x}-0000-4000-8000-{:012x}\",\"asn\":{},\"result\":\"success\",\"tag\":\"c{client}-{seq}-{i}-{n}\",\"id\":\"{:016x}\"}}\n",
            1 + seq / 60 % 28, seq % 24, i % 60, ["SignIn", "MailRead", "New-InboxRule", "MailSend"][r.n(4)], u, client, 100 + r.n(3), r.n(usize::MAX));
    }
    o.into_bytes()
}
fn run(root: &Path, clients: &[Vec<Vec<u8>>], cfg: &server::Cfg, settle: bool) {
    let stop = Arc::new(AtomicBool::new(false));
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let (d, c, s) = (root.to_path_buf(), cfg.clone(), stop.clone());
    let h = std::thread::spawn(move || server::serve(&d, l, c, s).unwrap());
    std::thread::scope(|sc| for (i, b) in clients.iter().enumerate() {
        let a = &addr;
        sc.spawn(move || server::send(a, i as u64 + 1, &b.iter().map(|x| &x[..]).collect::<Vec<_>>(), 8, &AtomicBool::new(false)));
    });
    if settle { std::thread::sleep((cfg.age * 2).min(Duration::from_millis(400))) }
    stop.store(true, Ordering::Relaxed);
    h.join().unwrap();
}
/// The start-up path of the server: repair the log, then seal everything that was received.
fn recover(root: &Path, cell: usize, keep: &Keep) -> Result<BTreeMap<u64, u64>, String> {
    let mut w = Writer::open(root, cell)?;
    let (old, last) = w.recover()?;
    for n in old { w.seal(n)?; }
    if keep.any() {
        // Join first, so that joined parts are removed as well.
        if let Some(src) = w.merge_plan(2, &Keep::default()) { let p = merge_parts(root, &src, &w.merge_name())?; w.install(&src, Some(p)) }
        w.expire(keep, now_ms(), false)?;
    }
    if w.man.clients != last { return Err("client positions differ".into()) }
    Ok(last)
}
/// Every client's data must be batches 1..=m, complete, in order, once, with m >= what was acknowledged.
/// If old parts were removed, the first batches may be missing, but only whole ones and never behind `GUARD`.
const GUARD: u64 = 1_500_000;
fn check(root: &Path, clients: &[Vec<Vec<u8>>], acked: &HashMap<u64, u64>, pos: Option<&BTreeMap<u64, u64>>) -> Result<(), String> {
    let db = Db::open(root)?;
    let mut all = vec![];
    // An unfinished tail is expected right after a power loss, but not after recovery.
    let bad: Vec<String> = db.dump(|b| all.extend_from_slice(b)).into_iter().filter(|e| pos.is_some() || !e.contains(UNFINISHED)).collect();
    if !bad.is_empty() { return Err(format!("reported damage: {}", bad[0])) }
    // Every line must also be reachable through the filters and the summaries.
    if pos.is_some() && !all.is_empty() {
        let lines: Vec<&[u8]> = all[..all.len() - 1].split(|&c| c == b'\n').collect();
        let tag = |l: &[u8]| { let a = memchr::memmem::find(l, b"\"tag\":\"").unwrap() + 7; l[a..a + memchr::memchr(b'"', &l[a..]).unwrap()].to_vec() };
        for i in 0..24 {
            let l = lines[i * (lines.len() - 1) / 23];
            let f = db.find(&tag(l));
            if f.lines != [l.to_vec()] || !f.damaged.is_empty() { return Err(format!("search found {} lines instead of 1", f.lines.len())) }
        }
        let want = lines.iter().filter(|l| memchr::memmem::find(l, b"New-InboxRule").is_some()).count() as u64;
        let n = db.count("event", b"New-InboxRule");
        if n.0 != want || !n.2.is_empty() { return Err(format!("count is {} instead of {want}", n.0)) }
    }
    let mut got: Vec<Vec<u8>> = vec![vec![]; clients.len()];
    for l in all.split_inclusive(|&c| c == b'\n') {
        let at = memchr::memmem::find(l, b"\"tag\":\"c").ok_or("foreign line")?;
        let c = (l[at + 8] - b'1') as usize;
        got[c].extend_from_slice(l);
    }
    for (i, c) in clients.iter().enumerate() {
        let (mut p, mut m) = (0, 0);
        if db.man.start > 0 {
            if db.man.start > GUARD { return Err("removed more than allowed".into()) }
            // Nothing of this client may be left. Then only its stored position can be compared.
            if got[i].is_empty() {
                let (x, a) = (pos.and_then(|x| x.get(&(i as u64 + 1))).copied().unwrap_or(0), acked.get(&(i as u64 + 1)).copied().unwrap_or(0));
                if pos.is_some() && x < a { return Err(format!("client {}: {a} acknowledged, position {x}", i + 1)) }
                continue;
            }
            m = c.iter().position(|b| got[i].starts_with(b)).ok_or("does not begin with a whole batch")?;
        }
        while p < got[i].len() { let b = c.get(m).ok_or("more data than sent")?; if !got[i][p..].starts_with(b) { return Err(format!("client {} differs after batch {m}", i + 1)) } p += b.len(); m += 1 }
        let a = acked.get(&(i as u64 + 1)).copied().unwrap_or(0);
        if (m as u64) < a { return Err(format!("client {}: {a} acknowledged, {m} stored", i + 1)) }
        if let Some(x) = pos { if x.get(&(i as u64 + 1)).copied().unwrap_or(0) != m as u64 { return Err("stored position is wrong".into()) } }
    }
    Ok(())
}
/// Everything the feed hands out from a position on, and why it stopped, if it did.
fn read_feed(root: &Path, from: u64) -> (Vec<u8>, Option<feed::Stop>) {
    let mut all = vec![];
    let r = (|| {
        let mut f = feed::Reader::open(root, from)?;
        while let Some((at, b)) = f.next(30_000)? {
            assert!(at == from + all.len() as u64 && b.ends_with(b"\n"));
            all.extend_from_slice(b);
        }
        Ok(())
    })();
    (all, r.err())
}
/// What a reader got before the failure must still be the beginning of the stream, and the rest must follow
/// from any line on.
fn check_feed(root: &Path, first: u64, before: &[u8], r: &mut R) -> Result<(), String> {
    let mut all = vec![];
    let db = Db::open(root)?;
    db.dump(|b| all.extend_from_slice(b));
    // Compare what both have. The start may have moved on, but what was handed out must not end behind the store.
    let (first, start) = (first as usize, db.man.start as usize);
    let end = first + before.len();
    let same = if start >= end { start == first || start <= GUARD as usize } else { let s = start.max(first); all[s - start..].starts_with(&before[s - first..]) };
    if !same || end > start + all.len() { return Err(format!("feed handed out {} bytes that did not survive", before.len())) }
    if start > 0 && !matches!(read_feed(root, 0), (b, Some(e)) if b.is_empty() && e.code == feed::EXPIRED && e.next == start as u64) { return Err("a removed position was not refused".into()) }
    let at = start + memchr::memrchr(b'\n', &all[..r.n(all.len())]).map_or(0, |x| x + 1);
    for p in [start, end.max(start), at] {
        let (got, e) = read_feed(root, p as u64);
        if e.is_some() || got != all[p - start..] { return Err(format!("feed from {p} differs: {} bytes instead of {}, {e:?}", got.len(), all.len() + start - p)) }
    }
    Ok(())
}
fn acked(ops: &[Op]) -> HashMap<u64, u64> {
    let mut m = HashMap::new();
    for o in ops { if let Op::Ack(c, s) = o { let e = m.entry(*c).or_insert(0); *e = (*s).max(*e) } }
    m
}

fn power(states: usize, seed: u64, skip: Option<&str>, expire: bool) {
    let root = std::env::temp_dir().join(format!("hounddb-crash-{}", std::process::id())).join("db");
    std::fs::create_dir_all(root.parent().unwrap()).unwrap();
    let mut r = R(seed);
    let clients: Vec<Vec<Vec<u8>>> = (1..=3).map(|c| (1..=120).map(|s| batch(c, s, &mut r)).collect()).collect();
    let guard = root.with_file_name("guard");
    std::fs::write(&guard, format!("{{\"keep_from\": {GUARD}}}")).unwrap();
    let keep = if expire { Keep { bytes: Some(100_000), guard: Some(guard), ..Default::default() } } else { Keep::default() };
    let cfg = server::Cfg { keep: keep.clone(), part: 400_000, cell: 100_000, age: Duration::from_millis(200), fan: 3, ..Default::default() };
    disk::trace_start();
    run(&root, &clients, &cfg, true);
    let mut ops = disk::trace_stop();
    check(&root, &clients, &acked(&ops), None).expect("clean run");
    if let Some(k) = skip {
        ops.retain(|o| match o {
            Op::Sync(p) => { let s = p.strip_prefix(&root).unwrap().to_string_lossy().into_owned(); !s.starts_with(match k { "wal" => "wal-", "part" => "part-", "manifest" => "MANIFEST", _ => "?" }) }
            Op::SyncDir(_) => k != "dir",
            _ => true,
        });
    }
    let merges = ops.iter().filter(|o| matches!(o, Op::Mkdir(p) if p.file_name().unwrap().to_string_lossy().starts_with("merge-"))).count();
    let parts = ops.iter().filter(|o| matches!(o, Op::Rename(..))).count() / 2;
    let (mut fail, mut kinds, mut first, mut fed) = (0, [0usize; 3], String::new(), 0);
    let mut moved = 0;
    for i in 0..states {
        // Cut anywhere, including right between two operations of a commit.
        let cut = r.n(ops.len() + 1);
        let mut sim = Sim::default();
        ops[..cut].iter().for_each(|o| sim.apply(o));
        let a = acked(&ops[..cut]);
        let kind = r.n(3);
        kinds[kind] += 1;
        let res = panic::catch_unwind(panic::AssertUnwindSafe(|| -> Result<(), String> {
            // A reader follows the live store up to the moment of the failure.
            sim.killed(&root);
            let first = Manifest::load(&root)?.map(|m| m.start);
            moved += first.is_some_and(|x| x > 0) as usize;
            let before = first.map_or_else(Default::default, |s| read_feed(&root, s));
            if let Some(e) = before.1 { return Err(format!("feed: {e:?}")) }
            fed += !before.0.is_empty() as usize;
            if kind == 0 { sim.power(&root, &mut r) } else {
                // Second failure during recovery: after a process kill (1) or after a power loss (2).
                if kind == 1 { sim.killed(&root) } else {
                    sim.power(&root, &mut r);
                    sim = Sim::default();
                    let mut stack = vec![root.clone()];
                    while let Some(d) = stack.pop() {
                        if d != root { sim.now.insert(d.clone(), None); }
                        for e in std::fs::read_dir(&d).unwrap().flatten() {
                            if e.path().is_dir() { stack.push(e.path()) } else { sim.inodes.push(Inode { durable: std::fs::read(e.path()).unwrap(), pend: vec![] }); sim.now.insert(e.path(), Some(sim.inodes.len() - 1)); }
                        }
                    }
                    sim.durable = sim.now.clone();
                }
                disk::trace_start();
                let x = recover(&root, cfg.cell, &keep);
                let o2 = disk::trace_stop();
                x?;
                o2[..r.n(o2.len() + 1)].iter().for_each(|o| sim.apply(o));
                sim.power(&root, &mut r);
            }
            let any = Manifest::load(&root)?.is_some();
            if any { check(&root, &clients, &a, None).map_err(|e| format!("before recovery: {e}"))? }
            let pos = recover(&root, cfg.cell, &keep)?;
            check(&root, &clients, &a, Some(&pos))?;
            check_feed(&root, first.unwrap_or(0), &before.0, &mut r)
        }));
        disk::trace_stop();
        let e = match res { Ok(Ok(())) => continue, Ok(Err(e)) => e, Err(_) => "panic".into() };
        fail += 1;
        if first.is_empty() { first = format!("state {i}, cut {cut}/{}, kind {kind}: {e}", ops.len()) }
    }
    println!("power loss{}: operations={} commits={parts} merges={merges} states={states} (single={}, kill+power={}, power+power={}) feeds={fed}{} failures={fail}{}", skip.map_or(String::new(), |s| format!(" with {s} syncs removed")), ops.len(), kinds[0], kinds[1], kinds[2], if expire { format!(" start moved={moved}") } else { String::new() }, if fail > 0 { format!(" first: {first}") } else { String::new() });
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
    if (fail > 0) != skip.is_some() { std::process::exit(1) }
}

fn rot(flips: usize, seed: u64, fan: usize) {
    let base = std::env::temp_dir().join(format!("hounddb-rot-{}", std::process::id()));
    let root = base.join("db");
    std::fs::create_dir_all(&base).unwrap();
    let mut r = R(seed);
    let clients: Vec<Vec<Vec<u8>>> = (1..=2).map(|c| (1..=150).map(|s| batch(c, s, &mut r)).collect()).collect();
    run(&root, &clients, &server::Cfg { part: 600_000, cell: 100_000, age: Duration::from_secs(60), fan, ..Default::default() }, true);
    // Leave some data in the receive log.
    let tokens = ["c1-3-0-", "c2-149-1-"].iter().map(|p| { let l = clients.iter().flatten().flat_map(|b| b.split(|&c| c == b'\n')).find(|l| memchr::memmem::find(l, p.as_bytes()).is_some()).unwrap(); let a = memchr::memmem::find(l, p.as_bytes()).unwrap(); l[a..a + memchr::memchr(b'"', &l[a..]).unwrap()].to_vec() }).chain([b"New-InboxRule".to_vec(), b"absent-token".to_vec()]).collect::<Vec<_>>();
    type Ans = (Vec<u8>, Vec<Vec<Vec<u8>>>, u64);
    /// Each answer with a flag: was damage reported?
    fn ask(root: &Path, tokens: &[Vec<u8>]) -> Result<(Ans, [bool; 3], (Vec<u8>, bool)), String> {
        let db = Db::open(root)?;
        let mut d = vec![];
        let b0 = !db.dump(|x| d.extend_from_slice(x)).is_empty();
        let f: Vec<Found> = tokens.iter().map(|t| db.find(t)).collect();
        let b1 = f.iter().any(|x| !x.damaged.is_empty());
        let (n, _, c) = db.count("event", b"New-InboxRule");
        // Read on behind each damaged stretch, as a reader that accepts the gap would.
        let (mut fed, mut gap, mut from) = (vec![], false, 0);
        loop {
            let (b, e) = read_feed(root, from);
            fed.extend(b);
            match e { None => break, Some(e) => { gap = true; if e.next <= e.at { break } from = e.next } }
        }
        Ok(((d, f.into_iter().map(|x| x.lines).collect(), n), [b0, b1, !c.is_empty()], (fed, gap)))
    }
    let (want, flags, fed) = ask(&root, &tokens).unwrap();
    assert!(fed == (want.0.clone(), false) && flags == [false; 3] && want.0.len() == clients.iter().flatten().map(|b| b.len()).sum::<usize>());
    let mut files = vec![];
    let mut stack = vec![root.clone()];
    while let Some(d) = stack.pop() { for e in std::fs::read_dir(d).unwrap().flatten() { if e.path().is_dir() { stack.push(e.path()) } else if e.file_name() != "LOCK" && e.metadata().unwrap().len() > 0 { files.push(e.path()) } } }
    let replica = base.join("replica");
    assert!(std::process::Command::new("cp").arg("-r").arg(&root).arg(&replica).status().unwrap().success());
    let (mut wrong, mut panics, mut flagged, mut silent_ok, mut refused, mut repaired, mut unfixed) = (0, 0, 0, 0, 0, 0, 0);
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for i in 0..flips {
        let f = &files[r.n(files.len())];
        let orig = std::fs::read(f).unwrap();
        let kind = i % 10;
        if kind == 8 { std::fs::write(f, &orig[..r.n(orig.len())]).unwrap() } else if kind == 9 { std::fs::remove_file(f).unwrap() } else { let mut b = orig.clone(); let k = r.n(b.len()); b[k] ^= 1 << r.n(8); std::fs::write(f, &b).unwrap() }
        let name = f.strip_prefix(&root).unwrap().to_string_lossy().into_owned();
        match panic::catch_unwind(|| ask(&root, &tokens)) {
            Err(_) => { panics += 1; *seen.entry(format!("panic {name}")).or_default() += 1 }
            Ok(Err(_)) => refused += 1,
            Ok(Ok((a, b, (fed, gap)))) => {
                // An unreadable end of the newest log looks like data that is still being written: the feed waits there.
                let fine = if gap { let mut w = want.0.split_inclusive(|&c| c == b'\n'); fed.split_inclusive(|&c| c == b'\n').all(|l| w.any(|x| x == l)) } else { fed == want.0 || name.starts_with("wal-") && want.0.starts_with(&fed) };
                if !fine { wrong += 1; *seen.entry(format!("wrong feed {name} gap {gap} kind {kind}")).or_default() += 1; }
                let ok = [a.0 == want.0, a.1 == want.1, a.2 == want.2];
                if (0..3).any(|k| !ok[k] && !b[k]) { wrong += 1; *seen.entry(format!("wrong {name} {ok:?} {b:?} kind {kind}")).or_default() += 1 } else if b.contains(&true) { flagged += 1 } else { silent_ok += 1 }
            }
        }
        // Repair sealed files from the replica.
        if name.starts_with("part-") || name.starts_with("merge-") { match scrub(&root, Some(&replica)) { Ok((_, x, b)) if x.len() == 1 && b.is_empty() && std::fs::read(f).ok().as_ref() == Some(&orig) => repaired += 1, _ => unfixed += 1 } }
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, &orig).unwrap();
    }
    println!("bit rot (merge fan {fan}): files={} cases={flips} reported={flagged} refused_to_open={refused} harmless={silent_ok} WRONG={wrong} panics={panics}; repaired from replica={repaired} not repaired={unfixed}", files.len());
    seen.iter().for_each(|(k, n)| println!("  {n} x {k}"));
    let _ = std::fs::remove_dir_all(&base);
    if wrong + panics + unfixed > 0 { std::process::exit(1) }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let n = |i: usize, d: u64| a.get(i).map_or(d, |x| x.parse().unwrap());
    match a.get(1).map(|s| s.as_str()) {
        Some("power") => power(n(2, 1000) as usize, n(3, 1), a.get(4).map(|s| s.as_str()), false),
        Some("expire") => power(n(2, 1000) as usize, n(3, 1), a.get(4).map(|s| s.as_str()), true),
        Some("rot") => rot(n(2, 1000) as usize, n(3, 1), n(4, 0) as usize),
        _ => eprintln!("usage: crash power|expire <states> <seed> [wal|dir|part|manifest] | crash rot <cases> <seed> [merge_fan]"),
    }
}
