//! A store directory: immutable parts, the receive log, and the manifest that defines what exists.
use crate::{codec::*, disk::{self, guard, F}, store::{self, Built, Store}, wal};
use std::{collections::BTreeMap, fs::File, io::{Read, Write}, path::{Path, PathBuf}, time::Duration};
use xxhash_rust::xxh3::xxh3_64;

/// Version 4: parts whose map holds words in lower case (`Seg::words`). Builds that do not know it would miss matches.
/// Versions 2 and 3 differ only in `start`, and are read as they are.
const FORMAT: u64 = 4;
const OLDEST: u64 = 2;
const MAGIC: &[u8; 4] = b"RSM1";
type FileRef = (String, u64, [u8; 32]);
#[derive(Clone, Default)]
pub struct Part { pub name: String, pub raw: u64, pub rows: u64, pub open_end: bool, pub files: Vec<FileRef>, /** When its newest data arrived, milliseconds since 1970; 0 = unknown. */ pub added: u64, skip_merge: bool }
impl Part {
    /// Length in the log stream, where a missing final newline is always filled in.
    pub fn stream_len(&self) -> u64 { self.raw + self.open_end as u64 }
    /// Bytes on disk.
    pub fn stored(&self) -> u64 { self.files.iter().map(|f| f.1).sum() }
}
#[derive(Clone, Default)]
pub struct Manifest {
    pub gen: u64,
    pub seed: u64,
    /// Receive logs below this number are fully contained in `parts`.
    pub next_wal: u64,
    /// Set once a server has used this store: from then on, log `next_wal` must exist.
    pub receiving: bool,
    /// Highest batch per client contained in `parts`; used to discard resent batches.
    pub clients: BTreeMap<u64, u64>,
    pub parts: Vec<Part>,
    /// Stream position of the first part. Everything before it was removed by `expire`.
    pub start: u64,
}
fn put_ref(o: &mut Vec<u8>, f: &FileRef) { put_bytes(o, f.0.as_bytes()); put_var(o, f.1); o.extend_from_slice(&f.2) }
fn get_ref(b: &[u8], p: &mut usize) -> FileRef {
    let (n, z) = (String::from_utf8(get_bytes(b, p).to_vec()).unwrap(), get_var(b, p));
    *p += 32;
    (n, z, b[*p - 32..*p].try_into().unwrap())
}
impl Manifest {
    fn encode(&self) -> Vec<u8> {
        let mut o = MAGIC.to_vec();
        [FORMAT, self.gen, self.seed, self.next_wal, self.receiving as u64, self.clients.len() as u64].iter().for_each(|&x| put_var(&mut o, x));
        for (c, s) in &self.clients { put_var(&mut o, *c); put_var(&mut o, *s) }
        o.push(0); // reserved: earlier builds stored a reference to correlation state here
        put_var(&mut o, self.parts.len() as u64);
        for p in &self.parts {
            put_bytes(&mut o, p.name.as_bytes()); put_var(&mut o, p.raw); put_var(&mut o, p.rows); o.push(p.open_end as u8); put_var(&mut o, p.files.len() as u64);
            p.files.iter().for_each(|f| put_ref(&mut o, f));
        }
        // Builds that do not know these fields stop reading here.
        put_var(&mut o, self.start);
        self.parts.iter().for_each(|p| put_var(&mut o, p.added));
        let h = xxh3_64(&o);
        o.extend_from_slice(&h.to_le_bytes());
        o
    }
    fn decode(b: &[u8]) -> Result<Manifest, String> {
        if b.len() < 12 || b[b.len() - 8..] != xxh3_64(&b[..b.len() - 8]).to_le_bytes() || &b[..4] != MAGIC { return Err("checksum mismatch".into()) }
        let p = &mut 4;
        let v = get_var(b, p);
        if !(OLDEST..=FORMAT).contains(&v) { return Err(format!("format version {v} is not supported (this build reads {OLDEST} to {FORMAT})")) }
        let (gen, seed, next_wal) = (get_var(b, p), get_var(b, p), get_var(b, p));
        let receiving = get_var(b, p) == 1;
        let clients = (0..get_var(b, p)).map(|_| (get_var(b, p), get_var(b, p))).collect();
        *p += 1;
        if b[*p - 1] == 1 { get_ref(b, p); }
        let mut parts: Vec<Part> = (0..get_var(b, p)).map(|_| {
            let (name, raw, rows) = (String::from_utf8(get_bytes(b, p).to_vec()).unwrap(), get_var(b, p), get_var(b, p));
            *p += 1;
            Part { name, raw, rows, open_end: b[*p - 1] == 1, added: 0, skip_merge: false, files: (0..get_var(b, p)).map(|_| get_ref(b, p)).collect() }
        }).collect();
        let mut start = 0;
        if *p < b.len() - 8 { start = get_var(b, p); parts.iter_mut().for_each(|x| x.added = get_var(b, p)); }
        Ok(Manifest { gen, seed, next_wal, receiving, clients, parts, start })
    }
    /// Stream position behind the last part.
    pub fn end(&self) -> u64 { self.start + self.parts.iter().map(|p| p.stream_len()).sum::<u64>() }
    /// The newest generation counts. It is written twice; if both copies are damaged we stop
    /// rather than fall back to an older generation and silently lose data.
    pub fn load(dir: &Path) -> Result<Option<Manifest>, String> {
        loop {
            let before = list(dir);
            let r = Self::load_once(dir, &before);
            // A commit deletes the previous generation, possibly while we were reading it: look again.
            let names = |v: Vec<String>| { let mut v: Vec<_> = v.into_iter().filter(|n| n.starts_with("MANIFEST-")).collect(); v.sort_unstable(); v };
            if r.is_ok() || names(before) == names(list(dir)) { return r }
        }
    }
    fn load_once(dir: &Path, names: &[String]) -> Result<Option<Manifest>, String> {
        let gen = |n: &str| u64::from_str_radix(n.strip_prefix("MANIFEST-")?.split('.').next()?, 16).ok();
        let names: Vec<&String> = names.iter().filter(|n| !n.ends_with(".tmp")).collect();
        let Some(top) = names.iter().filter_map(|n| gen(n)).max() else {
            return if names.iter().any(|n| n.starts_with("part-") || n.starts_with("merge-") || n.starts_with("wal-")) { Err("manifest is missing".into()) } else { Ok(None) };
        };
        let mut err = String::new();
        for c in ["a", "b"] {
            match std::fs::read(dir.join(mname(top, c))).map_err(|e| e.to_string()).and_then(|b| Manifest::decode(&b)) { Ok(m) if m.gen == top => return Ok(Some(m)), Ok(_) => err = "wrong generation".into(), Err(e) => err = e }
        }
        Err(format!("manifest {top}: {err}"))
    }
}
fn mname(g: u64, c: &str) -> String { format!("MANIFEST-{g:016x}.{c}") }
fn list(dir: &Path) -> Vec<String> { std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default() }
pub fn wals(dir: &Path) -> Vec<u64> {
    let mut v: Vec<u64> = list(dir).iter().filter_map(|n| u64::from_str_radix(n.strip_prefix("wal-")?, 16).ok()).collect();
    v.sort_unstable();
    v
}

/// Up to four: every thread holds one cell in memory.
pub fn threads() -> usize { std::thread::available_parallelism().map_or(1, |n| n.get()).min(4) }

/// What to remove, oldest parts first. Nothing by default.
#[derive(Clone, Default, Debug)]
pub struct Keep {
    /// Remove a part when its newest data arrived longer ago than this.
    pub age: Option<Duration>,
    /// Remove parts until the store, receive logs included, is not larger than this.
    pub bytes: Option<u64>,
    /// A file that names the first stream position still needed: a plain number, or JSON with `keep_from`.
    /// Nothing from there on is removed, and nothing at all while the file cannot be read.
    pub guard: Option<PathBuf>,
}
impl Keep {
    pub fn any(&self) -> bool { self.age.is_some() || self.bytes.is_some() }
    fn limit(&self) -> Result<u64, String> {
        let Some(g) = &self.guard else { return Ok(u64::MAX) };
        let t = std::fs::read_to_string(g).map_err(|e| format!("{}: {e}", g.display()))?;
        let v = match t.find("\"keep_from\"") { Some(i) => t[i + 11..].trim_start().strip_prefix(':').unwrap_or("").trim_start(), None => t.trim() };
        let n = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
        // A plain number must be the whole file; in JSON, a fraction or an exponent would be a mistake.
        let clean = v[n..].is_empty() || t.contains("\"keep_from\"") && v[n..].starts_with([',', '}', ' ', '\n', '\r', '\t']);
        v[..n].parse().ok().filter(|_| clean).ok_or(format!("{}: no position in it", g.display()))
    }
}
/// What `expire` removed.
#[derive(Clone, Default, Debug)]
pub struct Expired { pub parts: usize, pub rows: u64, pub raw: u64, pub stored: u64, /** the first position that can still be read */ pub start: u64 }
pub fn now_ms() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64) }

pub struct Writer { pub dir: PathBuf, pub man: Manifest, cell: usize, /** For encoding cells. Each one needs about 25 to 35 MB; two is the default. */ pub threads: usize, _lock: File }
impl Writer {
    /// Take the writer lock and remove whatever an interrupted run left behind.
    pub fn open(dir: &Path, cell: usize) -> Result<Writer, String> {
        if !dir.exists() {
            disk::mkdir(dir);
            if let Some(p) = dir.parent().filter(|p| !p.as_os_str().is_empty()) { disk::sync_dir(p) }
        }
        let lock = File::create(dir.join("LOCK")).map_err(|e| e.to_string())?;
        lock.try_lock().map_err(|_| "another process is writing to this store".to_string())?;
        let man = Manifest::load(dir)?;
        let fresh = man.is_none();
        let mut w = Writer { dir: dir.into(), man: man.unwrap_or_default(), cell, threads: threads().min(2), _lock: lock };
        if fresh {
            let mut s = [0u8; 8];
            File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut s)).map_err(|e| e.to_string())?;
            w.man.seed = u64::from_le_bytes(s);
            w.commit();
        }
        // If the last run was killed, its final rename may be visible but not yet durable.
        // Make it durable before deleting anything it replaced.
        disk::sync_dir(dir);
        // Parts of older builds have no arrival time. Counting from now on keeps them longer, never shorter.
        w.man.parts.iter_mut().filter(|p| p.added == 0).for_each(|p| p.added = now_ms());
        w.clean(true);
        Ok(w)
    }
    /// A `merge-` directory may be under construction, so unknown ones are removed only at start-up.
    /// Sources of a finished merge are not in the manifest any more and go as well.
    fn clean(&self, startup: bool) {
        for n in list(&self.dir) {
            let keep = n == "LOCK" || n.starts_with(&format!("MANIFEST-{:016x}.", self.man.gen)) && !n.ends_with(".tmp")
                || self.man.parts.iter().any(|p| p.name == n)
                || n.strip_prefix("wal-").and_then(|x| u64::from_str_radix(x, 16).ok()).is_some_and(|x| x >= self.man.next_wal);
            let ours = ["MANIFEST-", "part-", "live-", "wal-"].iter().any(|p| n.starts_with(p));
            if (ours || startup && n.starts_with("merge-")) && !keep { disk::remove(&self.dir.join(&n)) }
        }
    }
    /// The commit point is the rename of the first manifest copy; the directory sync makes it durable.
    fn commit(&mut self) {
        self.man.gen += 1;
        let b = self.man.encode();
        for c in ["a", "b"] {
            let t = self.dir.join(format!("{}.tmp", mname(self.man.gen, c)));
            let mut f = F::create(&t, false);
            f.write_all(&b).unwrap();
            f.finish();
            disk::rename(&t, &self.dir.join(mname(self.man.gen, c)));
        }
        disk::sync_dir(&self.dir);
    }
    fn add(&mut self, input: impl Read, verbose: bool) -> Built {
        let name = format!("part-{:016x}", self.man.gen + 1);
        let b = store::build(input, &self.dir.join(&name), self.cell, self.man.seed, self.threads, verbose);
        self.man.parts.push(Part { name, raw: b.raw, rows: b.rows, open_end: b.open_end, added: now_ms(), skip_merge: false, files: b.files.clone() });
        b
    }
    /// Record that the receive log exists. Must be called after the log was created and synced.
    pub fn start_receiving(&mut self) { if !self.man.receiving { self.man.receiving = true; self.commit(); self.clean(false) } }
    /// The smallest run of adjacent parts worth joining: at least `fan` of them, together at least
    /// `fan`/2 times the largest, so that big parts are not rewritten for a few small ones.
    /// Order matters for the feed and for `dump`, so only neighbours are joined.
    /// Parts are removed whole. So that removal stays gradual, `keep` limits a joined part to a tenth of the
    /// size and of the time to keep.
    pub fn merge_plan(&self, fan: usize, keep: &Keep) -> Option<Vec<Part>> {
        let (most, span) = (keep.bytes.map_or(u64::MAX, |b| b / 10), keep.age.map_or(u64::MAX, |a| a.as_millis() as u64 / 10));
        let ps = &self.man.parts;
        let mut best: Option<(u64, usize, usize)> = None;
        for a in 0..ps.len() {
            let (mut sum, mut max, mut stored) = (0u64, 0u64, 0u64);
            for b in a..ps.len().min(a + fan * 2) {
                stored += ps[b].stored();
                if ps[b].skip_merge || stored > most || ps[b].added.saturating_sub(ps[a].added) > span { break }
                sum += ps[b].raw;
                max = max.max(ps[b].raw);
                if b + 1 - a >= fan && sum >= max.saturating_mul(fan as u64) / 2 && best.is_none_or(|x| sum < x.0) { best = Some((sum, a, b + 1)) }
                if ps[b].open_end { break }
            }
        }
        best.map(|(_, a, b)| ps[a..b].to_vec())
    }
    /// Publish a finished merge: one manifest switch replaces the sources.
    pub fn install(&mut self, src: &[Part], new: Option<Part>) {
        let Some(at) = self.man.parts.iter().position(|p| p.name == src[0].name) else { return };
        match new {
            Some(p) => {
                self.man.parts.splice(at..at + src.len(), [p]);
                disk::sync_dir(&self.dir);
                self.commit();
                self.clean(false);
                self.drop_merged(src);
            }
            // Leave damaged neighbours alone until the next start.
            None => self.man.parts[at..at + src.len()].iter_mut().for_each(|p| p.skip_merge = true),
        }
    }
    /// `clean` leaves `merge-` directories alone, because one may be under construction.
    fn drop_merged(&self, old: &[Part]) {
        for p in old.iter().filter(|p| p.name.starts_with("merge-") && self.dir.join(&p.name).exists()) { disk::remove(&self.dir.join(&p.name)) }
    }
    /// Bytes on disk: parts and receive logs.
    pub fn stored(&self) -> u64 {
        self.man.parts.iter().map(|p| p.stored()).sum::<u64>() + wals(&self.dir).iter().filter_map(|&n| std::fs::metadata(self.dir.join(wal::name(n))).ok()).map(|m| m.len()).sum::<u64>()
    }
    /// Remove the oldest parts that `keep` no longer covers. Positions do not change: the stream just starts later.
    /// The new start becomes visible, and durable, before any file is deleted. Must not run while the parts are merged.
    pub fn expire(&mut self, keep: &Keep, now: u64, dry: bool) -> Result<Expired, String> {
        let (mut out, mut left) = (Expired { start: self.man.start, ..Default::default() }, self.stored());
        if !keep.any() { return Ok(out) }
        let mut limit = None;
        for p in &self.man.parts {
            let old = keep.age.is_some_and(|a| now.saturating_sub(p.added) as u128 > a.as_millis());
            if !old && keep.bytes.is_none_or(|b| left <= b) { break }
            let end = out.start + p.stream_len();
            if end > match limit { Some(x) => x, None => *limit.insert(keep.limit()?) } { break }
            left = left.saturating_sub(p.stored());
            out = Expired { parts: out.parts + 1, rows: out.rows + p.rows, raw: out.raw + p.raw, stored: out.stored + p.stored(), start: end };
        }
        if out.parts > 0 && !dry {
            let old: Vec<Part> = self.man.parts.drain(..out.parts).collect();
            self.man.start = out.start;
            self.commit();
            self.clean(false);
            self.drop_merged(&old);
        }
        Ok(out)
    }
    pub fn merge_name(&self) -> String { format!("merge-{:016x}", self.man.gen + 1) }
    /// Append a whole file as one part, atomically. Batches that were received earlier are sealed first:
    /// readers of the feed may have seen them already, so nothing may be inserted before them.
    pub fn ingest(&mut self, log: &Path) -> Result<Built, String> {
        if self.man.receiving {
            let (old, _) = self.recover()?;
            if old.iter().any(|&n| std::fs::metadata(self.dir.join(wal::name(n))).is_ok_and(|m| m.len() > 0)) { for n in old { self.seal(n)?; } }
        }
        let b = self.add(disk::must(File::open(log), "open", log), true);
        disk::sync_dir(&self.dir);
        self.commit();
        self.clean(false);
        Ok(b)
    }
    /// Receive logs left by the previous run, repaired where the tail was torn. Also the last batch per client.
    pub fn recover(&self) -> Result<(Vec<u64>, BTreeMap<u64, u64>), String> {
        let (v, mut c) = (wals(&self.dir), self.man.clients.clone());
        if v.is_empty() && self.man.receiving { return Err(format!("{} is missing", wal::name(self.man.next_wal))) }
        for (i, &n) in v.iter().enumerate() {
            if n != self.man.next_wal + i as u64 { return Err(format!("{} is missing", wal::name(self.man.next_wal + i as u64))) }
            let p = self.dir.join(wal::name(n));
            let b = std::fs::read(&p).map_err(|e| e.to_string())?;
            let last = i + 1 == v.len();
            let (r, len) = wal::scan(&b, self.man.seed, last).map_err(|e| format!("{}: {e}", wal::name(n)))?;
            for r in &r { c.insert(r.client, r.seq); }
            if last {
                if len < b.len() { eprintln!("{}: discarded an unfinished tail of {} bytes", wal::name(n), b.len() - len) }
                wal::settle(&p, len)
            }
        }
        if !v.is_empty() { disk::sync_dir(&self.dir) }
        Ok((v, c))
    }
    /// Turn a closed receive log into a part. The part, the consumed position and the client
    /// positions become visible in one manifest switch; only then is the log deleted.
    pub fn seal(&mut self, n: u64) -> Result<Built, String> {
        assert_eq!(n, self.man.next_wal);
        let p = self.dir.join(wal::name(n));
        let mut lines = wal::Lines::open(&p, self.man.seed).map_err(|e| format!("{}: {e}", wal::name(n)))?;
        let mut out = Built { raw: 0, rows: 0, open_end: false, files: vec![] };
        let before = self.man.parts.len();
        if lines.more() { out = self.add(&mut lines, false) }
        if let Some(e) = lines.damaged {
            self.man.parts.truncate(before);
            // What was built so far is not in any manifest: the next start removes it.
            return Err(format!("{}: {e}", wal::name(n)));
        }
        if out.rows > 0 { disk::sync_dir(&self.dir) }
        self.man.clients.extend(lines.clients);
        let next = self.dir.join(wal::name(n + 1));
        if !next.exists() { F::create(&next, false).finish(); disk::sync_dir(&self.dir) }
        self.man.next_wal = n + 1;
        self.man.receiving = true;
        self.commit();
        self.clean(false);
        Ok(out)
    }
}

/// Build the joined part next to its sources. Runs without the writer, so receiving continues.
pub fn merge_parts(dir: &Path, src: &[Part], name: &str) -> Result<Part, String> {
    let open: Vec<Store> = src.iter().map(|p| guard(|| Store::open(&dir.join(&p.name), &p.files))).collect::<Result<_, _>>()?;
    let b = store::merge(&open, &dir.join(name)).inspect_err(|_| if dir.join(name).exists() { disk::remove(&dir.join(name)) })?;
    Ok(Part { name: name.into(), raw: src.iter().map(|p| p.raw).sum(), rows: src.iter().map(|p| p.rows).sum(), open_end: src[src.len() - 1].open_end, files: b.files, added: src.iter().map(|p| p.added).max().unwrap_or(0), skip_merge: false })
}

pub const UNFINISHED: &str = "unfinished tail";
/// Read-only view: sealed parts plus the not yet sealed receive logs.
pub struct Db { pub dir: PathBuf, pub man: Manifest, pub parts: Vec<Result<Store, String>>, tail: Vec<Vec<u8>>, tail_at: Vec<Option<u64>>, tail_bad: Vec<String>, tail_bytes: u64 }
pub struct Found { pub lines: Vec<Vec<u8>>, pub cells: usize, pub damaged: Vec<String> }
impl Db {
    pub fn open(dir: &Path) -> Result<Db, String> {
        // A concurrent commit may delete files between two steps: start over if the manifest moved on.
        loop {
            let man = Manifest::load(dir)?.ok_or("not a store")?;
            let parts: Vec<_> = man.parts.iter().map(|p| guard(|| Store::open(&dir.join(&p.name), &p.files))).collect();
            let (mut tail, mut tail_at, mut tail_bad) = (vec![], vec![], vec![]);
            // Position in the stream; unknown behind a log that is missing or damaged.
            let mut at = Some(man.end());
            let v: Vec<u64> = wals(dir).into_iter().filter(|&n| n >= man.next_wal).collect();
            if v.is_empty() && man.receiving { tail_bad.push(format!("{} is missing", wal::name(man.next_wal))) }
            for (i, &n) in v.iter().enumerate() {
                if n != man.next_wal + i as u64 { at = None; tail_bad.push(format!("{} is missing", wal::name(man.next_wal + i as u64))) }
                match std::fs::read(dir.join(wal::name(n))).map_err(|e| e.to_string()).and_then(|b| wal::scan(&b, man.seed, i + 1 == v.len()).map(|(r, len)| (r.iter().flat_map(|r| r.data).copied().collect(), b.len() - len))) {
                    Ok((t, rest)) => {
                        let t: Vec<u8> = t;
                        tail_at.push(at);
                        at = at.map(|a| a + t.len() as u64);
                        tail.push(t);
                        // Normal while a server is writing; otherwise the reader should know about it.
                        if rest > 0 && File::open(dir.join("LOCK")).is_ok_and(|l| l.try_lock_shared().is_ok()) { tail_bad.push(format!("{}: {UNFINISHED} of {rest} bytes", wal::name(n))) }
                    }
                    Err(e) => { at = None; tail_bad.push(format!("{}: {e}", wal::name(n))) }
                }
            }
            if Manifest::load(dir)?.is_some_and(|m| m.gen != man.gen) { continue }
            let tail_bytes = tail.iter().map(|t: &Vec<u8>| t.len() as u64).sum();
            return Ok(Db { dir: dir.into(), man, parts, tail, tail_at, tail_bad, tail_bytes });
        }
    }
    /// Received lines that are not in a part yet, with their position in the stream.
    pub fn unsealed(&self) -> impl Iterator<Item = (Option<u64>, &[u8])> { self.tail_at.iter().copied().zip(self.tail.iter().map(|t| &t[..])) }
    pub fn damaged(&self) -> Vec<String> { self.parts.iter().filter_map(|p| p.as_ref().err().cloned()).chain(self.tail_bad.iter().cloned()).collect() }
    fn ok(&self) -> impl Iterator<Item = &Store> { self.parts.iter().filter_map(|p| p.as_ref().ok()) }
    pub fn bytes(&self) -> u64 { self.ok().map(|p| p.bytes.get()).sum::<u64>() + self.tail_bytes }
    pub fn reads(&self) -> u64 { self.ok().map(|p| p.reads.get()).sum() }

    pub fn dump(&self, mut sink: impl FnMut(&[u8])) -> Vec<String> {
        let mut bad = self.damaged();
        let n = self.parts.len();
        for (i, p) in self.parts.iter().enumerate() {
            let Ok(p) = p else { continue };
            bad.extend(p.decode_all(&mut sink));
            if p.ends_open() && (i + 1 < n || !self.tail.is_empty()) { sink(b"\n") }
        }
        self.tail.iter().for_each(|t| sink(t));
        bad
    }
    pub fn find(&self, tok: &[u8]) -> Found {
        let mut f = Found { lines: vec![], cells: 0, damaged: self.damaged() };
        let q = store::Query::new(tok);
        if q.is_empty() { return f }
        for p in self.ok() { let (l, c, b) = p.find(&q); f.lines.extend(l); f.cells += c; f.damaged.extend(b) }
        for t in &self.tail {
            // Substring search first; only lines that contain the text are tokenised.
            let mut next = 0;
            for at in memchr::memmem::find_iter(t, tok) {
                if at < next { continue }
                let s = memchr::memrchr(b'\n', &t[..at]).map_or(0, |x| x + 1);
                let e = memchr::memchr(b'\n', &t[at..]).map_or(t.len(), |x| at + x);
                next = e + 1;
                if q.line(&t[s..e]) { f.lines.push(t[s..e].to_vec()) }
            }
        }
        f
    }
    pub fn count(&self, key: &str, val: &[u8]) -> (u64, usize, Vec<String>) {
        let (mut n, mut o, mut bad) = (0, 0, self.damaged());
        for p in self.ok() { let (a, b, c) = p.count(key, val); n += a; o += b; bad.extend(c) }
        for t in &self.tail { n += t.split(|&c| c == b'\n').filter(|l| store::line_key_is(l, key, val)).count() as u64 }
        (n, o, bad)
    }
}

/// Compare every file with the manifest. With a replica, replace damaged files by verified copies.
pub fn scrub(dir: &Path, replica: Option<&Path>) -> Result<(usize, Vec<String>, Vec<String>), String> {
    let lock = File::create(dir.join("LOCK")).map_err(|e| e.to_string())?;
    lock.try_lock().map_err(|_| "another process is writing to this store".to_string())?;
    let m = Manifest::load(dir)?.ok_or("not a store")?;
    let (mut n, mut fixed, mut bad) = (0, vec![], vec![]);
    let mut todo: Vec<(PathBuf, &FileRef)> = vec![];
    for p in &m.parts { todo.extend(p.files.iter().map(|f| (Path::new(&p.name).join(&f.0), f))) }
    let good = |p: &Path, f: &FileRef| std::fs::read(p).ok().filter(|b| b.len() as u64 == f.1 && store::sha256(b) == f.2);
    for (p, f) in todo {
        n += 1;
        if good(&dir.join(&p), f).is_some() { continue }
        match replica.and_then(|r| good(&r.join(&p), f)) {
            Some(b) => {
                let to = dir.join(&p);
                let tmp = to.with_extension("repair");
                disk::mkdir(to.parent().unwrap());
                let mut o = F::create(&tmp, false);
                o.write_all(&b).unwrap();
                o.finish();
                disk::rename(&tmp, &to);
                disk::sync_dir(to.parent().unwrap());
                fixed.push(p.display().to_string());
            }
            None => bad.push(p.display().to_string()),
        }
    }
    if !fixed.is_empty() { disk::sync_dir(dir) }
    if m.receiving && !wals(dir).contains(&m.next_wal) { bad.push(format!("{} is missing", wal::name(m.next_wal))) }
    for w in wals(dir).into_iter().filter(|&w| w >= m.next_wal) {
        n += 1;
        let b = std::fs::read(dir.join(wal::name(w))).map_err(|e| e.to_string())?;
        if let Err(e) = wal::scan(&b, m.seed, wals(dir).last() == Some(&w)) { bad.push(format!("{}: {e}", wal::name(w))) }
    }
    Ok((n, fixed, bad))
}
