//! Receive log. A batch is acknowledged only after its record is synced here.
use crate::disk::{self, F};
use std::{io::Write, path::Path};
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
pub fn name(n: u64) -> String { format!("wal-{n:016x}") }
/// Discard a torn tail and make the surviving records durable before anyone relies on them.
pub fn settle(p: &Path, len: usize) { disk::truncate(p, len as u64) }
