//! A store directory: immutable parts, the receive log, and the manifest that defines what exists.
use crate::{codec::*, disk::{self, guard, F}, store::{self, Built, Store}, timeline as tl, wal};
use std::{collections::BTreeMap, fs::File, io::{Read, Write}, path::{Path, PathBuf}};
use xxhash_rust::xxh3::xxh3_64;

const FORMAT: u64 = 2;
const MAGIC: &[u8; 4] = b"RSM1";
type FileRef = (String, u64, [u8; 32]);
#[derive(Clone, Default)]
pub struct Part { pub name: String, pub raw: u64, pub rows: u64, pub open_end: bool, pub files: Vec<FileRef>, skip_merge: bool }
impl Part {
    /// Length in the log stream, where a missing final newline is always filled in.
    pub fn stream_len(&self) -> u64 { self.raw + self.open_end as u64 }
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
    /// Correlation state as of `next_wal`.
    pub live: Option<FileRef>,
    pub parts: Vec<Part>,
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
        o.push(self.live.is_some() as u8);
        if let Some(f) = &self.live { put_ref(&mut o, f) }
        put_var(&mut o, self.parts.len() as u64);
        for p in &self.parts {
            put_bytes(&mut o, p.name.as_bytes()); put_var(&mut o, p.raw); put_var(&mut o, p.rows); o.push(p.open_end as u8); put_var(&mut o, p.files.len() as u64);
            p.files.iter().for_each(|f| put_ref(&mut o, f));
        }
        let h = xxh3_64(&o);
        o.extend_from_slice(&h.to_le_bytes());
        o
    }
    fn decode(b: &[u8]) -> Result<Manifest, String> {
        if b.len() < 12 || b[b.len() - 8..] != xxh3_64(&b[..b.len() - 8]).to_le_bytes() || &b[..4] != MAGIC { return Err("checksum mismatch".into()) }
        let p = &mut 4;
        let v = get_var(b, p);
        if v != FORMAT { return Err(format!("format version {v} is not supported (this build reads {FORMAT})")) }
        let (gen, seed, next_wal) = (get_var(b, p), get_var(b, p), get_var(b, p));
        let receiving = get_var(b, p) == 1;
        let clients = (0..get_var(b, p)).map(|_| (get_var(b, p), get_var(b, p))).collect();
        *p += 1;
        let live = (b[*p - 1] == 1).then(|| get_ref(b, p));
        let parts = (0..get_var(b, p)).map(|_| {
            let (name, raw, rows) = (String::from_utf8(get_bytes(b, p).to_vec()).unwrap(), get_var(b, p), get_var(b, p));
            *p += 1;
            Part { name, raw, rows, open_end: b[*p - 1] == 1, skip_merge: false, files: (0..get_var(b, p)).map(|_| get_ref(b, p)).collect() }
        }).collect();
        Ok(Manifest { gen, seed, next_wal, receiving, clients, live, parts })
    }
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

/// Concatenated payloads of a receive log.
struct Payload<'a> { recs: std::vec::IntoIter<wal::Rec<'a>>, cur: &'a [u8] }
impl Read for Payload<'_> {
    fn read(&mut self, o: &mut [u8]) -> std::io::Result<usize> {
        while self.cur.is_empty() { match self.recs.next() { Some(r) => self.cur = r.data, None => return Ok(0) } }
        let n = o.len().min(self.cur.len());
        o[..n].copy_from_slice(&self.cur[..n]);
        self.cur = &self.cur[n..];
        Ok(n)
    }
}

fn rebuild_live(dir: &Path, m: &Manifest) -> Result<tl::Live, String> {
    guard(|| {
        let ps: Vec<_> = m.parts.iter().map(|p| Store::open(&dir.join(&p.name), &p.files)).collect();
        let (mut src, mut dirs) = (vec![], vec![]);
        for (i, p) in ps.iter().enumerate() { for (o, d) in p.timeline() { src.push((i, o)); dirs.push(d) } }
        let mut l = tl::replay(&dirs, None, |s, o, n| ps[src[s].0].read_timeline(src[s].1 + o, n)).0;
        tl::expire(&mut l);
        l
    })
}

pub struct Writer { pub dir: PathBuf, pub man: Manifest, live: tl::Live, cell: usize, _lock: File }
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
        let mut w = Writer { dir: dir.into(), man: man.unwrap_or_default(), live: Default::default(), cell, _lock: lock };
        if fresh {
            let mut s = [0u8; 8];
            File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut s)).map_err(|e| e.to_string())?;
            w.man.seed = u64::from_le_bytes(s);
            w.commit();
        }
        if let Some(f) = &w.man.live {
            match std::fs::read(dir.join(&f.0)).ok().filter(|b| store::sha256(b) == f.2) {
                Some(b) => {
                    let mut p = 0;
                    let raw = get_var(&b, &mut p) as usize;
                    w.live = tl::read_live(&unpack(b[p..].to_vec(), raw));
                }
                // The state is derived data: rebuild it from the timelines rather than refuse to receive.
                None => match rebuild_live(dir, &w.man) {
                    Ok(l) => { eprintln!("{} was damaged; correlation state rebuilt from {} parts", f.0, w.man.parts.len()); w.live = l }
                    Err(e) => eprintln!("warning: correlation state lost, starting empty: {e}"),
                },
            }
        }
        // If the last run was killed, its final rename may be visible but not yet durable.
        // Make it durable before deleting anything it replaced.
        disk::sync_dir(dir);
        w.clean(true);
        Ok(w)
    }
    /// A `merge-` directory may be under construction, so unknown ones are removed only at start-up.
    /// Sources of a finished merge are not in the manifest any more and go as well.
    fn clean(&self, startup: bool) {
        for n in list(&self.dir) {
            let keep = n == "LOCK" || n.starts_with(&format!("MANIFEST-{:016x}.", self.man.gen)) && !n.ends_with(".tmp")
                || self.man.parts.iter().any(|p| p.name == n) || self.man.live.as_ref().is_some_and(|l| l.0 == n)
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
        let b = store::build(input, &self.dir.join(&name), self.cell, self.man.seed, &mut self.live, verbose);
        let raw = tl::write_live(&self.live);
        let ln = format!("live-{:016x}", self.man.gen + 1);
        let mut f = F::create(&self.dir.join(&ln), true);
        let mut h = vec![];
        put_var(&mut h, raw.len() as u64);
        h.extend(pack(&raw));
        f.write_all(&h).unwrap();
        let (z, s) = f.finish();
        self.man.live = Some((ln, z, s));
        self.man.parts.push(Part { name, raw: b.raw, rows: b.rows, open_end: b.open_end, skip_merge: false, files: b.files.clone() });
        b
    }
    /// Record that the receive log exists. Must be called after the log was created and synced.
    pub fn start_receiving(&mut self) { if !self.man.receiving { self.man.receiving = true; self.commit(); self.clean(false) } }
    /// The smallest run of adjacent parts worth joining: at least `fan` of them, together at least
    /// `fan`/2 times the largest, so that big parts are not rewritten for a few small ones.
    /// Order matters for correlation and for `dump`, so only neighbours are joined.
    pub fn merge_plan(&self, fan: usize) -> Option<Vec<Part>> {
        let ps = &self.man.parts;
        let mut best: Option<(u64, usize, usize)> = None;
        for a in 0..ps.len() {
            let (mut sum, mut max) = (0u64, 0u64);
            for b in a..ps.len().min(a + fan * 2) {
                if ps[b].skip_merge { break }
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
            }
            // Leave damaged neighbours alone until the next start.
            None => self.man.parts[at..at + src.len()].iter_mut().for_each(|p| p.skip_merge = true),
        }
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
        let b = std::fs::read(&p).map_err(|e| format!("{}: {e}", wal::name(n)))?;
        let (recs, _) = wal::scan(&b, self.man.seed, false).map_err(|e| format!("{}: {e}", wal::name(n)))?;
        let mut out = Built { raw: 0, rows: 0, open_end: false, files: vec![], alerts: vec![] };
        if !recs.is_empty() {
            for r in &recs { self.man.clients.insert(r.client, r.seq); }
            out = self.add(Payload { recs: recs.into_iter(), cur: &[] }, false);
            disk::sync_dir(&self.dir);
        }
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
    Ok(Part { name: name.into(), raw: src.iter().map(|p| p.raw).sum(), rows: src.iter().map(|p| p.rows).sum(), open_end: src[src.len() - 1].open_end, files: b.files, skip_merge: false })
}

pub const UNFINISHED: &str = "unfinished tail";
/// Read-only view: sealed parts plus the not yet sealed receive logs.
pub struct Db { pub dir: PathBuf, pub man: Manifest, pub parts: Vec<Result<Store, String>>, tail: Vec<Vec<u8>>, tail_bad: Vec<String>, tail_bytes: u64 }
pub struct Found { pub lines: Vec<Vec<u8>>, pub cells: usize, pub damaged: Vec<String> }
impl Db {
    pub fn open(dir: &Path) -> Result<Db, String> {
        // A concurrent commit may delete files between two steps: start over if the manifest moved on.
        loop {
            let man = Manifest::load(dir)?.ok_or("not a store")?;
            let parts: Vec<_> = man.parts.iter().map(|p| guard(|| Store::open(&dir.join(&p.name), &p.files))).collect();
            let (mut tail, mut tail_bad) = (vec![], vec![]);
            let v: Vec<u64> = wals(dir).into_iter().filter(|&n| n >= man.next_wal).collect();
            if v.is_empty() && man.receiving { tail_bad.push(format!("{} is missing", wal::name(man.next_wal))) }
            for (i, &n) in v.iter().enumerate() {
                if n != man.next_wal + i as u64 { tail_bad.push(format!("{} is missing", wal::name(man.next_wal + i as u64))) }
                match std::fs::read(dir.join(wal::name(n))).map_err(|e| e.to_string()).and_then(|b| wal::scan(&b, man.seed, i + 1 == v.len()).map(|(r, len)| (r.iter().flat_map(|r| r.data).copied().collect(), b.len() - len))) {
                    Ok((t, rest)) => {
                        tail.push(t);
                        // Normal while a server is writing; otherwise the reader should know about it.
                        if rest > 0 && File::open(dir.join("LOCK")).is_ok_and(|l| l.try_lock_shared().is_ok()) { tail_bad.push(format!("{}: {UNFINISHED} of {rest} bytes", wal::name(n))) }
                    }
                    Err(e) => tail_bad.push(format!("{}: {e}", wal::name(n))),
                }
            }
            if Manifest::load(dir)?.is_some_and(|m| m.gen != man.gen) { continue }
            let tail_bytes = tail.iter().map(|t: &Vec<u8>| t.len() as u64).sum();
            return Ok(Db { dir: dir.into(), man, parts, tail, tail_bad, tail_bytes });
        }
    }
    fn damaged(&self) -> Vec<String> { self.parts.iter().filter_map(|p| p.as_ref().err().cloned()).chain(self.tail_bad.iter().cloned()).collect() }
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
    /// Correlation needs every segment, so damage is an error instead of a partial answer.
    pub fn hunt(&self, kind: Option<u8>) -> Result<(Vec<(String, tl::Verdict)>, usize), String> {
        if let Some(e) = self.damaged().first() { return Err(e.clone()) }
        guard(|| {
            let (mut src, mut dirs, mut mem) = (vec![], vec![], vec![]);
            let ps: Vec<_> = self.ok().collect();
            for (i, p) in ps.iter().enumerate() { for (o, d) in p.timeline() { src.push((i, o)); dirs.push(d) } }
            for t in &self.tail {
                let (mut ids, mut ev, mut m) = (vec![], vec![], std::collections::HashMap::new());
                for (id, mut e) in t.split(|&c| c == b'\n').filter_map(store::line_event) {
                    e.sess = *m.entry(id).or_insert_with(|| { ids.push(id); ids.len() as u32 - 1 });
                    e.row = ev.len() as u32;
                    ev.push(e);
                }
                if ev.is_empty() { continue }
                let (d, i) = tl::build(&ids, &ev);
                src.push((usize::MAX, mem.len() as u64));
                dirs.push(tl::Dir::parse(&i));
                mem.push(d);
            }
            let (v, n) = tl::hunt(&dirs, kind, |s, o, l| match src[s] {
                (usize::MAX, k) => mem[k as usize][o as usize..o as usize + l].to_vec(),
                (i, base) => ps[i].read_timeline(base + o, l),
            });
            (v.into_iter().map(|(id, x)| (String::from_utf8(decode_plain(Ty::Uuid, 0, &id, 1).buf).unwrap(), x)).collect(), n)
        })
    }
}

/// Compare every file with the manifest. With a replica, replace damaged files by verified copies.
pub fn scrub(dir: &Path, replica: Option<&Path>) -> Result<(usize, Vec<String>, Vec<String>), String> {
    let lock = File::create(dir.join("LOCK")).map_err(|e| e.to_string())?;
    lock.try_lock().map_err(|_| "another process is writing to this store".to_string())?;
    let m = Manifest::load(dir)?.ok_or("not a store")?;
    let (mut n, mut fixed, mut bad) = (0, vec![], vec![]);
    let mut todo: Vec<(PathBuf, &FileRef)> = m.live.iter().map(|f| (PathBuf::from(&f.0), f)).collect();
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
