//! Self-contained cells: residual blocks followed by the cell's own rules.
//! Only a small directory stays in memory; rules are read when a cell is actually visited.
use crate::{codec::*, disk::{self, corrupt, guard, F}, fields, lexer::*};
use rustc_hash::FxHashMap;
use std::{cell::{Cell as C, RefCell}, collections::BTreeMap, fs::File, io::{Read, Write}, os::unix::fs::FileExt, path::Path, rc::Rc, sync::{mpsc, Arc, Mutex}, time::Instant};
use xxhash_rust::xxh3::xxh3_64_with_seed;

const BITS_PER_KEY: u64 = 30;
const HASHES: u64 = 21;
/// Caps that stop hostile input (a new format on every line) from inflating the rules.
const MAX_SKELETONS: usize = 1024;
const MIN_ROWS: usize = 32;
const INLINE_COUNTS: usize = 64;
const INLINE_CLASS: usize = 256;
const MAX_CLASSES: usize = 256;
/// Memory budgets: buffers are flushed as a new segment once they reach these sizes.
const MAP_KEYS: usize = 2_000_000;
const SUMMARY_CELLS: usize = 64;
const SUMMARY_VALUES: usize = 1024;

/// Offsets are relative to the start of the cell. `sum` covers the stored bytes.
/// Incompressible id blocks use checksummed pages instead (recognised by their length).
#[derive(Clone, Copy, Default)]
struct Blk { off: u64, len: u32, raw: u32, sum: u32 }
#[derive(Clone, Copy)]
struct PlainRef { ty: Ty, param: u16, n: u32, blk: Blk }

/// A value dictionary shared by every column of the cell that holds the same kind of value.
struct Class { vals: PlainRef, inline: Option<Vec<Vec<u8>>> }
/// Column code -> class entry.
enum Ids { Same, Inline(Vec<u32>), Block(Blk) }
struct Dict { class: u16, n: u32, ids: Ids, counts: Option<Vec<u32>> }
enum How {
    Codes(Blk),
    /// Determined by dictionary column `src`, plus an exception list.
    Dep { src: u16, map: Blk, nexc: u32, exc: Blk },
}
enum Col {
    Const(Vec<u8>),
    Plain(PlainRef),
    /// Integer equal to the timestamp in column `src` plus a residual.
    TimeRel { src: u16, blk: Blk },
    Dict(Dict, How),
}
struct Group { skel: Vec<u8>, rows: u32, cols: Vec<Col> }
struct Rules { rows: u32, order: Blk, raw_rows: u32, rawb: Blk, classes: Vec<Class>, groups: Vec<Group> }

/// The bytes of one cell.
struct Out(Vec<u8>);
impl Out {
    fn put(&mut self, raw: &[u8]) -> Blk { self.put_packed(&pack(raw), raw.len()) }
    fn put_packed(&mut self, z: &[u8], raw: usize) -> Blk {
        self.0.extend_from_slice(z);
        Blk { off: (self.0.len() - z.len()) as u64, len: z.len() as u32, raw: raw as u32, sum: disk::sum(z) }
    }
    fn plain(&mut self, v: &[&[u8]]) -> PlainRef {
        self.typed(encode_plain(v), v.len())
    }
    fn typed(&mut self, p: Plain, n: usize) -> PlainRef {
        let paged = fixed_width(p.ty, p.param).is_some() && p.packed.len() == p.raw.len();
        let blk = if paged { Blk { sum: 0, ..self.put_packed(&disk::to_pages(&p.raw), p.raw.len()) } } else { self.put_packed(&p.packed, p.raw.len()) };
        PlainRef { ty: p.ty, param: p.param, n: n as u32, blk }
    }
}

// ---------------------------------------------------------------- rule (de)serialisation

/// Blocks are mostly consecutive, so offsets are stored relative to the previous block's end.
struct W { o: Vec<u8>, end: u64 }
impl W {
    fn v(&mut self, x: u64) { put_var(&mut self.o, x) }
    fn b(&mut self, b: &[u8]) { put_bytes(&mut self.o, b) }
    fn blk(&mut self, b: Blk) {
        self.v(zig(b.off as i64 - self.end as i64)); self.v(b.len as u64); self.v(b.raw as u64 ^ b.len as u64);
        self.o.extend_from_slice(&b.sum.to_le_bytes());
        self.end = b.off + b.len as u64;
    }
    fn plain(&mut self, r: &PlainRef) { self.o.push(r.ty as u8); self.v(r.param as u64); self.v(r.n as u64); self.blk(r.blk) }
}
struct Rd<'a> { b: &'a [u8], p: usize, end: u64 }
impl Rd<'_> {
    fn v(&mut self) -> u64 { get_var(self.b, &mut self.p) }
    fn byte(&mut self) -> u8 { self.p += 1; self.b[self.p - 1] }
    fn bytes(&mut self) -> Vec<u8> { get_bytes(self.b, &mut self.p).to_vec() }
    fn blk(&mut self) -> Blk {
        let off = (self.end as i64 + unzig(self.v())) as u64;
        let len = self.v();
        self.end = off + len;
        let raw = (self.v() ^ len) as u32;
        self.p += 4;
        Blk { off, len: len as u32, raw, sum: u32::from_le_bytes(self.b[self.p - 4..self.p].try_into().unwrap()) }
    }
    fn plain(&mut self) -> PlainRef { let ty = Ty::from(self.byte()); PlainRef { ty, param: self.v() as u16, n: self.v() as u32, blk: self.blk() } }
}
impl Rules {
    fn write(&self) -> Vec<u8> {
        let mut w = W { o: vec![], end: 0 };
        w.v(self.rows as u64); w.blk(self.order); w.v(self.raw_rows as u64); w.blk(self.rawb);
        w.v(self.classes.len() as u64);
        for c in &self.classes {
            w.o.push(c.inline.is_some() as u8);
            match &c.inline { Some(v) => { w.v(v.len() as u64); v.iter().for_each(|x| w.b(x)) } None => w.plain(&c.vals) }
        }
        w.v(self.groups.len() as u64);
        for g in &self.groups {
            w.b(&g.skel); w.v(g.rows as u64); w.v(g.cols.len() as u64);
            for k in &g.cols { match k {
                Col::Const(v) => { w.o.push(0); w.b(v) }
                Col::Plain(r) => { w.o.push(1); w.plain(r) }
                Col::TimeRel { src, blk } => { w.o.push(2); w.v(*src as u64); w.blk(*blk) }
                Col::Dict(d, how) => {
                    w.o.push(3 + matches!(how, How::Dep { .. }) as u8);
                    w.v(d.class as u64); w.v(d.n as u64);
                    match &d.ids {
                        Ids::Same => w.o.push(0),
                        Ids::Inline(v) => { w.o.push(1); v.iter().for_each(|&x| w.v(x as u64)) }
                        Ids::Block(b) => { w.o.push(2); w.blk(*b) }
                    }
                    if d.n as usize <= INLINE_COUNTS { d.counts.as_ref().unwrap().iter().for_each(|&x| w.v(x as u64)) }
                    match how { How::Codes(b) => w.blk(*b), How::Dep { src, map, nexc, exc } => { w.v(*src as u64); w.blk(*map); w.v(*nexc as u64); w.blk(*exc) } }
                }
            } }
        }
        w.o
    }
    fn read(b: &[u8]) -> Rules {
        let r = &mut Rd { b, p: 0, end: 0 };
        let (rows, order, raw_rows, rawb) = (r.v() as u32, r.blk(), r.v() as u32, r.blk());
        let classes = (0..r.v()).map(|_| if r.byte() == 1 {
            let v: Vec<Vec<u8>> = (0..r.v()).map(|_| r.bytes()).collect();
            Class { vals: PlainRef { ty: Ty::Text, param: 0, n: v.len() as u32, blk: Blk::default() }, inline: Some(v) }
        } else { Class { vals: r.plain(), inline: None } }).collect();
        let groups = (0..r.v()).map(|_| {
            let (skel, rows, nc) = (r.bytes(), r.v() as u32, r.v());
            let cols = (0..nc).map(|_| match r.byte() {
                0 => Col::Const(r.bytes()),
                1 => Col::Plain(r.plain()),
                2 => Col::TimeRel { src: r.v() as u16, blk: r.blk() },
                k => {
                    let (class, n) = (r.v() as u16, r.v() as u32);
                    let ids = match r.byte() { 0 => Ids::Same, 1 => Ids::Inline((0..n).map(|_| r.v() as u32).collect()), _ => Ids::Block(r.blk()) };
                    let counts = (n as usize <= INLINE_COUNTS).then(|| (0..n).map(|_| r.v() as u32).collect());
                    let how = if k == 3 { How::Codes(r.blk()) } else { How::Dep { src: r.v() as u16, map: r.blk(), nexc: r.v() as u32, exc: r.blk() } };
                    Col::Dict(Dict { class, n, ids, counts }, how)
                }
            }).collect();
            Group { skel, rows, cols }
        }).collect();
        Rules { rows, order, raw_rows, rawb, classes, groups }
    }
}

// ---------------------------------------------------------------- encoding

/// Distinct byte strings, numbered in the order in which they came. The hash is the one of the map layer, so
/// values without delimiters are hashed once for both.
#[derive(Default)]
struct Set<'a> { vals: Vec<&'a [u8]>, hashes: Vec<u64>, /** upper half of the hash, number + 1 */ slots: Vec<u64> }
impl<'a> Set<'a> {
    /// The number of `v`, or the slot where it belongs.
    fn find(&self, v: &[u8], h: u64) -> Result<u32, usize> {
        let mask = self.slots.len() - 1;
        let mut i = h as usize & mask;
        loop {
            let s = self.slots[i];
            if s == 0 { return Err(i) }
            if (s ^ h) >> 32 == 0 && self.vals[s as u32 as usize - 1] == v { return Ok(s as u32 - 1) }
            i = (i + 1) & mask;
        }
    }
    fn add(&mut self, v: &'a [u8], h: u64) -> u32 {
        if self.vals.len() * 2 >= self.slots.len() {
            let n = (self.slots.len() * 4).max(64);
            self.slots.clear();
            self.slots.resize(n, 0);
            for (k, &h) in self.hashes.iter().enumerate() {
                let mut i = h as usize & (n - 1);
                while self.slots[i] != 0 { i = (i + 1) & (n - 1) }
                self.slots[i] = h >> 32 << 32 | (k as u64 + 1);
            }
        }
        self.find(v, h).unwrap_or_else(|i| {
            self.vals.push(v);
            self.hashes.push(h);
            self.slots[i] = h >> 32 << 32 | self.vals.len() as u64;
            self.vals.len() as u32 - 1
        })
    }
}
/// A column. `toks` is kept only if it is not stored as codes.
struct Work<'a> { toks: Vec<(u32, u32)>, uniq: Vec<&'a [u8]>, hashes: Vec<u64>, codes: Vec<u32>, dict: bool, class: u16, ids: Vec<u32> }
impl Work<'_> { fn vals<'r>(&self, raw: &'r [u8]) -> Vec<&'r [u8]> { self.toks.iter().map(|&(s, e)| &raw[s as usize..e as usize]).collect() } }

fn analyse(raw: &[u8], toks: Vec<(u32, u32)>, seed: u64) -> Work<'_> {
    let rows = toks.len();
    let (mut set, mut codes) = (Set::default(), Vec::with_capacity(rows));
    let mut last: (&[u8], u32) = (&[], u32::MAX);
    let mut dict = true;
    for (i, &(s, e)) in toks.iter().enumerate() {
        let v = &raw[s as usize..e as usize];
        if last.1 == u32::MAX || v != last.0 { last = (v, set.add(v, xxh3_64_with_seed(v, seed))) }
        codes.push(last.1);
        // Nearly unique so far: a dictionary will not pay off, stop hashing.
        if i == 2047 && set.vals.len() > 1900 { dict = false; break }
    }
    dict &= set.vals.len() * 4 <= rows * 3 || set.vals.len() == 1;
    if dict { Work { toks: vec![], uniq: set.vals, hashes: set.hashes, codes, dict, class: 0, ids: vec![] } } else { Work { toks, uniq: vec![], hashes: vec![], codes: vec![], dict, class: 0, ids: vec![] } }
}

/// Put columns that hold the same kind of values into one shared dictionary.
fn classify<'a>(gs: &mut [Vec<Work<'a>>]) -> Vec<Set<'a>> {
    let mut cl: Vec<Set<'a>> = vec![];
    for w in gs.iter_mut().flatten().filter(|w| w.dict && w.uniq.len() > 1) {
        let n = w.uniq.len();
        let m = n.min(8);
        let found = cl.iter().position(|c| (0..m).filter(|i| c.find(w.uniq[i * n / m], w.hashes[i * n / m]).is_ok()).count() * 2 >= m);
        let k = match found {
            Some(k) => k,
            None if cl.len() < MAX_CLASSES => { cl.push(Set::default()); cl.len() - 1 }
            None => cl.len() - 1,
        };
        w.class = k as u16;
        w.ids = w.uniq.iter().zip(&w.hashes).map(|(u, &h)| cl[k].add(u, h)).collect();
    }
    cl
}

fn dep_cost(a: &[u32], na: usize, b: &[u32], limit: usize) -> Option<(Vec<u32>, usize)> {
    let mut map = vec![u32::MAX; na];
    let mut miss = 0;
    for (&x, &y) in a.iter().zip(b) {
        let m = &mut map[x as usize];
        if *m == u32::MAX { *m = y } else if *m != y {
            miss += 1;
            if miss > limit { return None }
        }
    }
    Some((map, miss))
}
/// `hashes`: of the whole values, if they are known already.
fn index_values(ty: Ty, v: &[&[u8]], hashes: &[u64], keys: &mut Keys) {
    // Timestamps and integers are range-like values, not identifiers: they stay out of the map.
    let (s, mut low) = (keys.seed, vec![]);
    match ty {
        Ty::Time | Ty::IntDelta | Ty::IntPlane | Ty::Dec => {}
        Ty::Text => {
            // Hosts and path words repeat a lot: a small cache keeps most duplicates out of the key list.
            let mut recent = [0u64; 256];
            for (i, x) in v.iter().enumerate() {
                let y = lower(x, &mut low);
                let known = !hashes.is_empty() && y.as_ptr() == x.as_ptr();
                words(x, |a, b| {
                    let p = &y[a..b];
                    if !indexed(p) { return }
                    let h = if known && p.len() == x.len() { hashes[i] } else { xxh3_64_with_seed(p, s) };
                    let r = &mut recent[h as usize & 255];
                    if *r != h { *r = h; keys.k.push(h) }
                })
            }
        }
        _ if !hashes.is_empty() && !v.iter().any(|x| x.iter().any(u8::is_ascii_uppercase)) => keys.k.extend_from_slice(hashes),
        _ => keys.k.extend(v.iter().map(|x| xxh3_64_with_seed(lower(x, &mut low), s))),
    }
}
/// The map knows words in lower case only, so that it serves searches with and without regard to case.
fn lower<'a>(t: &'a [u8], buf: &'a mut Vec<u8>) -> &'a [u8] {
    if !t.iter().any(u8::is_ascii_uppercase) { return t }
    buf.clear();
    buf.extend(t.iter().map(u8::to_ascii_lowercase));
    buf
}
/// A piece of an ISO timestamp, in lower case. Such a value is stored as a time, which is not in the map.
fn of_time(t: &[u8]) -> bool {
    let like = |p: &[u8]| t.len() == p.len() && t.iter().zip(p).all(|(c, p)| if *p == b'0' { c.is_ascii_digit() } else { c == p });
    like(b"0000-00-00t00") || like(b"00.000z")
}
/// Hashes use a random per-store seed, so log content cannot be crafted to collide.
struct Keys { k: Vec<u64>, seed: u64 }
fn indexed(t: &[u8]) -> bool { !t.first().is_some_and(|c| c.is_ascii_digit()) || (parse_int(t).is_none() && parse_dec(t).is_none() && parse_time(t).is_none()) }

/// Also returns the column of the group's timestamps, if it has one, and these as milliseconds.
fn encode_group(raw: &[u8], ws: Vec<Work>, skel: Vec<u8>, rows: usize, out: &mut Out, keys: &mut Keys, stats: &mut [u32; 5]) -> (Group, Option<(u16, Vec<i64>)>) {
    let nc = ws.len();
    let at = |t: &(u32, u32)| &raw[t.0 as usize..t.1 as usize];
    let time: Option<(u16, Vec<i64>)> = ws.iter().enumerate().find(|(_, w)| !w.dict && parse_time(at(&w.toks[0])).is_some())
        .and_then(|(i, w)| w.toks.iter().map(|t| parse_time(at(t))).collect::<Option<Vec<_>>>().map(|t| (i as u16, t)));
    // Low-cardinality columns first, each depending only on later ones: this keeps dependencies acyclic.
    let mut ord: Vec<usize> = (0..nc).collect();
    ord.sort_by_key(|&c| if ws[c].dict { ws[c].uniq.len() } else { usize::MAX });
    let mut cols: Vec<Option<Col>> = (0..nc).map(|_| None).collect();
    for (oi, &c) in ord.iter().enumerate() {
        let w = &ws[c];
        let u = w.uniq.len();
        cols[c] = Some(if w.dict && u == 1 {
            stats[0] += 1;
            index_values(Ty::Text, &w.uniq, &w.hashes, keys);
            Col::Const(w.uniq[0].to_vec())
        } else if let Some((_, t)) = time.as_ref().filter(|t| t.0 as usize == c) {
            stats[2] += 1;
            Col::Plain(out.typed(plain(Ty::Time, 0, delta(t.iter().copied())), rows))
        } else if !w.dict {
            let vals = w.vals(raw);
            let rel = time.as_ref().and_then(|(i, t)| {
                vals.iter().zip(t).map(|(v, t)| parse_int(v).map(|x| x as i64 - t).filter(|d| d.abs() < 86_400_000)).collect::<Option<Vec<_>>>().map(|d| (*i, d))
            });
            if let Some((src, d)) = rel {
                stats[1] += 1;
                Col::TimeRel { src, blk: out.put(&delta(d.into_iter())) }
            } else {
                stats[2] += 1;
                let r = out.plain(&vals);
                index_values(r.ty, &vals, &[], keys);
                Col::Plain(r)
            }
        } else {
            let ids = if w.ids.iter().enumerate().all(|(i, &x)| i as u32 == x) { Ids::Same }
                else if u <= INLINE_COUNTS { Ids::Inline(w.ids.clone()) }
                else { Ids::Block(out.put(&planes32(&w.ids))) };
            let counts = (u <= INLINE_COUNTS).then(|| {
                let mut n = vec![0u32; u];
                w.codes.iter().for_each(|&x| n[x as usize] += 1);
                n
            });
            let d = Dict { class: w.class, n: u as u32, ids, counts };
            let codes = planes32(&w.codes);
            let zc = pack_planes(&codes, rows);
            let best = ord[oi + 1..].iter().filter(|&&a| ws[a].dict)
                .filter_map(|&a| dep_cost(&ws[a].codes, ws[a].uniq.len(), &w.codes, rows / 10).map(|(m, e)| (e * 3 + ws[a].uniq.len(), a, m)))
                .min_by_key(|x| x.0);
            let mut how = None;
            if let Some((_, a, map)) = best {
                let exc: Vec<(u32, u32)> = ws[a].codes.iter().zip(&w.codes).enumerate().filter(|(_, (&x, &y))| map[x as usize] != y).map(|(r, (_, &y))| (r as u32, y)).collect();
                let m = planes32(&map);
                let mut e = delta(exc.iter().map(|x| x.0 as i64));
                exc.iter().for_each(|x| put_var(&mut e, x.1 as u64));
                let (zm, ze) = (pack_planes(&m, map.len()), pack(&e));
                // Reading such a column means reading the other one too: only for a large gain.
                if (zm.len() + ze.len()) * 2 < zc.len() {
                    stats[3] += 1;
                    let map = out.put_packed(&zm, m.len());
                    how = Some(How::Dep { src: a as u16, map, nexc: exc.len() as u32, exc: out.put_packed(&ze, e.len()) });
                }
            }
            Col::Dict(d, how.unwrap_or_else(|| { stats[4] += 1; How::Codes(out.put_packed(&zc, codes.len())) }))
        });
    }
    (Group { skel, rows: rows as u32, cols: cols.into_iter().map(|c| c.unwrap()).collect() }, time)
}

/// Token index of the scalar value that directly follows JSON key `name`.
fn key_col(skel: &[u8], name: &str) -> Option<usize> { key_cols(skel).into_iter().find(|(k, _)| *k == name.as_bytes()).map(|x| x.1) }
fn key_cols(skel: &[u8]) -> Vec<(&[u8], usize)> {
    let (mut v, mut i, mut holes) = (vec![], 0, 0);
    while i < skel.len() {
        if skel[i] == HOLE { holes += 1 } else if skel[i] == b'"' && skel.get(i + 1) != Some(&HOLE) {
            let mut j = i + 1;
            while j < skel.len() && skel[j] != b'"' { j += if skel[j] == b'\\' { 2 } else { 1 } }
            let r = skel.get(j + 1..).unwrap_or(&[]);
            if r.starts_with(&[b':', HOLE]) || r.starts_with(&[b':', b'"', HOLE]) { v.push((&skel[i + 1..j], holes)) }
            i = j;
        } else if skel[i] == b'"' { holes += 1; i += 2 }
        i += 1;
    }
    v
}
fn probe(a: u64, m: u64) -> impl Iterator<Item = u64> {
    let b = a.rotate_left(32).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..HASHES).map(move |i| ((a.wrapping_add(i.wrapping_mul(b)) as u128 * m as u128) >> 64) as u64)
}
fn for_tokens(l: &[u8], mut f: impl FnMut(&[u8])) {
    let (mut s, mut t) = (vec![], vec![]);
    lex_any(l, &mut s, &mut t);
    t.iter().for_each(|&(a, b)| f(&l[a as usize..b as usize]))
}

/// Value counts per JSON key over a run of cells. None: too many values, or a cell could not answer from its rules.
type Summary = BTreeMap<Vec<u8>, Option<BTreeMap<Vec<u8>, u64>>>;
fn add(s: &mut Summary, k: &[u8], v: Option<(&[u8], u64)>) {
    let e = s.entry(k.to_vec()).or_insert_with(|| Some(BTreeMap::new()));
    if let Some(m) = e {
        match v {
            Some((v, n)) if m.contains_key(v) || m.len() < SUMMARY_VALUES => *m.entry(v.to_vec()).or_default() += n,
            _ => *e = None,
        }
    }
}

struct Files { map: F, sum: F }
/// `raw`: bytes of log in the cell, final newline included. 0 in parts written before this was recorded.
#[derive(Clone, Copy)]
struct CellPos { base: u64, rules: Blk, raw: u64, times: Option<Times> }

/// Event times in a cell, found by the built-in rule (`fields::time_hole`). `min > max`: no line has one.
#[derive(Clone, Copy, Debug)]
pub struct Times { pub min: i64, pub max: i64, pub untimed: u64 }
impl Times {
    fn none() -> Times { Times { min: i64::MAX, max: i64::MIN, untimed: 0 } }
    fn add(&mut self, t: i64) { self.min = self.min.min(t); self.max = self.max.max(t) }
}

/// What a finished part contributes to the manifest.
pub struct Built { pub raw: u64, pub rows: u64, pub open_end: bool, pub files: Vec<(String, u64, [u8; 32])> }

/// One encoded cell, with everything that the other files of the part need to know about it.
struct Encoded { bytes: Vec<u8>, rules: Blk, raw: u64, rows: u64, raw_rows: u64, groups: usize, times: Times, keys: Vec<u64>, summary: Summary, stats: [u32; 5], lex: f64, secs: f64 }
/// Encode whole lines. Depends on nothing but its input, so cells can be encoded in parallel.
fn encode_cell(raw: &[u8], seed: u64) -> Encoded {
    struct G { toks: Vec<(u32, u32)>, nc: usize, rows: usize, shape: Option<Shape> }
    let t = Instant::now();
    let (mut skel, mut tk) = (vec![], vec![]);
    let mut map: FxHashMap<Vec<u8>, usize> = Default::default();
    let mut gs: Vec<G> = vec![];
    let (mut gid, mut lines) = (vec![], vec![]);
    let (mut p, mut last, mut streak) = (0u32, usize::MAX, 0);
    for line in raw.split_inclusive(|&c| c == b'\n') {
        let l = &line[..line.len() - 1];
        tk.clear();
        let mut g = usize::MAX;
        // Only predict when the previous lines suggest that it will succeed.
        if streak >= 2 {
            if let Some(sh) = &gs[last].shape {
                if lex_as(l, sh, &mut tk) { g = last } else { tk.clear() }
            }
        }
        if g == usize::MAX {
            skel.clear();
            let k = lex(l, &mut skel, &mut tk);
            if k != Lexed::Raw {
                g = match map.get(&skel) {
                    Some(&g) => g,
                    None if gs.len() < MAX_SKELETONS => {
                        let shape = (k == Lexed::Clean).then(|| Shape::new(&skel));
                        gs.push(G { toks: vec![], nc: tk.len(), rows: 0, shape });
                        map.insert(skel.clone(), gs.len() - 1);
                        gs.len() - 1
                    }
                    None => usize::MAX,
                };
            }
        }
        if g != usize::MAX {
            let gr = &mut gs[g];
            gr.rows += 1;
            gr.toks.extend(tk.iter().map(|&(s, e)| (s + p, e + p)));
        }
        streak = if g != usize::MAX && g == last { streak + 1 } else { 0 };
        last = g;
        gid.push(g as u32);
        lines.push((p, p + l.len() as u32));
        p += line.len() as u32;
    }
    let t_lex = t.elapsed().as_secs_f64();

    let t = Instant::now();
    let mut out = Out(Vec::with_capacity(raw.len() / 8));
    let (mut keys, mut times, mut summary, mut stats) = (Keys { k: vec![], seed }, Times::none(), Summary::new(), [0u32; 5]);
    let mut names: Vec<Vec<u8>> = vec![vec![]; gs.len()];
    for (k, v) in map { names[v] = k }
    // Rare shapes are not worth a rule: store them raw.
    let (mut remap, mut kept, mut works) = (vec![0u32; gs.len()], vec![], vec![]);
    for (i, g) in gs.iter_mut().enumerate() {
        if g.rows < MIN_ROWS || g.nc == 0 { continue }
        kept.push(i);
        remap[i] = kept.len() as u32;
        // Column by column from here on; the row-wise list is not needed any more.
        let toks = std::mem::take(&mut g.toks);
        works.push((0..g.nc).map(|c| analyse(raw, toks[c..].iter().step_by(g.nc).copied().collect(), seed)).collect::<Vec<Work>>());
    }
    let classes: Vec<Class> = classify(&mut works).into_iter().map(|c| {
        let v = c.vals;
        if v.len() <= INLINE_CLASS {
            index_values(Ty::Text, &v, &c.hashes, &mut keys);
            Class { vals: PlainRef { ty: Ty::Text, param: 0, n: v.len() as u32, blk: Blk::default() }, inline: Some(v.iter().map(|x| x.to_vec()).collect()) }
        } else {
            let r = out.plain(&v);
            index_values(r.ty, &v, &c.hashes, &mut keys);
            Class { vals: r, inline: None }
        }
    }).collect();
    let mut groups: Vec<Group> = vec![];
    for (w, &i) in works.into_iter().zip(&kept) {
        let hole = fields::time_hole(&names[i]);
        // Columns that became codes are looked at through their dictionary.
        let known: Option<Vec<Option<i64>>> = hole.as_ref().filter(|h| w[h.hole].dict).map(|h| { let u: Vec<Option<i64>> = w[h.hole].uniq.iter().map(|v| h.parse(v)).collect(); w[h.hole].codes.iter().map(|&c| u[c as usize]).collect() });
        let toks = hole.as_ref().filter(|_| known.is_none()).map(|h| w[h.hole].toks.clone());
        let (g, t) = encode_group(raw, w, std::mem::take(&mut names[i]), gs[i].rows, &mut out, &mut keys, &mut stats);
        match (hole, known, t) {
            (None, ..) => times.untimed += g.rows as u64,
            (Some(h), None, Some((c, t))) if c as usize == h.hole => t.into_iter().for_each(|t| times.add(t)),
            (Some(h), None, _) => toks.unwrap().iter().for_each(|&(s, e)| match h.parse(&raw[s as usize..e as usize]) { Some(t) => times.add(t), None => times.untimed += 1 }),
            (_, Some(k), _) => k.into_iter().for_each(|t| match t { Some(t) => times.add(t), None => times.untimed += 1 }),
        }
        groups.push(g);
    }
    for g in &groups {
        for (k, c) in key_cols(&g.skel) {
            match &g.cols[c] {
                Col::Const(v) => add(&mut summary, k, Some((v, g.rows as u64))),
                Col::Dict(Dict { class, ids, counts: Some(n), .. }, _) if classes[*class as usize].inline.is_some() => {
                    let v = classes[*class as usize].inline.as_ref().unwrap();
                    for (i, &n) in n.iter().enumerate() { add(&mut summary, k, Some((&v[match ids { Ids::Inline(d) => d[i] as usize, _ => i }], n as u64))) }
                }
                _ => add(&mut summary, k, None),
            }
        }
    }
    let (mut rb, mut rn) = (vec![], 0u32);
    for (g, &(s, e)) in gid.iter_mut().zip(&lines) {
        *g = if *g == u32::MAX { 0 } else { remap[*g as usize] };
        if *g == 0 {
            let l = &raw[s as usize..e as usize];
            rb.extend_from_slice(l); rb.push(b'\n'); rn += 1;
            skel.clear(); tk.clear();
            lex_any(l, &mut skel, &mut tk);
            let at = |i: usize| &l[tk[i].0 as usize..tk[i].1 as usize];
            index_values(Ty::Text, &(0..tk.len()).map(at).collect::<Vec<_>>(), &[], &mut keys);
            for (k, c) in key_cols(&skel) { add(&mut summary, k, Some((at(c), 1))) }
            match fields::time_hole(&skel).and_then(|h| h.parse(at(h.hole))) { Some(t) => times.add(t), None => times.untimed += 1 }
        }
    }
    let ngroups = groups.len();
    let order = if ngroups == 1 && rn == 0 { Blk::default() } else { out.put(&planes32(&gid)) };
    let rules = Rules { rows: lines.len() as u32, order, raw_rows: rn, rawb: out.put(&rb), classes, groups }.write();
    let rules = out.put(&rules);
    let mut keys = keys.k;
    keys.sort_unstable(); keys.dedup(); keys.shrink_to_fit();
    Encoded { bytes: out.0, rules, raw: raw.len() as u64, rows: lines.len() as u64, raw_rows: rn as u64, groups: ngroups, times, keys, summary, stats, lex: t_lex, secs: t.elapsed().as_secs_f64() }
}

/// Cuts a stream into cells of whole lines.
struct Cutter<R> { input: R, cell: usize, rest: Vec<u8>, eof: bool, open_end: bool, secs: f64 }
impl<R: Read> Cutter<R> {
    /// Fill `buf` with the next cell and return its length. A line that is longer than a cell grows the buffer.
    fn next(&mut self, buf: &mut Vec<u8>) -> Option<usize> {
        let t = Instant::now();
        let mut used = self.rest.len();
        buf.resize(buf.len().max(self.cell + 65536).max(used), 0);
        buf[..used].copy_from_slice(&self.rest);
        let mut end = 0;
        while !self.eof && end == 0 {
            while used < buf.len() {
                let n = self.input.read(&mut buf[used..]).unwrap();
                if n == 0 { self.eof = true; break }
                used += n;
            }
            end = memchr::memrchr(b'\n', &buf[..used]).map_or(0, |p| p + 1);
            if end == 0 && !self.eof { buf.resize(buf.len() * 2, 0) }
        }
        if self.eof {
            if used == 0 { return None }
            if buf[used - 1] != b'\n' {
                self.open_end = true;
                if used == buf.len() { buf.push(0) }
                buf[used] = b'\n';
                used += 1;
            }
            end = used;
        }
        self.rest.clear();
        self.rest.extend_from_slice(&buf[end..used]);
        self.secs += t.elapsed().as_secs_f64();
        Some(end)
    }
}

/// Build one immutable part from a stream of lines. Everything is synced on return, but the part
/// does not exist for readers until the manifest names it. The result does not depend on `threads`.
pub fn build(input: impl Read, dir: &Path, cell_bytes: usize, seed: u64, threads: usize, verbose: bool) -> Built {
    disk::mkdir(dir);
    let mk = |n: &str| F::create(&dir.join(n), true);
    let mut out = mk("cells.bin");
    let mut fs = Files { map: mk("map.bin"), sum: mk("summary.bin") };
    let t0 = Instant::now();
    let (mut t_lex, mut t_enc, mut t_map) = (0.0, 0.0, 0.0);
    let (mut cells, mut segs): (Vec<CellPos>, Vec<Seg>) = (vec![], vec![]);
    let (mut pend, mut npend, mut summary): (Vec<Vec<u64>>, usize, Summary) = Default::default();
    let (mut row, mut nraw, mut total, mut ngroups, mut nrules) = (0, 0, 0, 0, 0);
    let mut stats = [0u32; 5];
    let mut summed = 0;
    let mut cut = Cutter { input, cell: cell_bytes, rest: vec![], eof: false, open_end: false, secs: 0.0 };
    // Cells arrive here in order.
    let mut place = |e: Encoded| {
        let base = out.pos;
        out.write_all(&e.bytes).unwrap();
        cells.push(CellPos { base, rules: e.rules, raw: e.raw, times: Some(e.times) });
        (total, row, nraw, ngroups, nrules) = (total + e.raw, row + e.rows, nraw + e.raw_rows, ngroups + e.groups, nrules + e.rules.len as u64);
        stats.iter_mut().zip(e.stats).for_each(|(a, b)| *a += b);
        t_lex += e.lex;
        t_enc += e.secs;
        let t = Instant::now();
        npend += e.keys.len();
        pend.push(e.keys);
        for (k, m) in e.summary { match m { None => add(&mut summary, &k, None), Some(m) => for (v, n) in m { add(&mut summary, &k, Some((&v, n))) } } }
        if npend >= MAP_KEYS && pend.len() % 8 == 0 { flush_map(&mut pend, &mut npend, cells.len(), &mut segs, &mut fs) }
        if cells.len() % SUMMARY_CELLS == 0 { flush_summary(&mut summary, cells.len(), &mut fs.sum); summed = cells.len() }
        t_map += t.elapsed().as_secs_f64();
    };
    let mut first = vec![];
    if let Some(n) = cut.next(&mut first) {
        if threads <= 1 || cut.eof {
            // A single cell needs no thread.
            let mut n = Some(n);
            while let Some(k) = n { place(encode_cell(&first[..k], seed)); n = if cut.eof && cut.rest.is_empty() { None } else { cut.next(&mut first) } }
        } else {
            std::thread::scope(|s| {
                type Job = (usize, Vec<u8>, usize);
                let (tx, rx) = mpsc::channel::<Job>();
                let (rx, (dtx, drx)) = (Arc::new(Mutex::new(rx)), mpsc::channel::<(usize, Vec<u8>, std::thread::Result<Encoded>)>());
                for _ in 0..threads {
                    let (rx, dtx) = (rx.clone(), dtx.clone());
                    s.spawn(move || loop {
                        let Ok((i, buf, n)) = ({ let r = rx.lock().unwrap(); r.recv() }) else { return };
                        let e = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| encode_cell(&buf[..n], seed)));
                        if dtx.send((i, buf, e)).is_err() { return }
                    });
                }
                tx.send((0, first, n)).unwrap();
                // At most `threads` cells are in memory, waiting or being worked on.
                let (mut sent, mut placed, mut more, mut spare, mut done) = (1, 0, true, vec![], BTreeMap::new());
                loop {
                    while more && sent - placed < threads {
                        let mut b = spare.pop().unwrap_or_default();
                        match if cut.eof && cut.rest.is_empty() { None } else { cut.next(&mut b) } { Some(n) => { tx.send((sent, b, n)).unwrap(); sent += 1 } None => more = false }
                    }
                    if placed == sent { break }
                    let (i, b, e) = drx.recv().unwrap();
                    spare.push(b);
                    done.insert(i, e.unwrap_or_else(|p| { std::panic::resume_unwind(p) }));
                    while let Some(e) = done.remove(&placed) { place(e); placed += 1 }
                }
                drop(tx);
            });
        }
    }
    let open_end = cut.open_end;
    total -= open_end as u64;
    // The input can end exactly at a cell boundary, so the final flush must not depend on a last cell.
    let t = Instant::now();
    flush_map(&mut pend, &mut npend, cells.len(), &mut segs, &mut fs);
    if summed < cells.len() { flush_summary(&mut summary, cells.len(), &mut fs.sum) }
    t_map += t.elapsed().as_secs_f64();
    let mut df = mk("dir.bin");
    df.write_all(&write_dir(open_end, seed, &cells, &segs)).unwrap();
    let t = Instant::now();
    let files: Vec<_> = [("cells.bin", out), ("map.bin", fs.map), ("summary.bin", fs.sum), ("dir.bin", df)]
        .into_iter().map(|(n, f)| { let (z, h) = f.finish(); (n.to_string(), z, h) }).collect();
    disk::sync_dir(dir);
    let t_sync = t.elapsed().as_secs_f64();
    let secs = t0.elapsed().as_secs_f64();
    if verbose {
        println!("raw={total} rows={row} cells={} skeletons/cell={:.1} raw_fallback_rows={nraw}", cells.len(), ngroups as f64 / cells.len().max(1) as f64);
        print!("size:");
        files.iter().for_each(|(n, z, _)| print!(" {n}={z}"));
        println!(" (rules inside cells={nrules}) total={}", files.iter().map(|f| f.1).sum::<u64>());
        println!("columns: const={} time_rel={} plain={} dependent={} dict={}", stats[0], stats[1], stats[2], stats[3], stats[4]);
        println!("time: read={:.2}s lex={t_lex:.2}s encode={t_enc:.2}s map={t_map:.2}s sync={t_sync:.2}s total={secs:.2}s => {:.0} MB/s, threads={threads}", cut.secs, total as f64 / 1e6 / secs);
    }
    Built { raw: total, rows: row, open_end, files }
}

fn write_dir(open_end: bool, seed: u64, cells: &[CellPos], segs: &[Seg]) -> Vec<u8> {
    // 2: every filter says how its words were hashed.
    let mut d = vec![open_end as u8 | 2];
    put_var(&mut d, seed);
    put_var(&mut d, cells.len() as u64);
    let mut prev = 0;
    for c in cells {
        [c.base - prev, c.rules.off, c.rules.len as u64, c.rules.raw as u64, c.rules.sum as u64].iter().for_each(|&x| put_var(&mut d, x));
        prev = c.base;
    }
    put_var(&mut d, segs.len() as u64);
    for s in segs {
        [s.m, s.off, s.words as u64, s.runs.len() as u64].iter().for_each(|&x| put_var(&mut d, x));
        s.runs.iter().for_each(|r| { put_var(&mut d, r.0); put_var(&mut d, r.1) });
    }
    // Optional last section, so parts with and without it can be read by the same code.
    if cells.iter().all(|c| c.raw > 0) {
        cells.iter().for_each(|c| put_var(&mut d, c.raw));
        // Readers that know only the sizes ignore what follows.
        put_var(&mut d, fields::TIME_RULE);
        for c in cells {
            match c.times {
                None => d.push(0),
                Some(t) if t.min > t.max => { d.push(1); put_var(&mut d, t.untimed) }
                Some(t) => { d.push(2); put_var(&mut d, t.untimed); put_var(&mut d, zig(t.min)); put_var(&mut d, (t.max - t.min) as u64) }
            }
        }
    }
    d
}

/// A run of cells whose filters share one bit-sliced table of `m` rows.
/// `words`: it holds the lower-case `lexer::words`. Filters of earlier builds hold `lexer::pieces` as they were written.
#[derive(Clone)]
pub struct Seg { runs: Vec<(u64, u64)>, m: u64, off: u64, words: bool }
impl Seg {
    fn cells(&self) -> u64 { self.runs.iter().map(|r| r.1).sum() }
    fn width(&self) -> u64 { self.cells().div_ceil(8) }
}
/// Filter sizes come from a fixed ladder (steps of 2^(1/8)), so tables from different parts can be
/// joined column by column without hashing any key again.
fn rows_for(bits: u64) -> u64 {
    let mut m = 1024f64;
    while (m as u64) < bits { m *= 2f64.powf(0.125) }
    m as u64
}
/// Bit-sliced filter for the pending cells: one row per bit position.
fn flush_map(pend: &mut Vec<Vec<u64>>, npend: &mut usize, ncells: usize, segs: &mut Vec<Seg>, fs: &mut Files) {
    if pend.is_empty() { return }
    let m = rows_for(pend.iter().map(|k| k.len()).max().unwrap() as u64 * BITS_PER_KEY);
    let w = pend.len().div_ceil(8);
    let mut f = vec![0u8; m as usize * w];
    for (c, ks) in pend.iter().enumerate() {
        for &k in ks { for b in probe(k, m) { f[b as usize * w + c / 8] |= 1 << (c % 8) } }
    }
    segs.push(Seg { runs: vec![((ncells - pend.len()) as u64, pend.len() as u64)], m, off: fs.map.pos, words: true });
    fs.map.write_all(&disk::to_pages(&f)).unwrap();
    pend.clear();
    *npend = 0;
}
fn flush_summary(s: &mut Summary, upto: usize, f: &mut F) {
    let mut o = vec![];
    put_var(&mut o, upto as u64);
    put_var(&mut o, s.len() as u64);
    for (k, m) in std::mem::take(s) {
        put_bytes(&mut o, &k);
        match m { None => put_var(&mut o, 0), Some(m) => { put_var(&mut o, m.len() as u64 + 1); for (v, n) in m { put_bytes(&mut o, &v); put_var(&mut o, n) } } }
    }
    let z = pack(&o);
    let mut h = vec![];
    put_var(&mut h, o.len() as u64);
    put_bytes(&mut h, &z);
    f.write_all(&h).unwrap();
}

// ---------------------------------------------------------------- reading

type Codes = FxHashMap<usize, Rc<Vec<u32>>>;
/// The directory of an open part. Shared between threads.
pub struct Core { pub name: String, f: File, map: File, small: Vec<(&'static str, File)>, cells: Vec<CellPos>, segs: Vec<Seg>, open_end: bool, seed: u64, files: Vec<(String, u64, [u8; 32])> }
/// A reader of a part, for one thread.
pub struct Store { core: Arc<Core>, pub bytes: C<u64>, pub reads: C<u64>, base: C<u64>, cache: RefCell<FxHashMap<u64, Rc<Vec<u8>>>> }
impl std::ops::Deref for Store { type Target = Core; fn deref(&self) -> &Core { &self.core } }
impl Store {
    pub fn core(&self) -> Arc<Core> { self.core.clone() }
    /// Another reader of an open part, without reading anything again.
    pub fn reader(core: Arc<Core>) -> Store { Store { core, bytes: C::new(0), reads: C::new(0), base: C::new(0), cache: Default::default() } }
    /// Read a small metadata file in full and check it against the manifest.
    fn whole(&self, n: &str) -> Vec<u8> {
        let mut b = vec![];
        let f = &self.small.iter().find(|f| f.0 == n).unwrap().1;
        if let Err(e) = f.metadata().and_then(|m| { b.resize(m.len() as usize, 0); f.read_exact_at(&mut b, 0) }) { corrupt(format!("{}/{n}: {e}", self.name)) }
        self.bytes.set(self.bytes.get() + b.len() as u64);
        self.reads.set(self.reads.get() + 1);
        let want = self.files.iter().find(|f| f.0 == n).map(|f| f.2);
        if want != Some(sha256(&b)) { corrupt(format!("{}/{n}: checksum mismatch", self.name)) }
        b
    }
    /// Unwinds with `Corrupt` if the part's directory is damaged or a file is missing.
    pub fn open(dir: &Path, files: &[(String, u64, [u8; 32])]) -> Store {
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let o = |n: &str| File::open(dir.join(n)).unwrap_or_else(|e| corrupt(format!("{name}/{n}: {e}")));
        // Open everything now: a merge may delete this part while we are still reading it.
        let (f, map) = (o("cells.bin"), o("map.bin"));
        let small = ["dir.bin", "summary.bin"].map(|n| (n, o(n))).into();
        let mut s = Store::reader(Arc::new(Core { name, f, map, small, cells: vec![], segs: vec![], open_end: false, seed: 0, files: files.to_vec() }));
        let b = s.whole("dir.bin");
        let c = Arc::get_mut(&mut s.core).unwrap();
        let p = &mut 1;
        let mut base = 0;
        c.open_end = b[0] & 1 == 1;
        c.seed = get_var(&b, p);
        c.cells = (0..get_var(&b, p)).map(|_| { base += get_var(&b, p); CellPos { base, rules: Blk { off: get_var(&b, p), len: get_var(&b, p) as u32, raw: get_var(&b, p) as u32, sum: get_var(&b, p) as u32 }, raw: 0, times: None } }).collect();
        c.segs = (0..get_var(&b, p)).map(|_| { let (m, off, words, n) = (get_var(&b, p), get_var(&b, p), b[0] & 2 > 0 && get_var(&b, p) == 1, get_var(&b, p)); Seg { m, off, words, runs: (0..n).map(|_| (get_var(&b, p), get_var(&b, p))).collect() } }).collect();
        if *p < b.len() { c.cells.iter_mut().for_each(|c| c.raw = get_var(&b, p)) }
        if *p < b.len() && get_var(&b, p) == fields::TIME_RULE {
            for c in &mut c.cells {
                *p += 1;
                c.times = match b[*p - 1] {
                    0 => None,
                    1 => Some(Times { untimed: get_var(&b, p), ..Times::none() }),
                    _ => { let (untimed, min) = (get_var(&b, p), unzig(get_var(&b, p))); Some(Times { min, max: min + get_var(&b, p) as i64, untimed }) }
                };
            }
        }
        // A cell outside every filter would be invisible to searches.
        let mut runs: Vec<(u64, u64)> = s.segs.iter().flat_map(|g| g.runs.iter().copied()).collect();
        runs.sort_unstable();
        if runs.iter().try_fold(0, |at, r| (r.0 == at).then_some(at + r.1)) != Some(s.cells.len() as u64) { corrupt(format!("{}: filters do not cover every cell", s.name)) }
        s
    }
    fn at(&self, f: &File, off: u64, n: usize) -> Vec<u8> {
        let mut b = vec![0; n];
        if let Err(e) = f.read_exact_at(&mut b, off) { corrupt(format!("{}: read at {off}: {e}", self.name)) }
        self.bytes.set(self.bytes.get() + n as u64);
        self.reads.set(self.reads.get() + 1);
        b
    }
    /// Read `n` bytes at logical offset `at` of a paged region that starts at `base` and holds `total` bytes.
    fn paged(&self, f: &File, base: u64, total: u64, at: u64, n: usize) -> Vec<u8> {
        let (a, b) = (at as usize / disk::PAGE, (at as usize + n).div_ceil(disk::PAGE));
        let from = a as u64 * (disk::PAGE as u64 + 4);
        let to = (b as u64 * (disk::PAGE as u64 + 4)).min(disk::paged_len(total));
        let raw = self.at(f, base + from, (to - from) as usize);
        let d = disk::from_pages(&raw, a).unwrap_or_else(|| corrupt(format!("{}: page {a} at {base}: checksum mismatch", self.name)));
        let s = at as usize - a * disk::PAGE;
        d[s..s + n].to_vec()
    }
    /// Load a cell's rules and make it the current cell for block reads.
    fn enter(&self, i: usize) -> Rules {
        let c = &self.cells[i];
        self.cache.borrow_mut().clear();
        self.base.set(c.base);
        Rules::read(&self.blk(c.rules))
    }
    /// Read, verify and decompress a block. The cache lives for one cell, so nothing is read twice.
    fn blk(&self, b: Blk) -> Rc<Vec<u8>> {
        if b.raw == 0 { return Default::default() }
        if let Some(v) = self.cache.borrow().get(&b.off) { return v.clone() }
        let v = Rc::new(if b.len > b.raw { self.paged(&self.f, self.base.get() + b.off, b.raw as u64, 0, b.raw as usize) } else {
            let z = self.at(&self.f, self.base.get() + b.off, b.len as usize);
            if disk::sum(&z) != b.sum { corrupt(format!("{}: block at {}: checksum mismatch", self.name, self.base.get() + b.off)) }
            unpack(z, b.raw as usize)
        });
        self.cache.borrow_mut().insert(b.off, v.clone());
        v
    }
    fn plain(&self, r: &PlainRef) -> Strs { decode_plain(r.ty, r.param, &self.blk(r.blk), r.n as usize) }
    fn plain_rows(&self, r: &PlainRef, rows: &[u32]) -> Strs {
        if let Some(w) = fixed_width(r.ty, r.param) {
            // Incompressible ids are stored in pages: fetch just the rows we need.
            if r.blk.len > r.blk.raw && rows.len() <= 64 && !self.cache.borrow().contains_key(&r.blk.off) {
                let b: Vec<u8> = rows.iter().flat_map(|&i| self.paged(&self.f, self.base.get() + r.blk.off, r.blk.raw as u64, i as u64 * w as u64, w)).collect();
                return decode_plain(r.ty, r.param, &b, rows.len());
            }
        }
        decode_rows(r.ty, r.param, &self.blk(r.blk), r.n as usize, rows)
    }
    fn class_rows(&self, c: &Class, rows: &[u32]) -> Strs {
        match &c.inline {
            Some(v) => { let mut s = Strs::new(); for &r in rows { s.buf.extend_from_slice(&v[r as usize]); s.end() } s }
            None => self.plain_rows(&c.vals, rows),
        }
    }
    fn ids(&self, d: &Dict) -> Option<Vec<u32>> {
        match &d.ids { Ids::Same => None, Ids::Inline(v) => Some(v.clone()), Ids::Block(b) => Some(unplanes32(&self.blk(*b), d.n as usize)) }
    }
    fn codes(&self, g: &Group, c: usize, cache: &mut Codes) -> Rc<Vec<u32>> {
        if let Some(v) = cache.get(&c) { return v.clone() }
        let Col::Dict(_, how) = &g.cols[c] else { unreachable!() };
        let v = match how {
            How::Codes(b) => unplanes32(&self.blk(*b), g.rows as usize),
            How::Dep { src, map, nexc, exc } => {
                let s = self.codes(g, *src as usize, cache);
                let Col::Dict(a, _) = &g.cols[*src as usize] else { unreachable!() };
                let m = unplanes32(&self.blk(*map), a.n as usize);
                let mut v: Vec<u32> = s.iter().map(|&x| m[x as usize]).collect();
                let e = self.blk(*exc);
                let (mut p, mut r) = (0, 0i64);
                let rows: Vec<i64> = (0..*nexc).map(|_| { r += unzig(get_var(&e, &mut p)); r }).collect();
                for r in rows { v[r as usize] = get_var(&e, &mut p) as u32 }
                v
            }
        };
        let v = Rc::new(v);
        cache.insert(c, v.clone());
        v
    }
    /// The codes of some rows, without decoding the others.
    fn codes_at(&self, g: &Group, c: usize, rows: &[u32], cache: &mut Codes) -> Vec<u32> {
        if rows.len() * 8 > g.rows as usize || cache.contains_key(&c) || !rows.windows(2).all(|w| w[0] < w[1]) {
            let k = self.codes(g, c, cache);
            return rows.iter().map(|&r| k[r as usize]).collect();
        }
        let Col::Dict(_, how) = &g.cols[c] else { unreachable!() };
        match how {
            How::Codes(b) => pick32(&self.blk(*b), g.rows as usize, rows),
            How::Dep { src, map, nexc, exc } => {
                let s = self.codes_at(g, *src as usize, rows, cache);
                let Col::Dict(a, _) = &g.cols[*src as usize] else { unreachable!() };
                let mut v = pick32(&self.blk(*map), a.n as usize, &s);
                let e = self.blk(*exc);
                let (mut p, mut r, mut i) = (0, 0i64, 0);
                // (place in the list of exceptions, place in `v`)
                let mut hit = vec![];
                for x in 0..*nexc {
                    r += unzig(get_var(&e, &mut p));
                    while i < rows.len() && (rows[i] as i64) < r { i += 1 }
                    if i < rows.len() && rows[i] as i64 == r { hit.push((x, i)) }
                }
                let mut at = 0;
                for (x, i) in hit {
                    while at < x { get_var(&e, &mut p); at += 1 }
                    v[i] = get_var(&e, &mut p) as u32;
                    at += 1;
                }
                v
            }
        }
    }

    /// Rebuild the given rows of a group (None = all) as complete lines.
    fn rebuild(&self, cl: &[Class], g: &Group, rows: Option<&[u32]>, cache: &mut Codes) -> Strs {
        enum V<'a> { One(&'a [u8]), Rows(Strs), Coded(Strs, Rc<Vec<u32>>) }
        let n = g.rows as usize;
        let cols: Vec<V> = (0..g.cols.len()).map(|c| match (&g.cols[c], rows) {
            (Col::Const(v), _) => V::One(v),
            (Col::Plain(r), Some(w)) => V::Rows(self.plain_rows(r, w)),
            (Col::Plain(r), None) => V::Rows(self.plain(r)),
            (k @ Col::TimeRel { .. }, _) => {
                let t = self.time_rel(g, k, rows.map_or(n, until));
                let mut s = Strs::new();
                let mut put = |i: usize| { put_int(t[i], &mut s.buf); s.end() };
                match rows { Some(w) => w.iter().for_each(|&i| put(i as usize)), None => (0..n).for_each(&mut put) }
                V::Rows(s)
            }
            (Col::Dict(d, _), _) => {
                let cls = &cl[d.class as usize];
                match rows {
                    Some(w) => {
                        let k = self.codes_at(g, c, w, cache);
                        V::Rows(self.class_rows(cls, &match &d.ids { Ids::Same => k, Ids::Inline(v) => k.iter().map(|&x| v[x as usize]).collect(), Ids::Block(b) => pick32(&self.blk(*b), d.n as usize, &k) }))
                    }
                    None => V::Coded(self.class_rows(cls, &self.ids(d).unwrap_or_else(|| (0..d.n).collect())), self.codes(g, c, cache)),
                }
            }
        }).collect();
        let lits: Vec<&[u8]> = g.skel.split(|&c| c == HOLE).collect();
        let mut o = Strs::new();
        let one = |r: usize| {
            for (i, l) in lits.iter().enumerate() {
                o.buf.extend_from_slice(l);
                if let Some(c) = cols.get(i) {
                    o.buf.extend_from_slice(match c { V::One(v) => v, V::Rows(s) => s.get(r), V::Coded(s, k) => s.get(k[r] as usize) });
                }
            }
            o.end();
        };
        // Selected rows were already gathered in output order.
        match rows { Some(r) => (0..r.len()).for_each(one), None => (0..n).for_each(one) }
        o
    }

    /// Rebuild the original bytes. Damaged cells are skipped and reported.
    pub fn decode_all(&self, mut sink: impl FnMut(&[u8])) -> Vec<String> {
        let mut bad = vec![];
        let mut buf = vec![];
        for ci in 0..self.cells.len() {
            match self.decode_cell(ci, &mut buf) {
                Ok(()) => { if self.open_end && ci + 1 == self.cells.len() { buf.pop(); } sink(&buf) }
                Err(e) => bad.push(e),
            }
        }
        bad
    }
    pub fn cell_count(&self) -> usize { self.cells.len() }
    /// Bytes of log in a cell, final newline included. None: written before sizes were recorded.
    pub fn cell_raw(&self, ci: usize) -> Option<u64> { Some(self.cells[ci].raw).filter(|&n| n > 0) }
    /// Rebuild one cell as complete lines. A missing final newline of the log is always added here.
    pub fn decode_cell(&self, ci: usize, buf: &mut Vec<u8>) -> Result<(), String> {
        guard(|| {
            let c = self.enter(ci);
            let order = if c.order.raw == 0 { vec![1; c.rows as usize] } else { unplanes(&self.blk(c.order), c.rows as usize) };
            let raw = self.blk(c.rawb);
            let mut rl = raw.split(|&b| b == b'\n');
            let gs: Vec<Strs> = c.groups.iter().map(|g| self.rebuild(&c.classes, g, None, &mut Default::default())).collect();
            let mut at = vec![0; gs.len()];
            buf.clear();
            for g in order {
                if g == 0 { buf.extend_from_slice(rl.next().unwrap()) } else {
                    let g = g as usize - 1;
                    buf.extend_from_slice(gs[g].get(at[g]));
                    at[g] += 1;
                }
                buf.push(b'\n');
            }
        }).map_err(|e| format!("cell {ci} of {e}"))
    }

    /// Cells that may contain every one of `toks`, in upper or lower case. `old`: what to look for in filters of earlier
    /// builds, spelled as in the log; they do not know words next to a backslash. Nothing to look for: every cell.
    pub fn candidates(&self, toks: &[&[u8]], old: &[&[u8]]) -> Vec<usize> {
        let mut new = vec![];
        for t in toks {
            // Not `words`: what looks like an escape here may not be one in the log.
            for p in t.split(|&c| is_edge(c)).filter(|p| !p.is_empty()) {
                let p = p.to_ascii_lowercase();
                if indexed(&p) && !of_time(&p) { new.push(xxh3_64_with_seed(&p, self.seed)) }
            }
        }
        let old: Vec<u64> = old.iter().filter(|t| indexed(t)).map(|t| xxh3_64_with_seed(t, self.seed)).collect();
        let mut v = vec![];
        for s in &self.segs {
            let w = s.width();
            let hs = if s.words { &new } else { &old };
            // A damaged filter must never hide a match: fall back to scanning the segment.
            let bits = guard(|| {
                let mut bits = vec![255u8; w as usize];
                for b in hs.iter().flat_map(|&h| probe(h, s.m)) {
                    let r = self.paged(&self.map, s.off, s.m * w, b * w, w as usize);
                    bits.iter_mut().zip(&r).for_each(|(x, y)| *x &= y);
                    if bits.iter().all(|&x| x == 0) { break }
                }
                bits
            }).unwrap_or_else(|_| vec![255; w as usize]);
            let ids = s.runs.iter().flat_map(|r| r.0..r.0 + r.1);
            v.extend(ids.enumerate().filter(|(c, _)| bits[c / 8] >> (c % 8) & 1 == 1).map(|(_, id)| id as usize));
        }
        v.sort_unstable();
        v
    }

    /// Lines that hold `q` as words, plus the number of candidate cells and any damage.
    pub fn find(&self, q: &Query) -> (Vec<Vec<u8>>, usize, Vec<String>) {
        let mut out = vec![];
        let (n, bad) = self.find_between(q, 0, u64::MAX, |l| out.extend(l));
        (out, n, bad)
    }
    /// `find_between` without an end.
    pub fn find_from(&self, q: &Query, from: u64, each: impl FnMut(Vec<Vec<u8>>)) -> (usize, Vec<String>) { self.find_between(q, from, u64::MAX, each) }
    /// Like `find`, handing out the lines of one cell at a time, so that a common text does not need memory for
    /// every line that contains it. Cells that end at or before offset `from` of this part are skipped, and so are
    /// those that begin at or behind `to`. Returns the number of cells opened, and what was damaged.
    pub fn find_between(&self, q: &Query, from: u64, to: u64, each: impl FnMut(Vec<Vec<u8>>)) -> (usize, Vec<String>) { self.find_when(q, from, to, None, each) }
    /// `find_between`, without the cells that hold no line of this time (milliseconds, both ends included). The other cells
    /// are searched completely, so lines of other times are handed out as well. Times are those of `fields::time_hole`;
    /// cells with a line that has none are always searched.
    pub fn find_when(&self, q: &Query, from: u64, to: u64, when: Option<(i64, i64)>, mut each: impl FnMut(Vec<Vec<u8>>)) -> (usize, Vec<String>) {
        // Nothing but delimiters, as in `Db::find`.
        if q.is_empty() { return (0, vec![]) }
        let mut cand = self.candidates(&q.parts(), &q.parts());
        if from > 0 || to < u64::MAX {
            // Parts written by older versions do not record cell sizes. Then there is nothing to skip by.
            let (mut at, mut first, mut end) = (0, 0, self.cell_count());
            for i in 0..end {
                if at >= to { end = i; break }
                let Some(n) = self.cell_raw(i) else { break };
                at += n;
                if at <= from { first = i + 1 }
            }
            cand.retain(|&ci| ci >= first && ci < end);
        }
        if let Some((a, b)) = when { cand.retain(|&ci| self.cell_times(ci).is_none_or(|t| t.untimed > 0 || t.max >= a && t.min <= b)) }
        let mut bad = vec![];
        for &ci in &cand {
            let mut out = vec![];
            match guard(|| self.find_cell(ci, q, &mut out)) { Ok(()) => each(out), Err(e) => bad.push(format!("cell {ci} of {e}")) }
        }
        (cand.len(), bad)
    }
    /// Matching lines of one cell, in the order in which they arrived.
    fn find_cell(&self, ci: usize, q: &Query, out: &mut Vec<Vec<u8>>) {
        let c = self.enter(ci);
        // (group as in `order`, row within the group, line)
        let mut found: Vec<(u64, u32, Vec<u8>)> = vec![];
        let entry = self.entries(&c, &q.needle);
        for (gi, g) in c.groups.iter().enumerate() {
            let mut cache = Default::default();
            let hit = self.group_hits(g, &q.needle, &entry, &mut cache);
            if !hit.is_empty() {
                let s = self.rebuild(&c.classes, g, Some(&hit), &mut cache);
                found.extend(hit.iter().enumerate().map(|(i, &row)| (row, s.get(i))).filter(|(_, l)| q.confirm(l)).map(|(row, l)| (gi as u64 + 1, row, l.to_vec())));
            }
        }
        if c.raw_rows > 0 { found.extend(self.blk(c.rawb).split(|&b| b == b'\n').zip(0..).filter(|(l, _)| q.line(l)).map(|(l, row)| (0, row, l.to_vec()))) }
        // Lines of one group are in order already. Only a mixture needs the order of the whole cell.
        if found.first().is_some_and(|f| found.iter().any(|x| x.0 != f.0)) {
            let mut next = vec![0u32; c.groups.len() + 1];
            let mut at: FxHashMap<(u64, u32), usize> = Default::default();
            let want: rustc_hash::FxHashSet<(u64, u32)> = found.iter().map(|f| (f.0, f.1)).collect();
            for (i, g) in unplanes(&self.blk(c.order), c.rows as usize).into_iter().enumerate() {
                let k = (g, next[g as usize]);
                next[g as usize] += 1;
                if want.contains(&k) { at.insert(k, i); }
            }
            found.sort_by_key(|f| at[&(f.0, f.1)]);
        }
        out.extend(found.into_iter().map(|f| f.2));
    }
    /// Entries of each shared dictionary that hold the text. Each is searched once, however many columns use it.
    fn entries(&self, c: &Rules, nd: &Needle) -> Vec<Vec<u32>> {
        c.classes.iter().map(|k| match &k.inline {
            Some(v) => (0..v.len() as u32).filter(|&i| nd.word.within(&v[i as usize])).collect(),
            None if nd.possible(k.vals.ty, k.vals.param) => nd.search(k.vals.ty, k.vals.param, &self.blk(k.vals.blk), k.vals.n as usize, false),
            None => vec![],
        }).collect()
    }
    /// Rows of a group with a value that holds the text, in order.
    fn group_hits(&self, g: &Group, nd: &Needle, entry: &[Vec<u32>], cache: &mut Codes) -> Vec<u32> {
        let mut hit: Vec<u32> = vec![];
        for (i, k) in g.cols.iter().enumerate() {
            match k {
                Col::Const(v) => if nd.word.within(v) { return (0..g.rows).collect() },
                Col::Plain(r) => if nd.possible(r.ty, r.param) { hit.extend(nd.search(r.ty, r.param, &self.blk(r.blk), r.n as usize, false)) },
                Col::TimeRel { .. } => if let Some(x) = parse_int(&nd.text) {
                    hit.extend(self.time_rel(g, k, g.rows as usize).into_iter().enumerate().filter(|&(_, t)| t == x as i64).map(|(i, _)| i as u32));
                },
                Col::Dict(d, _) => {
                    let e = &entry[d.class as usize];
                    if e.is_empty() { continue }
                    let ids = self.ids(d);
                    let mut on = vec![false; d.n as usize];
                    let mut any = false;
                    for (x, o) in on.iter_mut().enumerate() { *o = e.binary_search(&ids.as_ref().map_or(x as u32, |v| v[x])).is_ok(); any |= *o }
                    if any { hit.extend(self.codes(g, i, cache).iter().enumerate().filter(|(_, &x)| on[x as usize]).map(|(r, _)| r as u32)) }
                }
            }
        }
        hit.sort_unstable();
        hit.dedup();
        hit
    }
    fn time_rel(&self, g: &Group, c: &Col, n: usize) -> Vec<i64> {
        let Col::TimeRel { src, blk } = c else { unreachable!() };
        let Col::Plain(r) = &g.cols[*src as usize] else { unreachable!() };
        undelta(&self.blk(r.blk), n).iter().zip(undelta(&self.blk(*blk), n)).map(|(t, d)| t + d).collect()
    }

    /// Count rows where JSON `key` == `val`. Returns (count, cells that had to be opened).
    pub fn count(&self, key: &str, val: &[u8]) -> (u64, usize, Vec<String>) {
        let (mut p, mut n, mut from, mut opened, mut bad) = (0, 0u64, 0, 0, vec![]);
        let mut cell = |ci: usize, n: &mut u64| match guard(|| self.count_cell(ci, key, val)) { Ok(x) => *n += x, Err(e) => bad.push(format!("cell {ci} of {e}")) };
        // Without a usable summary, count from the cells themselves.
        let Ok(b) = guard(|| self.whole("summary.bin")) else {
            (0..self.cells.len()).for_each(|c| cell(c, &mut n));
            return (n, self.cells.len(), bad);
        };
        while p < b.len() {
            let raw = get_var(&b, &mut p) as usize;
            let s = unpack(get_bytes(&b, &mut p).to_vec(), raw);
            let q = &mut 0;
            let upto = get_var(&s, q) as usize;
            let mut scan = false;
            for _ in 0..get_var(&s, q) {
                let hit = get_bytes(&s, q) == key.as_bytes();
                match get_var(&s, q) { 0 => scan |= hit, k => for _ in 1..k { let v = get_bytes(&s, q) == val; let c = get_var(&s, q); if hit && v { n += c } } }
            }
            if scan { for ci in from..upto { opened += 1; cell(ci, &mut n) } }
            from = upto;
        }
        for ci in from..self.cells.len() { opened += 1; cell(ci, &mut n) }
        (n, opened, bad)
    }
    fn count_cell(&self, ci: usize, key: &str, val: &[u8]) -> u64 {
        let c = self.enter(ci);
        let mut n = 0;
        for g in &c.groups {
            let Some(k) = key_col(&g.skel, key) else { continue };
            n += match &g.cols[k] {
                Col::Const(v) => if v == val { g.rows as u64 } else { 0 },
                Col::Plain(r) => Needle::new(val).possible(r.ty, r.param).then(|| Needle::new(val).search(r.ty, r.param, &self.blk(r.blk), r.n as usize, true).len() as u64).unwrap_or(0),
                Col::TimeRel { .. } => { let s = self.rebuild(&c.classes, g, None, &mut Default::default()); (0..s.len()).filter(|&i| { let (mut a, mut t) = (vec![], vec![]); lex(s.get(i), &mut a, &mut t); &s.get(i)[t[k].0 as usize..t[k].1 as usize] == val }).count() as u64 }
                Col::Dict(d, _) => {
                    let v = self.class_rows(&c.classes[d.class as usize], &self.ids(d).unwrap_or_else(|| (0..d.n).collect()));
                    match (0..v.len()).find(|&i| v.get(i) == val) {
                        None => 0,
                        Some(x) => match &d.counts { Some(m) => m[x] as u64, None => self.codes(g, k, &mut Default::default()).iter().filter(|&&y| y == x as u32).count() as u64 },
                    }
                }
            };
        }
        if c.raw_rows > 0 {
            for l in self.blk(c.rawb).split(|&b| b == b'\n') {
                let (mut s, mut t) = (vec![], vec![]);
                lex_any(l, &mut s, &mut t);
                if key_col(&s, key).is_some_and(|k| &l[t[k].0 as usize..t[k].1 as usize] == val) { n += 1 }
            }
        }
        n
    }

    pub fn ends_open(&self) -> bool { self.open_end }
    pub fn cell_times(&self, ci: usize) -> Option<Times> { self.cells[ci].times }
    pub fn view(&self, ci: usize) -> View<'_> { let r = self.enter(ci); View { st: self, codes: r.groups.iter().map(|_| Default::default()).collect(), r } }
}

/// A column of a group, as stored. `Class`: every row refers to an entry of a dictionary of the cell.
pub enum Data { Const(Vec<u8>), Class(u16), Int(Vec<i64>), Time(Vec<i64>), Str(Strs) }
/// One cell, opened for the search engine. Groups hold the lines that share a skeleton;
/// `raw` holds the lines that fit no group.
pub struct View<'a> { st: &'a Store, r: Rules, codes: Vec<RefCell<Codes>> }
impl View<'_> {
    pub fn groups(&self) -> usize { self.r.groups.len() }
    pub fn rows(&self, g: usize) -> usize { self.r.groups[g].rows as usize }
    pub fn skel(&self, g: usize) -> &[u8] { &self.r.groups[g].skel }
    pub fn raw(&self) -> Option<Rc<Vec<u8>>> { (self.r.raw_rows > 0).then(|| self.st.blk(self.r.rawb)) }
    /// For every line of the cell: 0 = next raw line, g + 1 = next row of group g.
    pub fn order(&self) -> Vec<u32> { if self.r.order.raw == 0 { vec![1; self.r.rows as usize] } else { unplanes32(&self.st.blk(self.r.order), self.r.rows as usize) } }
    pub fn col(&self, g: usize, c: usize) -> Data {
        let g = &self.r.groups[g];
        match &g.cols[c] {
            Col::Const(v) => Data::Const(v.clone()),
            Col::Dict(d, _) => Data::Class(d.class),
            k @ Col::TimeRel { .. } => Data::Int(self.st.time_rel(g, k, g.rows as usize)),
            Col::Plain(r) => self.plain(r),
        }
    }
    fn plain(&self, r: &PlainRef) -> Data {
        let n = r.n as usize;
        match r.ty {
            Ty::Time => Data::Time(undelta(&self.st.blk(r.blk), n)),
            Ty::IntDelta => Data::Int(undelta(&self.st.blk(r.blk), n)),
            Ty::IntPlane => Data::Int(unplanes(&self.st.blk(r.blk), n).into_iter().map(|x| x as i64).collect()),
            _ => Data::Str(self.st.plain(r)),
        }
    }
    /// All entries of dictionary `k`.
    pub fn class(&self, k: u16) -> Data {
        let c = &self.r.classes[k as usize];
        match &c.inline { Some(v) => { let mut s = Strs::new(); for x in v { s.buf.extend_from_slice(x); s.end() } Data::Str(s) } None => self.plain(&c.vals) }
    }
    /// Entries of the shared dictionary that column `c` uses, with their number of rows if the rules hold it.
    pub fn used(&self, g: usize, c: usize) -> (Vec<u32>, Option<&[u32]>) {
        let Col::Dict(d, _) = &self.r.groups[g].cols[c] else { unreachable!() };
        (self.st.ids(d).unwrap_or_else(|| (0..d.n).collect()), d.counts.as_deref())
    }
    /// The dictionary entry of every row.
    pub fn codes(&self, g: usize, c: usize) -> Rc<Vec<u32>> {
        let (gr, cache) = (&self.r.groups[g], &mut *self.codes[g].borrow_mut());
        let v = self.st.codes(gr, c, cache);
        let Col::Dict(d, _) = &gr.cols[c] else { unreachable!() };
        match self.st.ids(d) { None => v, Some(ids) => Rc::new(v.iter().map(|&x| ids[x as usize]).collect()) }
    }
    /// Rows of a typed column that equal a value, compared as stored. None: the column has to be decoded.
    pub fn equal(&self, g: usize, c: usize, nd: &Needle) -> Option<Vec<u32>> {
        let Col::Plain(r) = &self.r.groups[g].cols[c] else { return None };
        if !nd.possible(r.ty, r.param) { return Some(vec![]) }
        fixed_width(r.ty, r.param).map(|_| nd.search(r.ty, r.param, &self.st.blk(r.blk), r.n as usize, true))
    }
    /// Rows of each group that match a search text.
    pub fn hits(&self, q: &Query) -> Vec<Vec<u32>> {
        let e = self.st.entries(&self.r, &q.needle);
        self.r.groups.iter().zip(&self.codes).map(|(g, k)| {
            let k = &mut *k.borrow_mut();
            let mut h = self.st.group_hits(g, &q.needle, &e, k);
            if !q.whole && !h.is_empty() {
                let s = self.st.rebuild(&self.r.classes, g, Some(&h), k);
                let mut i = 0;
                h.retain(|_| { i += 1; q.confirm(s.get(i - 1)) });
            }
            h
        }).collect()
    }
    pub fn lines(&self, g: usize, rows: Option<&[u32]>) -> Strs { self.st.rebuild(&self.r.classes, &self.r.groups[g], rows, &mut self.codes[g].borrow_mut()) }
}

/// A search text. Columns are searched for its most selective piece; if the text spans several
/// pieces, the complete line is checked afterwards.
pub struct Query { pub text: Vec<u8>, line: Term, needle: Needle, whole: bool }
impl Query {
    pub fn new(t: &[u8]) -> Query {
        // An ISO timestamp is one value although it contains ':'.
        let whole = parse_time(t).is_some() || !t.iter().any(|&c| is_delim(c));
        let best = if whole { t } else { pieces(t).max_by_key(|p| (indexed(p), p.len())).unwrap_or(b"") };
        Query { text: t.to_vec(), line: Term::new(t), needle: Needle::new(best), whole }
    }
    pub fn is_empty(&self) -> bool { self.needle.text.is_empty() }
    /// The piece that is looked for in the columns.
    pub fn best(&self) -> &[u8] { &self.needle.text }
    pub fn parts(&self) -> Vec<&[u8]> { if self.whole { vec![&self.text] } else { pieces(&self.text).collect() } }
    fn confirm(&self, l: &[u8]) -> bool { self.whole || self.line.within(l) }
    /// The same test for a line that is not in a cell.
    pub fn line(&self, l: &[u8]) -> bool {
        let mut h = false;
        if self.confirm(l) { for_tokens(l, |t| h = h || self.needle.word.within(t)) }
        h
    }
    /// Where the text occurs in `b`, as a word or not: only a line with such a place can match.
    pub fn places<'a>(&'a self, b: &'a [u8]) -> impl Iterator<Item = usize> + 'a { self.line.places(b) }
}

pub fn sha256(b: &[u8]) -> [u8; 32] { use sha2::Digest; sha2::Sha256::digest(b).into() }

/// Helpers for data that has not been sealed into a part yet.
pub fn line_key_is(l: &[u8], key: &str, val: &[u8]) -> bool {
    let (mut s, mut t) = (vec![], vec![]);
    lex_any(l, &mut s, &mut t);
    key_col(&s, key).is_some_and(|k| &l[t[k].0 as usize..t[k].1 as usize] == val)
}

// ---------------------------------------------------------------- merging

/// Streams bytes into the checksummed page format.
struct Pager<'a> { f: &'a mut F, buf: Vec<u8>, page: u32 }
impl Pager<'_> {
    fn put(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
        let n = self.buf.len() / disk::PAGE * disk::PAGE;
        if n >= 64 * disk::PAGE { self.flush(n) }
    }
    fn flush(&mut self, n: usize) {
        for p in self.buf[..n].chunks(disk::PAGE) {
            self.f.write_all(p).unwrap();
            self.f.write_all(&(disk::sum(p) ^ self.page).to_le_bytes()).unwrap();
            self.page += 1;
        }
        self.buf.drain(..n);
    }
}

/// Join adjacent parts into one. Cells are copied as they are; filters are joined bit column by bit
/// column; summaries are combined into larger segments. Memory use does not depend on
/// the size of the parts. Fails without side effects for the caller if a source is damaged.
pub fn merge(src: &[Store], dir: &Path) -> Result<Built, String> {
    guard(|| {
        disk::mkdir(dir);
        let mk = |n: &str| F::create(&dir.join(n), true);
        let (mut out, mut map, mut sum) = (mk("cells.bin"), mk("map.bin"), mk("summary.bin"));
        let (mut cells, mut first) = (vec![], vec![]);
        for s in src {
            assert!(!s.open_end || std::ptr::eq(s, &src[src.len() - 1]));
            let base = out.pos;
            first.push(cells.len() as u64);
            cells.extend(s.cells.iter().map(|c| CellPos { base: base + c.base, ..*c }));
            // Verify while copying, so that damage is not passed on under a fresh checksum.
            let (mut h, mut at, len) = (<sha2::Sha256 as sha2::Digest>::new(), 0, s.files.iter().find(|f| f.0 == "cells.bin").unwrap().1);
            while at < len {
                let b = s.at(&s.f, at, (len - at).min(1 << 20) as usize);
                sha2::Digest::update(&mut h, &b);
                out.write_all(&b).unwrap();
                at += b.len() as u64;
            }
            let got: [u8; 32] = sha2::Digest::finalize(h).into();
            if got != s.files.iter().find(|f| f.0 == "cells.bin").unwrap().2 { corrupt(format!("{}/cells.bin: checksum mismatch", s.name)) }
        }
        let mut sizes: BTreeMap<(u64, bool), Vec<(usize, &Seg)>> = BTreeMap::new();
        for (i, s) in src.iter().enumerate() { for g in &s.segs { sizes.entry((g.m, g.words)).or_default().push((i, g)) } }
        let mut segs = vec![];
        for ((m, words), gs) in sizes {
            let runs = gs.iter().flat_map(|(i, g)| g.runs.iter().map(|r| (first[*i] + r.0, r.1))).collect();
            let seg = Seg { runs, m, off: map.pos, words };
            let w = seg.width() as usize;
            let mut pg = Pager { f: &mut map, buf: vec![], page: 0 };
            let step = ((1 << 20) / w).max(1) as u64;
            let mut a = 0;
            while a < m {
                let n = step.min(m - a) as usize;
                let mut o = vec![0u8; n * w];
                let mut col = 0;
                for (i, g) in &gs {
                    let gw = g.width() as usize;
                    let b = src[*i].paged(&src[*i].map, g.off, m * gw as u64, a * gw as u64, n * gw);
                    let (byte, bit) = (col / 8, col % 8);
                    for r in 0..n {
                        let row = &mut o[r * w..(r + 1) * w];
                        for (k, &x) in b[r * gw..(r + 1) * gw].iter().enumerate() {
                            row[byte + k] |= x << bit;
                            if bit > 0 && byte + k + 1 < w { row[byte + k + 1] |= x >> (8 - bit) }
                        }
                    }
                    col += g.cells() as usize;
                }
                pg.put(&o);
                a += n as u64;
            }
            let n = pg.buf.len();
            pg.flush(n);
            segs.push(seg);
        }
        // Summaries: up to 512 cells per record.
        let (mut acc, mut held): (Summary, u64) = Default::default();
        let mut done = 0u64;
        for (i, s) in src.iter().enumerate() {
            let b = s.whole("summary.bin");
            let (mut p, mut from) = (0, 0);
            while p < b.len() {
                let raw = get_var(&b, &mut p) as usize;
                let r = unpack(get_bytes(&b, &mut p).to_vec(), raw);
                let q = &mut 0;
                let upto = get_var(&r, q);
                if held > 0 && held + upto - from > 512 { done += held; flush_summary(&mut acc, done as usize, &mut sum); held = 0 }
                for _ in 0..get_var(&r, q) {
                    let k = get_bytes(&r, q).to_vec();
                    match get_var(&r, q) { 0 => { acc.insert(k, None); } n => for _ in 1..n { let v = get_bytes(&r, q).to_vec(); let c = get_var(&r, q); add(&mut acc, &k, Some((&v, c))) } }
                }
                held += upto - from;
                from = upto;
            }
            assert_eq!(from as usize, src[i].cells.len());
        }
        flush_summary(&mut acc, (done + held) as usize, &mut sum);
        let mut df = mk("dir.bin");
        df.write_all(&write_dir(src[src.len() - 1].open_end, src[0].seed, &cells, &segs)).unwrap();
        let files = [("cells.bin", out), ("map.bin", map), ("summary.bin", sum), ("dir.bin", df)]
            .into_iter().map(|(n, f)| { let (z, h) = f.finish(); (n.to_string(), z, h) }).collect();
        disk::sync_dir(dir);
        Built { raw: 0, rows: 0, open_end: false, files }
    })
}
