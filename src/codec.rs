//! Typed value encodings ("plain" blocks) and byte-level helpers.
use crate::lexer::{parse_time, write_time, Term};
use std::cell::RefCell;

pub const LEVEL: i32 = 3;

pub fn put_var(o: &mut Vec<u8>, mut v: u64) {
    while v >= 128 {
        o.push(v as u8 | 128);
        v >>= 7;
    }
    o.push(v as u8);
}
pub fn get_var(b: &[u8], p: &mut usize) -> u64 {
    let (mut v, mut s) = (0u64, 0);
    loop {
        let c = b[*p];
        *p += 1;
        v |= ((c & 127) as u64) << s;
        if c < 128 {
            return v;
        }
        s += 7;
    }
}
pub fn put_bytes(o: &mut Vec<u8>, b: &[u8]) {
    put_var(o, b.len() as u64);
    o.extend_from_slice(b);
}
pub fn get_bytes<'a>(b: &'a [u8], p: &mut usize) -> &'a [u8] {
    let n = get_var(b, p) as usize;
    *p += n;
    &b[*p - n..*p]
}
pub fn zig(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}
pub fn unzig(v: u64) -> i64 {
    (v >> 1) as i64 ^ -((v & 1) as i64)
}

thread_local! {
    // Creating a zstd context per small block is expensive, so each thread keeps one.
    static ZC: RefCell<zstd::bulk::Compressor<'static>> = RefCell::new(zstd::bulk::Compressor::new(LEVEL).unwrap());
    /// Finds long repetitions only. What remains is coded byte by byte, which is several times faster to read.
    static ZF: RefCell<zstd::bulk::Compressor<'static>> = RefCell::new({
        use zstd::zstd_safe::{CParameter::{MinMatch, Strategy}, Strategy::ZSTD_fast};
        let mut c = zstd::bulk::Compressor::new(1).unwrap();
        c.set_parameter(Strategy(ZSTD_fast)).unwrap();
        c.set_parameter(MinMatch(7)).unwrap();
        c
    });
    static ZD: RefCell<zstd::bulk::Decompressor<'static>> = RefCell::new(zstd::bulk::Decompressor::new().unwrap());
}

/// Size of a block that is fast to read, in percent of the smallest one, up to which it is preferred.
const FAST: usize = 102;

/// Compress, falling back to stored bytes when zstd does not help.
pub fn pack(raw: &[u8]) -> Vec<u8> {
    let mut z = ZC.with(|c| c.borrow_mut().compress(raw).unwrap());
    if raw.len() >= 1024 && z.len() * 8 > raw.len() {
        // Short repetitions in codes save next to nothing, but slow every later search down.
        let f = ZF.with(|c| c.borrow_mut().compress(raw).unwrap());
        if f.len() * 100 <= z.len() * FAST { z = f }
    }
    if z.len() < raw.len() { z } else { raw.to_vec() }
}
/// The same for byte planes of `n` values. The planes are unlike each other, so each may get a code of its own:
/// zstd reads several frames in a row as one.
pub fn pack_planes(raw: &[u8], n: usize) -> Vec<u8> {
    let z = pack(raw);
    if n < 256 || raw.len() <= n { return z }
    let o = raw.chunks(n).flat_map(|p| {
        let z = ZC.with(|c| c.borrow_mut().compress(p).unwrap());
        let f = ZF.with(|c| c.borrow_mut().compress(p).unwrap());
        if f.len() * 100 <= z.len() * FAST { f } else { z }
    }).collect::<Vec<u8>>();
    if o.len() < raw.len() && o.len() * 100 <= z.len() * FAST { o } else { z }
}
pub fn unpack(b: Vec<u8>, raw: usize) -> Vec<u8> {
    if b.len() == raw { b } else { ZD.with(|d| d.borrow_mut().decompress(&b, raw)).expect("corrupt block") }
}

/// Unsigned integers as byte planes: u32 codes and ids share this layout.
pub fn planes(v: &[u64]) -> (u8, Vec<u8>) {
    let max = v.iter().copied().max().unwrap_or(0);
    let w = ((64 - max.leading_zeros()).div_ceil(8)).max(1) as usize;
    let n = v.len();
    let mut o = vec![0u8; n * w];
    for (k, pl) in o.chunks_exact_mut(n.max(1)).enumerate() {
        for (d, x) in pl.iter_mut().zip(v) {
            *d = (x >> (8 * k)) as u8;
        }
    }
    (w as u8, o)
}
pub fn planes32(v: &[u32]) -> Vec<u8> {
    let w = (32 - v.iter().copied().max().unwrap_or(0).leading_zeros()).div_ceil(8).max(1) as usize;
    let mut o = Vec::with_capacity(v.len() * w);
    (0..w).for_each(|k| o.extend(v.iter().map(|x| (x >> (8 * k)) as u8)));
    o
}
pub fn unplanes(b: &[u8], n: usize) -> Vec<u64> {
    let mut v = vec![0u64; n];
    if n > 0 {
        for (k, pl) in b.chunks_exact(n).enumerate() {
            for (x, d) in v.iter_mut().zip(pl) {
                *x |= (*d as u64) << (8 * k);
            }
        }
    }
    v
}

/// Some of the values of `planes`, by position.
pub fn pick32(b: &[u8], n: usize, at: &[u32]) -> Vec<u32> {
    let w = if n == 0 { 0 } else { b.len() / n };
    at.iter().map(|&i| { assert!((i as usize) < n); (0..w).fold(0u64, |x, k| x | (b[k * n + i as usize] as u64) << (8 * k)) as u32 }).collect()
}
/// The same for values that are known to fit into 32 bits.
pub fn unplanes32(b: &[u8], n: usize) -> Vec<u32> {
    if n == 0 { return vec![] }
    match b.len() / n {
        1 => b[..n].iter().map(|&x| x as u32).collect(),
        2 => b[..n].iter().zip(&b[n..2 * n]).map(|(&x, &y)| x as u32 | (y as u32) << 8).collect(),
        _ => unplanes(b, n).into_iter().map(|x| x as u32).collect(),
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(u8)]
pub enum Ty { Time = 1, IntDelta, IntPlane, Ip, Uuid, Hex, Text, Dec }
impl Ty {
    pub fn from(b: u8) -> Ty {
        [Ty::Time, Ty::IntDelta, Ty::IntPlane, Ty::Ip, Ty::Uuid, Ty::Hex, Ty::Text, Ty::Dec][b as usize - 1]
    }
}

pub fn parse_int(b: &[u8]) -> Option<u64> {
    if b.is_empty() || b.len() > 18 || (b[0] == b'0' && b.len() > 1) {
        return None;
    }
    let mut v = 0u64;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (c - b'0') as u64;
    }
    Some(v)
}
/// `123.456` as (123456, 3): decimals with a fixed number of digits, such as epoch timestamps.
pub fn parse_dec(b: &[u8]) -> Option<(u64, u16)> {
    let d = b.iter().position(|&c| c == b'.')?;
    let f = b.len() - d - 1;
    if b.len() > 19 || f == 0 { return None }
    let mut v = parse_int(&b[..d])?;
    for &c in &b[d + 1..] {
        if !c.is_ascii_digit() { return None }
        v = v * 10 + (c - b'0') as u64;
    }
    Some((v, f as u16))
}
pub fn parse_ip(b: &[u8]) -> Option<u32> {
    if b.len() < 7 || b.len() > 15 {
        return None;
    }
    let (mut v, mut parts) = (0u32, 0);
    for p in b.split(|&c| c == b'.') {
        let x = parse_int(p)?;
        if x > 255 {
            return None;
        }
        v = v << 8 | x as u32;
        parts += 1;
    }
    (parts == 4).then_some(v)
}
const fn nibbles() -> [u8; 256] {
    let mut t = [255u8; 256];
    let mut i = 0;
    while i < 16 {
        t[b"0123456789abcdef"[i] as usize] = i as u8;
        i += 1;
    }
    t
}
static NIB: [u8; 256] = nibbles();
fn hex_into(b: &[u8], o: &mut Vec<u8>) -> Option<()> {
    let mut bad = 0;
    for p in b.chunks_exact(2) {
        let (h, l) = (NIB[p[0] as usize], NIB[p[1] as usize]);
        bad |= h | l;
        o.push(h << 4 | (l & 15));
    }
    (bad < 16).then_some(())
}
pub fn parse_uuid(b: &[u8]) -> Option<[u8; 16]> {
    if b.len() != 36 || b[8] != b'-' || b[13] != b'-' || b[18] != b'-' || b[23] != b'-' {
        return None;
    }
    let (mut o, mut k, mut bad) = ([0u8; 16], 0, 0);
    for (s, e) in DASH {
        for p in b[s..e].chunks_exact(2) {
            let (h, l) = (NIB[p[0] as usize], NIB[p[1] as usize]);
            bad |= h | l;
            o[k] = h << 4 | (l & 15);
            k += 1;
        }
    }
    (bad < 16).then_some(o)
}
const DASH: [(usize, usize); 5] = [(0, 8), (9, 13), (14, 18), (19, 23), (24, 36)];
fn uuid_into(b: &[u8], o: &mut Vec<u8>) -> Option<()> {
    o.extend_from_slice(&parse_uuid(b)?);
    Some(())
}
fn hex_out(b: &[u8], o: &mut Vec<u8>) {
    for &x in b {
        o.push(b"0123456789abcdef"[(x >> 4) as usize]);
        o.push(b"0123456789abcdef"[(x & 15) as usize]);
    }
}

/// Decimal digits. Much faster than `write!`, and used for every number of a rebuilt line.
pub fn put_int(v: i64, o: &mut Vec<u8>) {
    let (mut b, mut i, mut x) = ([0u8; 20], 20, v.unsigned_abs());
    loop {
        i -= 1;
        b[i] = b'0' + (x % 10) as u8;
        x /= 10;
        if x == 0 { break }
    }
    if v < 0 { o.push(b'-') }
    o.extend_from_slice(&b[i..]);
}

/// Column of byte strings.
#[derive(Default)]
pub struct Strs { pub buf: Vec<u8>, pub off: Vec<u32> }
impl Strs {
    pub fn new() -> Self { Strs { buf: vec![], off: vec![0] } }
    pub fn end(&mut self) { self.off.push(self.buf.len() as u32) }
    pub fn get(&self, i: usize) -> &[u8] { &self.buf[self.off[i] as usize..self.off[i + 1] as usize] }
    pub fn len(&self) -> usize { self.off.len() - 1 }
}

pub struct Plain { pub ty: Ty, pub param: u16, pub raw: Vec<u8>, pub packed: Vec<u8> }
pub fn plain(ty: Ty, param: u16, raw: Vec<u8>) -> Plain {
    let packed = if matches!(ty, Ty::Uuid | Ty::Hex | Ty::Ip) { pack_ids(&raw) } else { pack(&raw) };
    Plain { ty, param, raw, packed }
}
/// Ids are usually random: test a sample before paying for the whole block.
fn pack_ids(raw: &[u8]) -> Vec<u8> {
    let s = &raw[..raw.len().min(4096)];
    if raw.len() > 8192 && pack(s).len() * 100 > s.len() * 97 { raw.to_vec() } else { pack(raw) }
}

/// Pick the narrowest type that reproduces every value byte for byte.
pub fn encode_plain(v: &[&[u8]]) -> Plain {
    let f = v[0];
    if parse_time(f).is_some() {
        if let Some(t) = v.iter().map(|x| parse_time(x)).collect::<Option<Vec<_>>>() {
            return plain(Ty::Time, 0, delta(t.into_iter()));
        }
    }
    if parse_int(f).is_some() {
        if let Some(t) = v.iter().map(|x| parse_int(x)).collect::<Option<Vec<_>>>() {
            let d = delta(t.iter().map(|&x| x as i64));
            let (w, p) = planes(&t);
            let (zd, zp) = (pack(&d), pack_planes(&p, t.len()));
            // Planes are much faster to read.
            return if zd.len() * 100 < zp.len() * 95 {
                Plain { ty: Ty::IntDelta, param: 0, raw: d, packed: zd }
            } else {
                Plain { ty: Ty::IntPlane, param: w as u16, raw: p, packed: zp }
            };
        }
    }
    if let Some((_, k)) = parse_dec(f) {
        if let Some(t) = v.iter().map(|x| parse_dec(x).filter(|d| d.1 == k).map(|d| d.0 as i64)).collect::<Option<Vec<_>>>() {
            return plain(Ty::Dec, k, delta(t.into_iter()));
        }
    }
    if parse_ip(f).is_some() {
        if let Some(t) = v.iter().map(|x| parse_ip(x)).collect::<Option<Vec<_>>>() {
            return plain(Ty::Ip, 0, t.iter().flat_map(|x| x.to_be_bytes()).collect());
        }
    }
    let mut raw = Vec::with_capacity(v.len() * 16);
    if f.len() == 36 && v.iter().try_for_each(|x| uuid_into(x, &mut raw)).is_some() {
        return plain(Ty::Uuid, 0, raw);
    }
    raw.clear();
    if f.len() >= 16 && f.len() % 2 == 0 && v.iter().try_for_each(|x| if x.len() == f.len() { hex_into(x, &mut raw) } else { None }).is_some() {
        return plain(Ty::Hex, (f.len() / 2) as u16, raw);
    }
    raw.clear();
    v.iter().for_each(|x| put_var(&mut raw, x.len() as u64));
    v.iter().for_each(|x| raw.extend_from_slice(x));
    // Text keeps its length range in `param`, so a search can skip the block without reading it.
    let lens = || v.iter().map(|x| x.len().min(255) as u16);
    plain(Ty::Text, lens().min().unwrap() << 8 | lens().max().unwrap(), raw)
}
pub fn delta(it: impl Iterator<Item = i64>) -> Vec<u8> {
    let (mut o, mut p) = (vec![], 0i64);
    for x in it {
        put_var(&mut o, zig(x - p));
        p = x;
    }
    o
}
pub fn undelta(b: &[u8], n: usize) -> Vec<i64> {
    let (mut q, mut p) = (0, 0i64);
    (0..n).map(|_| { p += unzig(get_var(b, &mut q)); p }).collect()
}

pub fn decode_plain(ty: Ty, param: u16, raw: &[u8], n: usize) -> Strs {
    use std::io::Write;
    let mut s = Strs::new();
    s.off.reserve(n);
    match ty {
        Ty::Time => for t in undelta(raw, n) { write_time(t, &mut s.buf); s.end() },
        Ty::IntDelta => for t in undelta(raw, n) { put_int(t, &mut s.buf); s.end() },
        Ty::IntPlane => for t in unplanes(raw, n) { put_int(t as i64, &mut s.buf); s.end() },
        Ty::Dec => for t in undelta(raw, n) { let p = 10i64.pow(param as u32); write!(s.buf, "{}.{:0w$}", t / p, t % p, w = param as usize).unwrap(); s.end() },
        Ty::Ip => for c in raw.chunks_exact(4) { for (i, &x) in c.iter().enumerate() { if i > 0 { s.buf.push(b'.') } put_int(x as i64, &mut s.buf) } s.end() },
        Ty::Uuid => for c in raw.chunks_exact(16) {
            for (i, r) in [0..4, 4..6, 6..8, 8..10, 10..16].into_iter().enumerate() {
                if i > 0 { s.buf.push(b'-') }
                hex_out(&c[r], &mut s.buf);
            }
            s.end()
        },
        Ty::Hex => for c in raw.chunks_exact(param as usize) { hex_out(c, &mut s.buf); s.end() },
        Ty::Text => {
            let mut p = 0;
            let lens: Vec<usize> = (0..n).map(|_| get_var(raw, &mut p) as usize).collect();
            s.buf.extend_from_slice(&raw[p..]);
            let mut a = 0;
            for l in lens { a += l; s.off.push(a as u32) }
        }
    }
    s
}

/// Bytes per value for fixed-width types that can be addressed by row.
pub fn fixed_width(ty: Ty, param: u16) -> Option<usize> {
    match ty { Ty::Ip => Some(4), Ty::Uuid => Some(16), Ty::Hex => Some(param as usize), _ => None }
}
/// Decode only the requested rows, in the requested order.
/// How many values have to be decoded, from the first on, to know these.
pub fn until(rows: &[u32]) -> usize { rows.iter().max().map_or(0, |&r| r as usize + 1) }
pub fn decode_rows(ty: Ty, param: u16, raw: &[u8], n: usize, rows: &[u32]) -> Strs {
    use std::io::Write;
    let mut s = Strs::new();
    if let Some(w) = fixed_width(ty, param) {
        let sub: Vec<u8> = rows.iter().flat_map(|&r| &raw[r as usize * w..][..w]).copied().collect();
        return decode_plain(ty, param, &sub, rows.len());
    }
    match ty {
        Ty::Time => { let t = undelta(raw, until(rows)); for &r in rows { write_time(t[r as usize], &mut s.buf); s.end() } }
        Ty::IntDelta => { let t = undelta(raw, until(rows)); for &r in rows { put_int(t[r as usize], &mut s.buf); s.end() } }
        Ty::Dec => { let t = undelta(raw, until(rows)); for &r in rows { let (t, p) = (t[r as usize], 10i64.pow(param as u32)); write!(s.buf, "{}.{:0w$}", t / p, t % p, w = param as usize).unwrap(); s.end() } }
        Ty::IntPlane => for &r in rows {
            let v = raw.chunks_exact(n).enumerate().fold(0u64, |v, (k, p)| v | (p[r as usize] as u64) << (8 * k));
            put_int(v as i64, &mut s.buf); s.end()
        },
        _ => {
            let mut p = 0;
            let mut a = 0;
            let mut off: Vec<usize> = Vec::with_capacity(until(rows) + 1);
            off.push(0);
            for _ in 0..until(rows) { a += get_var(raw, &mut p) as usize; off.push(a) }
            for _ in until(rows)..n { get_var(raw, &mut p); }
            for &r in rows { s.buf.extend_from_slice(&raw[p + off[r as usize]..p + off[r as usize + 1]]); s.end() }
        }
    }
    s
}

/// A search token pre-parsed into every type, so most columns are rejected without I/O.
pub struct Needle { pub text: Vec<u8>, pub word: Term, time: bool, int: bool, dec: Option<u16>, ip: Option<[u8; 4]>, uuid: Option<Vec<u8>>, hex: Option<Vec<u8>> }
impl Needle {
    pub fn new(t: &[u8]) -> Self {
        let mut u = vec![];
        let mut h = vec![];
        let uuid = uuid_into(t, &mut u).map(|_| u);
        let hex = (t.len() >= 16 && t.len() % 2 == 0 && hex_into(t, &mut h).is_some()).then_some(h);
        Needle { text: t.to_vec(), word: Term::new(t), time: parse_time(t).is_some(), int: parse_int(t).is_some(), dec: parse_dec(t).map(|d| d.1), ip: parse_ip(t).map(|x| x.to_be_bytes()), uuid, hex }
    }
    pub fn possible(&self, ty: Ty, param: u16) -> bool {
        match ty {
            Ty::Time => self.time,
            Ty::IntDelta | Ty::IntPlane => self.int,
            Ty::Dec => self.dec == Some(param),
            Ty::Ip => self.ip.is_some(),
            Ty::Uuid => self.uuid.is_some(),
            Ty::Hex => self.hex.as_ref().is_some_and(|h| h.len() == param as usize),
            Ty::Text => {
                // The text may be a piece of a longer value, so only the maximum length excludes it.
                self.text.len().min(255) as u16 <= param & 255
            }
        }
    }
    /// Rows whose value holds the text (`exact`: equals it), compared in the encoded domain where possible.
    pub fn search(&self, ty: Ty, param: u16, raw: &[u8], n: usize, exact: bool) -> Vec<u32> {
        fn fixed(raw: &[u8], w: usize, k: &[u8]) -> Vec<u32> {
            raw.chunks_exact(w).enumerate().filter(|(_, c)| *c == k).map(|(i, _)| i as u32).collect()
        }
        match ty {
            Ty::Ip => fixed(raw, 4, self.ip.as_ref().unwrap()),
            Ty::Uuid => fixed(raw, 16, self.uuid.as_ref().unwrap()),
            Ty::Hex => fixed(raw, param as usize, self.hex.as_ref().unwrap()),
            Ty::Text if !exact => {
                let mut p = 0;
                let mut ends = Vec::with_capacity(n);
                let mut a = 0;
                for _ in 0..n { a += get_var(raw, &mut p) as usize; ends.push(a) }
                let body = &raw[p..];
                let (mut out, mut from) = (vec![], 0);
                // One substring pass over all values, then confirm inside the value that was hit.
                while let Some(i) = self.word.find(&body[from..]) {
                    let r = ends.partition_point(|&e| e <= from + i);
                    let s = if r == 0 { 0 } else { ends[r - 1] };
                    if self.word.within(&body[s..ends[r]]) { out.push(r as u32) }
                    from = ends[r];
                }
                out
            }
            _ => {
                let s = decode_plain(ty, param, raw, n);
                (0..n).filter(|&i| s.get(i) == &self.text[..]).map(|i| i as u32).collect()
            }
        }
    }
}
