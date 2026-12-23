//! Ordered, resumable feed of everything the store has made durable. Protocol: docs/feed.md.
//!
//! The store is one stream of lines in arrival order, the same bytes that `dump` prints. A position is a
//! byte offset in that stream. Sealing and merging change files but never the stream, and removing old parts
//! only moves its beginning, so a position never changes its meaning and the server keeps no state about its readers.
//!
//! The feed only reads the store directory. It runs as its own process, so a slow or broken reader
//! cannot hold up receiving.
use crate::{db::{wals, Manifest}, disk::guard, server::frame, store::{sha256, Store}, wal};
use std::{collections::VecDeque, fs::File, io::{ErrorKind, Read, Write}, net::{TcpListener, TcpStream}, os::unix::fs::FileExt, path::{Path, PathBuf}, sync::{atomic::{AtomicBool, AtomicUsize, Ordering}, Arc}, time::{Duration, Instant}};
use xxhash_rust::xxh3::xxh3_64_with_seed;

const MAGIC: u32 = 0x3146_4448;
/// Frame kinds.
pub const OPEN: u64 = 1;
pub const READY: u64 = 2;
pub const DATA: u64 = 3;
pub const IDLE: u64 = 4;
pub const STOP: u64 = 5;
/// Position that means "only what arrives from now on".
pub const END: u64 = u64::MAX;
/// Reasons for a STOP frame.
pub const BAD_REQUEST: u64 = 1;
pub const WRONG_STORE: u64 = 2;
pub const NOT_A_LINE: u64 = 3;
pub const AHEAD: u64 = 4;
pub const DAMAGED: u64 = 5;
pub const BUSY: u64 = 6;
/// The position is older than what the store keeps; `next` is the first position that can be read.
pub const EXPIRED: u64 = 7;

/// A frame carries about this much, more only if a single line is longer.
const CHUNK: usize = 1 << 20;
/// Must exceed the largest record of a receive log.
const WINDOW: u64 = 16 << 20;
const READERS: usize = 16;
const POLL: Duration = Duration::from_millis(10);
const HEARTBEAT: Duration = Duration::from_secs(1);

/// Why the feed cannot continue at `at`. `next`: the first position behind damaged or removed data, 0 if unknown.
#[derive(Clone, Debug, PartialEq)]
pub struct Stop { pub code: u64, pub at: u64, pub next: u64, pub msg: String }

/// Identifies the store without revealing the seed that protects its hashes.
fn store_id(m: &Manifest) -> u64 { u64::from_le_bytes(sha256(&[b"hounddb feed ", &m.seed.to_le_bytes()[..]].concat())[..8].try_into().unwrap()) }

/// A part being read. `at`: stream position of cell `ci`.
struct Sealed { store: Store, end: u64, ci: usize, at: u64 }
/// A receive log being read. The open handle outlives the file, which is deleted once it is sealed.
struct Log {
    n: u64,
    f: File,
    /// File offset behind the last parsed record, and the stream position there.
    off: u64,
    end: u64,
    /// Highest file offset that is known to be durable.
    synced: u64,
    /// File size at which nothing more could be parsed.
    tried: u64,
    /// Has a record been seen? Until then, `ingest` may still put a part in front of this log.
    started: bool,
    /// Parsed records that are not known to be durable: (file offset behind the record, lines).
    wait: VecDeque<(u64, Vec<u8>)>,
}

/// Reads the stream from any position, straight from the store directory.
pub struct Reader { dir: PathBuf, man: Manifest, pub store: u64, pos: u64, checked: bool, buf: Vec<u8>, at: u64, sealed: Option<Sealed>, log: Option<Log> }
impl Reader {
    pub fn open(dir: &Path, from: u64) -> Result<Reader, Stop> {
        let mut r = Reader { dir: dir.into(), man: Manifest::default(), store: 0, pos: from, checked: false, buf: vec![], at: 0, sealed: None, log: None };
        r.reload()?;
        r.store = store_id(&r.man);
        if from == END {
            r.pos = r.man.end();
            while r.next(CHUNK)?.is_some() {}
        }
        Ok(r)
    }
    pub fn position(&self) -> u64 { self.pos }
    fn stop<T>(&self, code: u64, next: u64, msg: String) -> Result<T, Stop> { Err(Stop { code, at: self.pos, next, msg }) }

    /// Whole lines from the current position on, with the position of the first. None: nothing more is durable yet.
    pub fn next(&mut self, max: usize) -> Result<Option<(u64, &[u8])>, Stop> {
        while self.pos >= self.at + self.buf.len() as u64 { if !self.fill()? { return Ok(None) } }
        let (from, s) = (self.pos, (self.pos - self.at) as usize);
        if !self.checked && s > 0 && self.buf[s - 1] != b'\n' { return self.stop(NOT_A_LINE, 0, "the position is not the start of a line".into()) }
        self.checked = true;
        let b = &self.buf[s..];
        let n = if b.len() <= max { b.len() } else { memchr::memrchr(b'\n', &b[..max]).or_else(|| memchr::memchr(b'\n', b)).map_or(b.len(), |x| x + 1) };
        self.pos += n as u64;
        Ok(Some((from, &self.buf[s..s + n])))
    }

    /// Pick up a newer manifest. Returns false if there is none.
    fn reload(&mut self) -> Result<bool, Stop> {
        let m = match Manifest::load(&self.dir) { Ok(Some(m)) => m, Ok(None) => return self.stop(DAMAGED, 0, "not a store".into()), Err(e) => return self.stop(DAMAGED, 0, e) };
        if self.man.gen > 0 && m.seed != self.man.seed { return self.stop(WRONG_STORE, 0, "the store was replaced".into()) }
        if m.gen == self.man.gen { return Ok(false) }
        // The writer's rename may be visible before it is durable. Never hand out what a power loss could take back.
        if let Err(e) = File::open(&self.dir).and_then(|d| d.sync_all()) { return self.stop(DAMAGED, 0, format!("sync of the store directory: {e}")) }
        self.man = m;
        Ok(true)
    }

    /// Load the next stretch of the stream into `buf`. False: nothing more is durable yet.
    fn fill(&mut self) -> Result<bool, Stop> {
        (self.at, self.buf) = (self.pos, std::mem::take(&mut self.buf));
        self.buf.clear();
        loop {
            if self.log.is_some() {
                match self.read_log()? { Some(x) => return Ok(x), None => continue }
            }
            if self.sealed.as_ref().is_some_and(|p| self.pos < p.end) { self.read_cell()?; return Ok(true) }
            self.sealed = None;
            if self.pos < self.man.start { return self.stop(EXPIRED, self.man.start, format!("removed: the store now starts at {}", self.man.start)) }
            let mut start = self.man.start;
            let part = self.man.parts.iter().find(|p| { start += p.stream_len(); self.pos < start });
            if let Some(p) = part {
                match guard(|| Store::open(&self.dir.join(&p.name), &p.files)) {
                    Ok(store) => self.sealed = Some(Sealed { store, end: start, ci: 0, at: start - p.stream_len() }),
                    // Merging may have replaced the part since the manifest was read.
                    Err(e) => if !self.reload()? { return self.stop(DAMAGED, start, e) },
                }
            } else if !self.open_log(self.man.next_wal, start)? { return Ok(false) }
        }
    }

    fn read_cell(&mut self) -> Result<(), Stop> {
        let p = self.sealed.as_mut().unwrap();
        let (pos, end) = (self.pos, p.end);
        let bad = |next: u64, msg: String| Err(Stop { code: DAMAGED, at: pos, next, msg });
        loop {
            if p.ci == p.store.cell_count() { return bad(end, format!("{}: shorter than recorded", p.store.name)) }
            let size = p.store.cell_raw(p.ci);
            if size.is_none_or(|n| pos < p.at + n) {
                // Without recorded sizes there is no telling where a damaged cell ends.
                if let Err(e) = p.store.decode_cell(p.ci, &mut self.buf) { self.buf.clear(); return bad(size.map_or(end, |n| p.at + n), e) }
                let n = self.buf.len() as u64;
                if size.is_some_and(|x| x != n) || p.at + n > end { self.buf.clear(); return bad(end, format!("{}: cell {} has a wrong size", p.store.name, p.ci)) }
            }
            self.at = p.at;
            p.at += size.unwrap_or(self.buf.len() as u64);
            p.ci += 1;
            if pos < p.at { return Ok(()) }
        }
    }

    /// Continue with receive log `n`, which starts at stream position `end`. False: there is no log to wait for.
    fn open_log(&mut self, n: u64, end: u64) -> Result<bool, Stop> {
        match File::open(self.dir.join(wal::name(n))) {
            Ok(f) => { self.log = Some(Log { n, f, off: 0, end, synced: 0, tried: 0, started: false, wait: VecDeque::new() }); Ok(true) }
            // Sealed in the meantime: look the position up again.
            Err(e) if e.kind() == ErrorKind::NotFound && self.reload()? => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound && !self.man.receiving => {
                if self.pos > end { return self.stop(AHEAD, 0, format!("the store ends at {end}")) }
                Ok(false)
            }
            Err(e) => self.stop(DAMAGED, 0, format!("{}: {e}", wal::name(n))),
        }
    }

    /// Some(true): `buf` was filled. Some(false): nothing more is durable. None: look again.
    fn read_log(&mut self) -> Result<Option<bool>, Stop> {
        let mut l = self.log.take().unwrap();
        let name = wal::name(l.n);
        // A log is complete, and all of it durable, once a newer one exists or it has been sealed.
        // This has to be determined before looking at the size.
        let all = wals(&self.dir);
        let closed = !all.contains(&l.n) || all.last().is_some_and(|&x| x > l.n);
        let size = match l.f.metadata() { Ok(m) => m.len(), Err(e) => return self.stop(DAMAGED, 0, format!("{name}: {e}")) };
        let mut more = false;
        if size > l.off && (closed || size != l.tried) {
            let mut b = vec![0; (size - l.off).min(WINDOW) as usize];
            let mut n = 0;
            while n < b.len() {
                match l.f.read_at(&mut b[n..], l.off + n as u64) { Ok(0) => break, Ok(k) => n += k, Err(e) if e.kind() == ErrorKind::Interrupted => {} Err(e) => return self.stop(DAMAGED, 0, format!("{name}: {e}")) }
            }
            // A server that restarts cuts off an unfinished tail, so the file can have become shorter.
            if n < b.len() { self.log = Some(l); return Ok(None) }
            let s = match wal::scan_at(&b, l.off, self.man.seed, true) { Ok(s) => s, Err(e) => return self.stop(DAMAGED, 0, format!("{name}: {e}")) };
            let whole = l.off + b.len() as u64 == size;
            // The largest record fits into the window, so only a live log can end in an incomplete one.
            if s.len == 0 && (closed || !whole) { return self.stop(DAMAGED, 0, format!("{name}: damaged record at {}", l.off)) }
            if !l.started && !s.recs.is_empty() {
                // From its first record on, the log's place in the stream is fixed. Was it still the one we know?
                if self.reload()? { return Ok(None) }
                l.started = true;
            }
            l.off += s.len as u64;
            l.synced = l.synced.max(s.synced);
            for (r, e) in s.recs.iter().zip(&s.ends) { l.end += r.data.len() as u64; l.wait.push_back((*e, r.data.to_vec())) }
            l.tried = if s.len == 0 { size } else { 0 };
            more = l.off < size && s.len > 0;
        }
        let held: u64 = l.wait.iter().map(|w| w.1.len() as u64).sum();
        self.at = l.end - held;
        while l.wait.front().is_some_and(|w| closed || w.0 <= l.synced) { self.buf.extend_from_slice(&l.wait.pop_front().unwrap().1) }
        let r = if self.pos < self.at + self.buf.len() as u64 { Some(true) } else {
            (self.at, self.buf) = (self.pos, vec![]);
            if more { None } else if closed && l.off >= size {
                return self.open_log(l.n + 1, l.end).map(|found| if found { None } else { Some(false) });
            } else {
                // `ingest` may have added a part in front of a log that is still empty.
                if !l.started && self.reload()? { return Ok(None) }
                if self.pos > l.end { return self.stop(AHEAD, 0, format!("the store ends at {}", l.end)) }
                Some(false)
            }
        };
        self.log = Some(l);
        Ok(r)
    }
}

// ---------------------------------------------------------------- server

fn read_frame(s: &mut TcpStream, max: usize) -> std::io::Result<(u64, u64, Vec<u8>)> {
    let mut h = [0u8; 32];
    s.read_exact(&mut h)?;
    let u = |i: usize| u64::from_le_bytes(h[i..i + 8].try_into().unwrap());
    let n = u32::from_le_bytes(h[4..8].try_into().unwrap()) as usize;
    if h[..4] != MAGIC.to_le_bytes() || n > max { return Err(std::io::Error::new(ErrorKind::InvalidData, "not a feed frame")) }
    let mut d = vec![0; n];
    s.read_exact(&mut d)?;
    if xxh3_64_with_seed(&d, u(8) ^ u(16)) != u(24) { return Err(std::io::Error::new(ErrorKind::InvalidData, "checksum mismatch")) }
    Ok((u(8), u(16), d))
}
fn put(s: &mut TcpStream, kind: u64, pos: u64, d: &[u8]) -> std::io::Result<()> { s.write_all(&frame(MAGIC, kind, pos, d)) }

/// Err(None): the reader went away.
fn stream(s: &mut TcpStream, dir: &Path, busy: bool, stop: &AtomicBool) -> Result<(), Option<Stop>> {
    let refuse = |code: u64, at: u64, msg: &str| Some(Stop { code, at, next: 0, msg: msg.into() });
    if busy { return Err(refuse(BUSY, 0, "too many readers")) }
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let (kind, from, want) = read_frame(s, 8).map_err(|e| if e.kind() == ErrorKind::InvalidData { refuse(BAD_REQUEST, 0, &e.to_string()) } else { None })?;
    if kind != OPEN || !matches!(want.len(), 0 | 8) { return Err(refuse(BAD_REQUEST, from, "expected an OPEN frame")) }
    let mut r = Reader::open(dir, from)?;
    if want.len() == 8 && want != r.store.to_le_bytes() { return Err(refuse(WRONG_STORE, from, "the position belongs to another store")) }
    put(s, READY, r.position(), &r.store.to_le_bytes()).map_err(|_| None)?;
    let mut quiet: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        if let Some((at, d)) = r.next(CHUNK)? {
            put(s, DATA, at, d).map_err(|_| None)?;
            quiet = None;
            continue;
        }
        if quiet.is_none_or(|t| t.elapsed() >= HEARTBEAT) { put(s, IDLE, r.position(), &[]).map_err(|_| None)?; quiet = Some(Instant::now()) }
        std::thread::sleep(POLL);
    }
    Ok(())
}

/// Serve readers until `stop` is set. Works with or without a running receiver.
pub fn serve(dir: &Path, l: TcpListener, stop: Arc<AtomicBool>) -> Result<(), String> {
    Manifest::load(dir)?.ok_or("not a store")?;
    l.set_nonblocking(true).map_err(|e| e.to_string())?;
    let readers = Arc::new(AtomicUsize::new(0));
    while !stop.load(Ordering::Relaxed) {
        let Ok((mut s, who)) = l.accept() else { std::thread::sleep(POLL); continue };
        let (dir, stop, readers) = (dir.to_path_buf(), stop.clone(), readers.clone());
        std::thread::spawn(move || {
            struct Leave(Arc<AtomicUsize>);
            impl Drop for Leave { fn drop(&mut self) { self.0.fetch_sub(1, Ordering::Relaxed); } }
            let busy = readers.fetch_add(1, Ordering::Relaxed) >= READERS;
            let _leave = Leave(readers);
            let _ = (s.set_nonblocking(false), s.set_nodelay(true));
            if let Err(Some(e)) = stream(&mut s, &dir, busy, &stop) {
                eprintln!("feed to {who} stopped at {}: {}", e.at, e.msg);
                let _ = put(&mut s, STOP, e.at, &[&e.code.to_le_bytes()[..], &e.next.to_le_bytes(), e.msg.as_bytes()].concat());
            }
        });
    }
    Ok(())
}

// ---------------------------------------------------------------- client

#[derive(Debug)]
pub enum Event { Lines(u64, Vec<u8>), Idle(u64) }
#[derive(Debug)]
pub enum Error {
    /// The connection failed: connect again with the last processed position.
    Lost(String),
    /// The server refused to continue: connecting again with the same position will not help.
    Stop(Stop),
}
impl From<std::io::Error> for Error { fn from(e: std::io::Error) -> Self { Error::Lost(e.to_string()) } }
/// One connection to a feed.
pub struct Client { s: TcpStream, pub store: u64, pub start: u64 }
impl Client {
    /// `store`: the id returned with an earlier position. The server then refuses to continue in a different store.
    pub fn open(addr: &str, from: u64, store: Option<u64>) -> Result<Client, Error> {
        let mut s = TcpStream::connect(addr)?;
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(Duration::from_secs(30)))?;
        put(&mut s, OPEN, from, store.map(|x| x.to_le_bytes()).as_ref().map_or(&[], |x| &x[..]))?;
        let mut c = Client { s, store: 0, start: 0 };
        match c.receive()? {
            (READY, at, d) if d.len() == 8 => { (c.store, c.start) = (u64::from_le_bytes(d.try_into().unwrap()), at); Ok(c) }
            _ => Err(Error::Lost("unexpected answer".into())),
        }
    }
    fn receive(&mut self) -> Result<(u64, u64, Vec<u8>), Error> {
        let (k, at, d) = read_frame(&mut self.s, u32::MAX as usize)?;
        if k != STOP || d.len() < 16 { return Ok((k, at, d)) }
        let u = |i: usize| u64::from_le_bytes(d[i..i + 8].try_into().unwrap());
        Err(Error::Stop(Stop { code: u(0), at, next: u(8), msg: String::from_utf8_lossy(&d[16..]).into_owned() }))
    }
    /// Blocks until something arrives. After `Lines(at, d)`, the position to store is `at + d.len()`.
    pub fn next(&mut self) -> Result<Event, Error> {
        match self.receive()? { (DATA, at, d) => Ok(Event::Lines(at, d)), (IDLE, at, _) => Ok(Event::Idle(at)), (k, ..) => Err(Error::Lost(format!("unexpected frame {k}"))) }
    }
}
