//! Receive log. A batch is acknowledged only after its record is synced here.
use crate::disk::{self, F};
use std::{collections::BTreeMap, fs::File, io::{BufReader, ErrorKind, Read, Write}, path::Path};
use xxhash_rust::xxh3::Xxh3;

const MAGIC: u32 = 0x3157_5352;
pub const HEAD: usize = 40;

pub struct Rec<'a> { pub client: u64, pub seq: u64, pub data: &'a [u8] }
fn digest(seed: u64, h: &[u8], d: &[u8]) -> u64 { let mut x = Xxh3::with_seed(seed); x.update(h); x.update(d); x.digest() }

/// A record with sequence number 0 is a marker: it carries no data, only `synced`. The server writes one
/// when it becomes idle, so that the last acknowledged batch is covered as well.
///
/// `synced`: how much of this file was already durable when the record was written. During recovery
/// it separates a torn tail (never acknowledged) from damage to acknowledged data.
pub fn append(f: &mut F, seed: u64, client: u64, seq: u64, synced: u64, data: &[u8]) {
    let mut h = [0u8; HEAD];
    h[..4].copy_from_slice(&MAGIC.to_le_bytes());
    h[4..8].copy_from_slice(&(data.len() as u32).to_le_bytes());
    h[8..16].copy_from_slice(&client.to_le_bytes());
    h[16..24].copy_from_slice(&seq.to_le_bytes());
    h[24..32].copy_from_slice(&synced.to_le_bytes());
    let c = digest(seed, &h[..32], data);
    h[32..].copy_from_slice(&c.to_le_bytes());
    f.write_all(&h).unwrap();
    f.write_all(data).unwrap();
}
fn parse(b: &[u8], seed: u64) -> Option<(Rec<'_>, u64, usize)> {
    if b.len() < HEAD || b[..4] != MAGIC.to_le_bytes() { return None }
    let u = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    let n = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    let d = b.get(HEAD..HEAD + n)?;
    (digest(seed, &b[..32], d) == u(32)).then(|| (Rec { client: u(8), seq: u(16), data: d }, u(24), HEAD + n))
}
/// Returns the valid records and the length they cover. Err: acknowledged data is damaged.
pub fn scan(b: &[u8], seed: u64, last: bool) -> Result<(Vec<Rec<'_>>, usize), String> { scan_at(b, 0, seed, last).map(|x| (x.recs, x.len)) }
/// Part of a receive log: `ends` holds the file offset behind each record, `synced` the highest offset
/// that a record in it proves to be durable.
pub struct Scan<'a> { pub recs: Vec<Rec<'a>>, pub ends: Vec<u64>, pub len: usize, pub synced: u64 }
/// Like `scan`, for bytes `b` that start at a record at file offset `at`.
pub fn scan_at(b: &[u8], at: u64, seed: u64, last: bool) -> Result<Scan<'_>, String> {
    let (mut v, mut ends, mut p, mut durable) = (vec![], vec![], 0, 0);
    while let Some((r, s, n)) = parse(&b[p..], seed) {
        p += n;
        durable = s.max(durable);
        if r.seq > 0 { v.push(r); ends.push(at + p as u64) }
    }
    if p < b.len() {
        if !last { return Err(format!("damaged record at {}", at + p as u64)) }
        for q in memchr::memmem::find_iter(&b[p..], &MAGIC.to_le_bytes()) {
            if let Some((_, synced, _)) = parse(&b[p + q..], seed) {
                if synced > at + p as u64 { return Err(format!("damaged record at {}, before data that was already durable", at + p as u64)) }
            }
        }
    }
    Ok(Scan { recs: v, ends, len: p, synced: durable })
}
/// The lines of a closed log as a stream, holding one record in memory. Every record is verified before its
/// data is handed out. Damage ends the stream: the caller has to look at `damaged` afterwards.
pub struct Lines { f: BufReader<File>, seed: u64, at: u64, buf: Vec<u8>, used: usize, /** last batch per client */ pub clients: BTreeMap<u64, u64>, pub damaged: Option<String> }
impl Lines {
    pub fn open(p: &Path, seed: u64) -> std::io::Result<Lines> { Ok(Lines { f: BufReader::new(File::open(p)?), seed, at: 0, buf: vec![], used: HEAD, clients: BTreeMap::new(), damaged: None }) }
    /// Is there data to read? Loads the next record if necessary.
    pub fn more(&mut self) -> bool {
        while self.used >= self.buf.len() {
            if self.damaged.is_some() { return false }
            match self.record() {
                Ok(true) => {}
                Ok(false) => return false,
                Err(e) => { self.damaged = Some(if e.kind() == ErrorKind::UnexpectedEof { format!("damaged record at {}", self.at) } else { e.to_string() }); self.buf.clear(); return false }
            }
        }
        true
    }
    fn record(&mut self) -> std::io::Result<bool> {
        self.buf.clear();
        self.used = HEAD;
        if self.f.by_ref().take(HEAD as u64).read_to_end(&mut self.buf)? == 0 { return Ok(false) }
        let bad = || std::io::Error::from(ErrorKind::UnexpectedEof);
        if self.buf.len() < HEAD || self.buf[..4] != MAGIC.to_le_bytes() { return Err(bad()) }
        let n = u32::from_le_bytes(self.buf[4..8].try_into().unwrap()) as u64;
        // `take` keeps a damaged length from reserving memory.
        self.f.by_ref().take(n).read_to_end(&mut self.buf)?;
        let (r, _, len) = parse(&self.buf, self.seed).ok_or_else(bad)?;
        if r.seq > 0 { self.clients.insert(r.client, r.seq); }
        self.at += len as u64;
        Ok(true)
    }
}
impl Read for Lines {
    fn read(&mut self, o: &mut [u8]) -> std::io::Result<usize> {
        if !self.more() { return Ok(0) }
        let n = o.len().min(self.buf.len() - self.used);
        o[..n].copy_from_slice(&self.buf[self.used..self.used + n]);
        self.used += n;
        Ok(n)
    }
}
pub fn name(n: u64) -> String { format!("wal-{n:016x}") }
/// Discard a torn tail and make the surviving records durable before anyone relies on them.
pub fn settle(p: &Path, len: usize) { disk::truncate(p, len as u64) }
