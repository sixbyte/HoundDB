//! Self-contained cells: residual blocks followed by the cell's own rules.
//! Only a small directory stays in memory; rules are read when a cell is actually visited.
use crate::{codec::*, disk::{self, corrupt, guard, F}, lexer::*, timeline as tl};
use rustc_hash::FxHashMap;
use std::{cell::{Cell as C, RefCell}, collections::BTreeMap, fs::File, io::{Read, Write}, os::unix::fs::FileExt, path::Path, rc::Rc, time::Instant};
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
const TIMELINE_EVENTS: usize = 1_000_000;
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

struct Out { f: F, pos: u64, base: u64 }
impl Out {
    fn put(&mut self, raw: &[u8]) -> Blk { self.put_packed(&pack(raw), raw.len()) }
    fn put_packed(&mut self, z: &[u8], raw: usize) -> Blk {
        self.f.write_all(z).unwrap();
        self.pos += z.len() as u64;
        Blk { off: self.pos - self.base - z.len() as u64, len: z.len() as u32, raw: raw as u32, sum: disk::sum(z) }
    }
    fn plain(&mut self, v: &[&[u8]]) -> PlainRef {
        let p = encode_plain(v);
        let paged = fixed_width(p.ty, p.param).is_some() && p.packed.len() == p.raw.len();
        let blk = if paged { Blk { sum: 0, ..self.put_packed(&disk::to_pages(&p.raw), p.raw.len()) } } else { self.put_packed(&p.packed, p.raw.len()) };
        PlainRef { ty: p.ty, param: p.param, n: v.len() as u32, blk }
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

struct Work<'a> { vals: Vec<&'a [u8]>, uniq: Vec<&'a [u8]>, codes: Vec<u32>, dict: bool, class: u16, ids: Vec<u32> }

fn analyse<'a>(raw: &'a [u8], toks: &[(u32, u32)], nc: usize, c: usize) -> Work<'a> {
    let rows = toks.len() / nc;
    let vals: Vec<&[u8]> = toks[c..].iter().step_by(nc).map(|&(s, e)| &raw[s as usize..e as usize]).collect();
    let mut m: FxHashMap<&[u8], u32> = Default::default();
    let (mut uniq, mut codes): (Vec<&[u8]>, _) = (vec![], Vec::with_capacity(rows));
    let mut last: (&[u8], u32) = (&[], u32::MAX);
    let mut dict = true;
    for (i, &v) in vals.iter().enumerate() {
        if last.1 == u32::MAX || v != last.0 {
            last = (v, *m.entry(v).or_insert_with(|| { uniq.push(v); uniq.len() as u32 - 1 }));
        }
        codes.push(last.1);
        // Nearly unique so far: a dictionary will not pay off, stop hashing.
        if i == 2047 && uniq.len() > 1900 { dict = false; break }
    }
    dict &= uniq.len() * 4 <= rows * 3 || uniq.len() == 1;
    Work { vals, uniq, codes, dict, class: 0, ids: vec![] }
}

/// Put columns that hold the same kind of values into one shared dictionary.
fn classify<'a>(gs: &mut [Vec<Work<'a>>]) -> Vec<Vec<&'a [u8]>> {
    let mut cl: Vec<(FxHashMap<&'a [u8], u32>, Vec<&'a [u8]>)> = vec![];
    for w in gs.iter_mut().flatten().filter(|w| w.dict && w.uniq.len() > 1) {
        let n = w.uniq.len();
        let sample: Vec<&[u8]> = (0..n.min(8)).map(|i| w.uniq[i * n / n.min(8)]).collect();
        let found = cl.iter().position(|(m, _)| sample.iter().filter(|s| m.contains_key(*s)).count() * 2 >= sample.len());
        let k = match found {
            Some(k) => k,
            None if cl.len() < MAX_CLASSES => { cl.push(Default::default()); cl.len() - 1 }
            None => cl.len() - 1,
        };
        let (m, v) = &mut cl[k];
        w.class = k as u16;
        w.ids = w.uniq.iter().map(|u| *m.entry(u).or_insert_with(|| { v.push(u); v.len() as u32 - 1 })).collect();
    }
    cl.into_iter().map(|c| c.1).collect()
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
fn index_values(ty: Ty, v: &[&[u8]], keys: &mut Keys) {
    // Timestamps and integers are range-like values, not identifiers: they stay out of the map.
    let s = keys.seed;
    match ty {
        Ty::Time | Ty::IntDelta | Ty::IntPlane | Ty::Dec => {}
        Ty::Text => {
            // Hosts and path words repeat a lot: a small cache keeps most duplicates out of the key list.
            let mut recent = [0u64; 256];
            for x in v.iter().flat_map(|x| pieces(x)).filter(|x| indexed(x)) {
                let h = xxh3_64_with_seed(x, s);
                let r = &mut recent[h as usize & 255];
                if *r != h { *r = h; keys.k.push(h) }
            }
        }
        _ => keys.k.extend(v.iter().map(|x| xxh3_64_with_seed(x, s))),
    }
}
/// Hashes use a random per-store seed, so log content cannot be crafted to collide.
struct Keys { k: Vec<u64>, seed: u64 }
fn indexed(t: &[u8]) -> bool { !t.first().is_some_and(|c| c.is_ascii_digit()) || (parse_int(t).is_none() && parse_dec(t).is_none() && parse_time(t).is_none()) }

fn encode_group(ws: Vec<Work>, skel: Vec<u8>, rows: usize, out: &mut Out, keys: &mut Keys, stats: &mut [u32; 5]) -> Group {
    let nc = ws.len();
    let time: Option<(u16, Vec<i64>)> = ws.iter().enumerate().find(|(_, w)| !w.dict && parse_time(w.vals[0]).is_some())
        .and_then(|(i, w)| w.vals.iter().map(|v| parse_time(v)).collect::<Option<Vec<_>>>().map(|t| (i as u16, t)));
    // Low-cardinality columns first, each depending only on later ones: this keeps dependencies acyclic.
    let mut ord: Vec<usize> = (0..nc).collect();
    ord.sort_by_key(|&c| if ws[c].dict { ws[c].uniq.len() } else { usize::MAX });
    let mut cols: Vec<Option<Col>> = (0..nc).map(|_| None).collect();
    let as64 = |v: &[u32]| v.iter().map(|&x| x as u64).collect::<Vec<_>>();
    for (oi, &c) in ord.iter().enumerate() {
        let w = &ws[c];
        let u = w.uniq.len();
        cols[c] = Some(if w.dict && u == 1 {
            stats[0] += 1;
            index_values(Ty::Text, &w.uniq, keys);
            Col::Const(w.uniq[0].to_vec())
        } else if !w.dict {
            let rel = time.as_ref().filter(|(i, _)| *i as usize != c).and_then(|(i, t)| {
                w.vals.iter().zip(t).map(|(v, t)| parse_int(v).map(|x| x as i64 - t).filter(|d| d.abs() < 86_400_000)).collect::<Option<Vec<_>>>().map(|d| (*i, d))
            });
            if let Some((src, d)) = rel {
                stats[1] += 1;
                Col::TimeRel { src, blk: out.put(&delta(d.into_iter())) }
            } else {
                stats[2] += 1;
                let r = out.plain(&w.vals);
                index_values(r.ty, &w.vals, keys);
                Col::Plain(r)
            }
        } else {
            let ids = if w.ids.iter().enumerate().all(|(i, &x)| i as u32 == x) { Ids::Same }
                else if u <= INLINE_COUNTS { Ids::Inline(w.ids.clone()) }
                else { Ids::Block(out.put(&planes(&as64(&w.ids)).1)) };
            let counts = (u <= INLINE_COUNTS).then(|| {
                let mut n = vec![0u32; u];
                w.codes.iter().for_each(|&x| n[x as usize] += 1);
                n
            });
            let d = Dict { class: w.class, n: u as u32, ids, counts };
            let codes = planes(&as64(&w.codes)).1;
            let zc = pack(&codes);
            let best = ord[oi + 1..].iter().filter(|&&a| ws[a].dict)
                .filter_map(|&a| dep_cost(&ws[a].codes, ws[a].uniq.len(), &w.codes, rows / 10).map(|(m, e)| (e * 3 + ws[a].uniq.len(), a, m)))
                .min_by_key(|x| x.0);
            let mut how = None;
            if let Some((_, a, map)) = best {
                let exc: Vec<(u32, u32)> = ws[a].codes.iter().zip(&w.codes).enumerate().filter(|(_, (&x, &y))| map[x as usize] != y).map(|(r, (_, &y))| (r as u32, y)).collect();
                let m = planes(&as64(&map)).1;
                let mut e = delta(exc.iter().map(|x| x.0 as i64));
                exc.iter().for_each(|x| put_var(&mut e, x.1 as u64));
                let (zm, ze) = (pack(&m), pack(&e));
                if zm.len() + ze.len() < zc.len() {
                    stats[3] += 1;
                    let map = out.put_packed(&zm, m.len());
                    how = Some(How::Dep { src: a as u16, map, nexc: exc.len() as u32, exc: out.put_packed(&ze, e.len()) });
                }
            }
            Col::Dict(d, how.unwrap_or_else(|| { stats[4] += 1; How::Codes(out.put_packed(&zc, codes.len())) }))
        });
    }
    Group { skel, rows: rows as u32, cols: cols.into_iter().map(|c| c.unwrap()).collect() }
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
    if lex(l, &mut s, &mut t) != Lexed::Raw { t.iter().for_each(|&(a, b)| f(&l[a as usize..b as usize])) }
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

struct Files { map: F, tl: F, tldir: F, sum: F }
/// `raw`: bytes of log in the cell, final newline included. 0 in parts written before this was recorded.
#[derive(Clone, Copy)]
struct CellPos { base: u64, rules: Blk, raw: u64 }

/// What a finished part contributes to the manifest.
pub struct Built { pub raw: u64, pub rows: u64, pub open_end: bool, pub files: Vec<(String, u64, [u8; 32])>, pub alerts: Vec<([u8; 16], i64)> }

/// Build one immutable part from a stream of lines. Everything is synced on return, but the part
/// does not exist for readers until the manifest names it.
pub fn build(mut input: impl Read, dir: &Path, cell_bytes: usize, seed: u64, live: &mut tl::Live, verbose: bool) -> Built {
    disk::mkdir(dir);
    let mk = |n: &str| F::create(&dir.join(n), true);
    let mut out = Out { f: mk("cells.bin"), pos: 0, base: 0 };
    let mut fs = Files { map: mk("map.bin"), tl: mk("timeline.bin"), tldir: mk("timeline.dir"), sum: mk("summary.bin") };
    let mut alerts = vec![];
    let t0 = Instant::now();
    let (mut t_read, mut t_lex, mut t_enc, mut t_map, mut t_tl, mut t_stream) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    let (mut cells, mut segs): (Vec<CellPos>, Vec<Seg>) = (vec![], vec![]);
    let (mut pend, mut npend, mut summary): (Vec<Vec<u64>>, usize, Summary) = Default::default();
    let (mut sess, mut ids, mut evs): (FxHashMap<[u8; 16], u32>, Vec<[u8; 16]>, Vec<tl::Event>) = Default::default();
    let (mut row, mut nraw, mut total, mut nev, mut ngroups, mut nrules) = (0u32, 0u64, 0u64, 0u64, 0, 0u64);
    let mut stats = [0u32; 5];
    let (mut buf, mut used, mut eof, mut open_end) = (vec![0u8; cell_bytes + 65536], 0usize, false, false);
    let (mut skel, mut tk) = (vec![], vec![]);
    struct G { toks: Vec<(u32, u32)>, nc: usize, tl: Option<[usize; 5]>, rows: usize, shape: Option<Shape> }
    let mut summed = 0;
    macro_rules! flush_events { () => {{
            let t = Instant::now();
            alerts.extend(tl::stream(&ids, &evs, live));
            t_stream += t.elapsed().as_secs_f64();
            nev += evs.len() as u64;
            let t = Instant::now();
            let (d, i) = tl::build(&ids, &evs);
            let mut h = vec![];
            put_var(&mut h, fs.tl.pos);
            fs.tl.write_all(&d).unwrap();
            put_var(&mut h, i.len() as u64);
            fs.tldir.write_all(&h).unwrap(); fs.tldir.write_all(&i).unwrap();
            evs.clear(); ids.clear(); sess.clear();
            t_tl += t.elapsed().as_secs_f64();
    }} }
    loop {
        // Read one cell's worth of whole lines; a longer line grows the buffer.
        let t = Instant::now();
        let mut end = 0;
        while !eof && end == 0 {
            while used < buf.len() {
                let n = input.read(&mut buf[used..]).unwrap();
                if n == 0 { eof = true; break }
                used += n;
            }
            end = buf[..used].iter().rposition(|&c| c == b'\n').map_or(0, |p| p + 1);
            if end == 0 && !eof { buf.resize(buf.len() * 2, 0) }
        }
        if eof {
            if used == 0 { break }
            if buf[used - 1] != b'\n' {
                open_end = true;
                if used == buf.len() { buf.push(0) }
                buf[used] = b'\n';
                used += 1;
            }
            end = used;
        }
        t_read += t.elapsed().as_secs_f64();
        let raw = &buf[..end];
        total += end as u64 - (eof && open_end) as u64;
        let t = Instant::now();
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
                            let tl = (|| Some([key_col(&skel, "session")?, key_col(&skel, "time")?, key_col(&skel, "asn")?, key_col(&skel, "event")?, key_col(&skel, "result")?]))();
                            let shape = (k == Lexed::Clean).then(|| Shape::new(&skel));
                            gs.push(G { toks: vec![], nc: tk.len(), tl, rows: 0, shape });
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
                if let Some(ix) = gr.tl {
                    let f = |k: usize| { let (s, e) = tk[ix[k]]; &l[s as usize..e as usize] };
                    if let (Some(k), Some(t), Some(asn)) = (parse_uuid(f(0)), parse_time(f(1)), parse_int(f(2))) {
                        let s = *sess.entry(k).or_insert_with(|| { ids.push(k); ids.len() as u32 - 1 });
                        evs.push(tl::Event { sess: s, t, asn: asn as u32, kind: tl::kind_of(f(3)), ok: f(4) == b"success", row });
                    }
                }
                gr.toks.extend(tk.iter().map(|&(s, e)| (s + p, e + p)));
            }
            streak = if g != usize::MAX && g == last { streak + 1 } else { 0 };
            last = g;
            gid.push(g as u32 as u64);
            lines.push((p, p + l.len() as u32));
            p += line.len() as u32;
            row = row.wrapping_add(1);
        }
        t_lex += t.elapsed().as_secs_f64();

        let t = Instant::now();
        out.base = out.pos;
        let mut keys = Keys { k: vec![], seed };
        let mut names: Vec<Vec<u8>> = vec![vec![]; gs.len()];
        for (k, v) in map { names[v] = k }
        // Rare shapes are not worth a rule: store them raw.
        let (mut remap, mut kept) = (vec![0u64; gs.len()], vec![]);
        for (i, g) in gs.iter().enumerate() {
            if g.rows >= MIN_ROWS && g.nc > 0 { kept.push(i); remap[i] = kept.len() as u64 }
        }
        let mut works: Vec<Vec<Work>> = kept.iter().map(|&i| (0..gs[i].nc).map(|c| analyse(raw, &gs[i].toks, gs[i].nc, c)).collect()).collect();
        let classes: Vec<Class> = classify(&mut works).into_iter().map(|v| {
            if v.len() <= INLINE_CLASS {
                index_values(Ty::Text, &v, &mut keys);
                Class { vals: PlainRef { ty: Ty::Text, param: 0, n: v.len() as u32, blk: Blk::default() }, inline: Some(v.iter().map(|x| x.to_vec()).collect()) }
            } else {
                let r = out.plain(&v);
                index_values(r.ty, &v, &mut keys);
                Class { vals: r, inline: None }
            }
        }).collect();
        let groups: Vec<Group> = works.into_iter().zip(&kept).map(|(w, &i)| encode_group(w, std::mem::take(&mut names[i]), gs[i].rows, &mut out, &mut keys, &mut stats)).collect();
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
        let (mut rb, mut rn) = (vec![], 0);
        for (g, &(s, e)) in gid.iter_mut().zip(&lines) {
            *g = if *g as u32 == u32::MAX { 0 } else { remap[*g as usize] };
            if *g == 0 {
                let l = &raw[s as usize..e as usize];
                rb.extend_from_slice(l); rb.push(b'\n'); rn += 1;
                skel.clear(); tk.clear();
                if lex(l, &mut skel, &mut tk) != Lexed::Raw {
                    let at = |i: usize| &l[tk[i].0 as usize..tk[i].1 as usize];
                    index_values(Ty::Text, &(0..tk.len()).map(at).collect::<Vec<_>>(), &mut keys);
                    for (k, c) in key_cols(&skel) { add(&mut summary, k, Some((at(c), 1))) }
                }
            }
        }
        nraw += rn as u64;
        ngroups += groups.len();
        let order = if groups.len() == 1 && rn == 0 { Blk::default() } else { out.put(&planes(&gid).1) };
        let rules = Rules { rows: lines.len() as u32, order, raw_rows: rn, rawb: out.put(&rb), classes, groups }.write();
        let b = out.put(&rules);
        nrules += b.len as u64;
        cells.push(CellPos { base: out.base, rules: b, raw: end as u64 });
        let mut keys = keys.k;
        keys.sort_unstable(); keys.dedup(); keys.shrink_to_fit();
        npend += keys.len();
        pend.push(keys);
        t_enc += t.elapsed().as_secs_f64();
        buf.copy_within(end..used, 0);
        used -= end;
        let t = Instant::now();
        if npend >= MAP_KEYS && pend.len() % 8 == 0 { flush_map(&mut pend, &mut npend, cells.len(), &mut segs, &mut fs) }
        if cells.len() % SUMMARY_CELLS == 0 { flush_summary(&mut summary, cells.len(), &mut fs.sum); summed = cells.len() }
        t_map += t.elapsed().as_secs_f64();
        if evs.len() >= TIMELINE_EVENTS { flush_events!() }
    }
    // The input can end exactly at a cell boundary, so the final flush must not depend on a last cell.
    let t = Instant::now();
    flush_map(&mut pend, &mut npend, cells.len(), &mut segs, &mut fs);
    if summed < cells.len() { flush_summary(&mut summary, cells.len(), &mut fs.sum) }
    t_map += t.elapsed().as_secs_f64();
    if !evs.is_empty() { flush_events!() }
    let mut df = mk("dir.bin");
    df.write_all(&write_dir(open_end, seed, &cells, &segs)).unwrap();
    let t = Instant::now();
    let files: Vec<_> = [("cells.bin", out.f), ("map.bin", fs.map), ("timeline.bin", fs.tl), ("timeline.dir", fs.tldir), ("summary.bin", fs.sum), ("dir.bin", df)]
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
        println!("time: read={t_read:.2}s lex={t_lex:.2}s encode={t_enc:.2}s map={t_map:.2}s timeline={t_tl:.2}s stream={t_stream:.2}s sync={t_sync:.2}s total={secs:.2}s => {:.0} MB/s on one core", total as f64 / 1e6 / secs);
        if nev > 0 { println!("stream: events={nev} live_sessions={} alerts={} {:.1}M events/s", live.len(), alerts.len(), nev as f64 / t_stream / 1e6) }
    }
    Built { raw: total, rows: row as u64, open_end, files, alerts }
}

fn write_dir(open_end: bool, seed: u64, cells: &[CellPos], segs: &[Seg]) -> Vec<u8> {
    let mut d = vec![open_end as u8];
    put_var(&mut d, seed);
    put_var(&mut d, cells.len() as u64);
    let mut prev = 0;
    for c in cells {
        [c.base - prev, c.rules.off, c.rules.len as u64, c.rules.raw as u64, c.rules.sum as u64].iter().for_each(|&x| put_var(&mut d, x));
        prev = c.base;
    }
    put_var(&mut d, segs.len() as u64);
    for s in segs {
        [s.m, s.off, s.runs.len() as u64].iter().for_each(|&x| put_var(&mut d, x));
        s.runs.iter().for_each(|r| { put_var(&mut d, r.0); put_var(&mut d, r.1) });
    }
    // Optional last section, so parts with and without it can be read by the same code.
    if cells.iter().all(|c| c.raw > 0) { cells.iter().for_each(|c| put_var(&mut d, c.raw)) }
    d
}

/// A run of cells whose filters share one bit-sliced table of `m` rows.
#[derive(Clone)]
pub struct Seg { runs: Vec<(u64, u64)>, m: u64, off: u64 }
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
    segs.push(Seg { runs: vec![((ncells - pend.len()) as u64, pend.len() as u64)], m, off: fs.map.pos });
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

type Codes = FxHashMap<usize, Rc<Vec<u64>>>;
pub struct Store { pub name: String, f: File, map: File, small: Vec<(&'static str, File)>, tl: File, cells: Vec<CellPos>, segs: Vec<Seg>, open_end: bool, seed: u64, pub bytes: C<u64>, pub reads: C<u64>, files: Vec<(String, u64, [u8; 32])>, base: C<u64>, cache: RefCell<FxHashMap<u64, Rc<Vec<u8>>>> }
impl Store {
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
        let (f, map, tl) = (o("cells.bin"), o("map.bin"), o("timeline.bin"));
        let small = ["dir.bin", "summary.bin", "timeline.dir"].map(|n| (n, o(n))).into();
        let mut s = Store { name: name.clone(), f, map, small, tl, cells: vec![], segs: vec![], open_end: false, seed: 0, bytes: C::new(0), reads: C::new(0), files: files.to_vec(), base: C::new(0), cache: Default::default() };
        let b = s.whole("dir.bin");
        let p = &mut 1;
        let mut base = 0;
        s.open_end = b[0] == 1;
        s.seed = get_var(&b, p);
        s.cells = (0..get_var(&b, p)).map(|_| { base += get_var(&b, p); CellPos { base, rules: Blk { off: get_var(&b, p), len: get_var(&b, p) as u32, raw: get_var(&b, p) as u32, sum: get_var(&b, p) as u32 }, raw: 0 } }).collect();
        s.segs = (0..get_var(&b, p)).map(|_| { let (m, off, n) = (get_var(&b, p), get_var(&b, p), get_var(&b, p)); Seg { m, off, runs: (0..n).map(|_| (get_var(&b, p), get_var(&b, p))).collect() } }).collect();
        if *p < b.len() { s.cells.iter_mut().for_each(|c| c.raw = get_var(&b, p)) }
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
        match &d.ids { Ids::Same => None, Ids::Inline(v) => Some(v.clone()), Ids::Block(b) => Some(unplanes(&self.blk(*b), d.n as usize).into_iter().map(|x| x as u32).collect()) }
    }
    fn codes(&self, g: &Group, c: usize, cache: &mut Codes) -> Rc<Vec<u64>> {
        if let Some(v) = cache.get(&c) { return v.clone() }
        let Col::Dict(_, how) = &g.cols[c] else { unreachable!() };
        let v = match how {
            How::Codes(b) => unplanes(&self.blk(*b), g.rows as usize),
            How::Dep { src, map, nexc, exc } => {
                let s = self.codes(g, *src as usize, cache);
                let Col::Dict(a, _) = &g.cols[*src as usize] else { unreachable!() };
                let m = unplanes(&self.blk(*map), a.n as usize);
                let mut v: Vec<u64> = s.iter().map(|&x| m[x as usize]).collect();
                let e = self.blk(*exc);
                let (mut p, mut r) = (0, 0i64);
                let rows: Vec<i64> = (0..*nexc).map(|_| { r += unzig(get_var(&e, &mut p)); r }).collect();
                for r in rows { v[r as usize] = get_var(&e, &mut p) }
                v
            }
        };
        let v = Rc::new(v);
        cache.insert(c, v.clone());
        v
    }

    /// Rebuild the given rows of a group (None = all) as complete lines.
    fn rebuild(&self, cl: &[Class], g: &Group, rows: Option<&[u32]>, cache: &mut Codes) -> Strs {
        enum V<'a> { One(&'a [u8]), Rows(Strs), Coded(Strs, Rc<Vec<u64>>) }
        let n = g.rows as usize;
        let cols: Vec<V> = (0..g.cols.len()).map(|c| match (&g.cols[c], rows) {
            (Col::Const(v), _) => V::One(v),
            (Col::Plain(r), Some(w)) => V::Rows(self.plain_rows(r, w)),
            (Col::Plain(r), None) => V::Rows(self.plain(r)),
            (Col::TimeRel { src, blk }, _) => {
                let Col::Plain(r) = &g.cols[*src as usize] else { unreachable!() };
                let (t, d) = (undelta(&self.blk(r.blk), n), undelta(&self.blk(*blk), n));
                let mut s = Strs::new();
                let mut put = |i: usize| { write!(s.buf, "{}", t[i] + d[i]).unwrap(); s.end() };
                match rows { Some(w) => w.iter().for_each(|&i| put(i as usize)), None => (0..n).for_each(&mut put) }
                V::Rows(s)
            }
            (Col::Dict(d, _), _) => {
                let (k, ids, cls) = (self.codes(g, c, cache), self.ids(d), &cl[d.class as usize]);
                match rows {
                    Some(w) => V::Rows(self.class_rows(cls, &w.iter().map(|&r| { let x = k[r as usize] as u32; ids.as_ref().map_or(x, |i| i[x as usize]) }).collect::<Vec<_>>())),
                    None => V::Coded(self.class_rows(cls, &ids.unwrap_or_else(|| (0..d.n).collect())), k),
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

    /// Cells that may contain every one of `toks` (delimiter-free pieces).
    fn candidates(&self, toks: &[&[u8]]) -> Vec<usize> {
        let hs: Vec<u64> = toks.iter().filter(|t| indexed(t)).map(|t| xxh3_64_with_seed(t, self.seed)).collect();
        if hs.is_empty() { return (0..self.cells.len()).collect() }
        let mut v = vec![];
        for s in &self.segs {
            let w = s.width();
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

    /// Lines that hold `q` between delimiters, plus the number of candidate cells and any damage.
    pub fn find(&self, q: &Query) -> (Vec<Vec<u8>>, usize, Vec<String>) {
        let (mut out, mut bad) = (vec![], vec![]);
        let cand = self.candidates(&q.parts());
        for &ci in &cand {
            if let Err(e) = guard(|| self.find_cell(ci, q, &mut out)) { bad.push(format!("cell {ci} of {e}")) }
        }
        (out, cand.len(), bad)
    }
    fn find_cell(&self, ci: usize, q: &Query, out: &mut Vec<Vec<u8>>) {
        let c = self.enter(ci);
        let nd = &q.needle;
        // Each shared dictionary is searched once, however many columns use it.
        let entry: Vec<Vec<u32>> = c.classes.iter().map(|k| match &k.inline {
            Some(v) => (0..v.len() as u32).filter(|&i| holds(&v[i as usize], &nd.text)).collect(),
            None if nd.possible(k.vals.ty, k.vals.param) => nd.search(k.vals.ty, k.vals.param, &self.blk(k.vals.blk), k.vals.n as usize, false),
            None => vec![],
        }).collect();
        for g in &c.groups {
            let mut cache = Default::default();
            let mut hit: Vec<u32> = vec![];
            for (i, k) in g.cols.iter().enumerate() {
                match k {
                    Col::Const(v) => if holds(v, &nd.text) { hit = (0..g.rows).collect(); break },
                    Col::Plain(r) => if nd.possible(r.ty, r.param) { hit.extend(nd.search(r.ty, r.param, &self.blk(r.blk), r.n as usize, false)) },
                    Col::TimeRel { src, blk } => if let Some(x) = parse_int(&nd.text) {
                        let Col::Plain(r) = &g.cols[*src as usize] else { unreachable!() };
                        let t = undelta(&self.blk(r.blk), g.rows as usize);
                        hit.extend(undelta(&self.blk(*blk), g.rows as usize).iter().zip(t).enumerate().filter(|(_, (d, t))| t + **d == x as i64).map(|(i, _)| i as u32));
                    },
                    Col::Dict(d, _) => {
                        let e = &entry[d.class as usize];
                        if e.is_empty() { continue }
                        let ids = self.ids(d);
                        let mut on = vec![false; d.n as usize];
                        let mut any = false;
                        for (x, o) in on.iter_mut().enumerate() { *o = e.binary_search(&ids.as_ref().map_or(x as u32, |v| v[x])).is_ok(); any |= *o }
                        if any { hit.extend(self.codes(g, i, &mut cache).iter().enumerate().filter(|(_, &x)| on[x as usize]).map(|(r, _)| r as u32)) }
                    }
                }
            }
            if !hit.is_empty() {
                hit.sort_unstable(); hit.dedup();
                let s = self.rebuild(&c.classes, g, Some(&hit), &mut cache);
                out.extend((0..s.len()).map(|i| s.get(i)).filter(|l| q.confirm(l)).map(|l| l.to_vec()));
            }
        }
        if c.raw_rows > 0 { out.extend(self.blk(c.rawb).split(|&b| b == b'\n').filter(|l| q.line(l)).map(|l| l.to_vec())) }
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
                        Some(x) => match &d.counts { Some(m) => m[x] as u64, None => self.codes(g, k, &mut Default::default()).iter().filter(|&&y| y == x as u64).count() as u64 },
                    }
                }
            };
        }
        if c.raw_rows > 0 {
            for l in self.blk(c.rawb).split(|&b| b == b'\n') {
                let (mut s, mut t) = (vec![], vec![]);
                if lex(l, &mut s, &mut t) != Lexed::Raw && key_col(&s, key).is_some_and(|k| &l[t[k].0 as usize..t[k].1 as usize] == val) { n += 1 }
            }
        }
        n
    }

    /// Timeline segments of this part, in time order, with their offsets in `timeline.bin`.
    pub fn timeline(&self) -> Vec<(u64, tl::Dir)> {
        let b = self.whole("timeline.dir");
        let (mut p, mut v) = (0, vec![]);
        while p < b.len() { v.push((get_var(&b, &mut p), tl::Dir::parse(get_bytes(&b, &mut p)))) }
        v
    }
    pub fn read_timeline(&self, off: u64, n: usize) -> Vec<u8> { self.at(&self.tl, off, n) }
    pub fn ends_open(&self) -> bool { self.open_end }
}

/// A search text. Columns are searched for its most selective piece; if the text spans several
/// pieces, the complete line is checked afterwards.
pub struct Query { pub text: Vec<u8>, needle: Needle, whole: bool }
impl Query {
    pub fn new(t: &[u8]) -> Query {
        // An ISO timestamp is one value although it contains ':'.
        let whole = parse_time(t).is_some() || !t.iter().any(|&c| is_delim(c));
        let best = if whole { t } else { pieces(t).max_by_key(|p| (indexed(p), p.len())).unwrap_or(b"") };
        Query { text: t.to_vec(), needle: Needle::new(best), whole }
    }
    pub fn is_empty(&self) -> bool { self.needle.text.is_empty() }
    fn parts(&self) -> Vec<&[u8]> { if self.whole { vec![&self.text] } else { pieces(&self.text).collect() } }
    fn confirm(&self, l: &[u8]) -> bool { self.whole || holds(l, &self.text) }
    /// The same test for a line that is not in a cell.
    pub fn line(&self, l: &[u8]) -> bool {
        let mut h = false;
        if self.confirm(l) { for_tokens(l, |t| h |= holds(t, &self.needle.text)) }
        h
    }
}

pub fn sha256(b: &[u8]) -> [u8; 32] { use sha2::Digest; sha2::Sha256::digest(b).into() }

/// Helpers for data that has not been sealed into a part yet.
pub fn line_key_is(l: &[u8], key: &str, val: &[u8]) -> bool {
    let (mut s, mut t) = (vec![], vec![]);
    lex(l, &mut s, &mut t) != Lexed::Raw && key_col(&s, key).is_some_and(|k| &l[t[k].0 as usize..t[k].1 as usize] == val)
}
pub fn line_event(l: &[u8]) -> Option<([u8; 16], tl::Event)> {
    let (mut s, mut t) = (vec![], vec![]);
    if lex(l, &mut s, &mut t) == Lexed::Raw { return None }
    let f = |k: &str| key_col(&s, k).map(|c| &l[t[c].0 as usize..t[c].1 as usize]);
    Some((parse_uuid(f("session")?)?, tl::Event { sess: 0, t: parse_time(f("time")?)?, asn: parse_int(f("asn")?)? as u32, kind: tl::kind_of(f("event")?), ok: f("result")? == b"success", row: 0 }))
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
/// column; timelines and summaries are combined into larger segments. Memory use does not depend on
/// the size of the parts. Fails without side effects for the caller if a source is damaged.
pub fn merge(src: &[Store], dir: &Path) -> Result<Built, String> {
    guard(|| {
        disk::mkdir(dir);
        let mk = |n: &str| F::create(&dir.join(n), true);
        let (mut out, mut map, mut tlf, mut tld, mut sum) = (mk("cells.bin"), mk("map.bin"), mk("timeline.bin"), mk("timeline.dir"), mk("summary.bin"));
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
        let mut sizes: BTreeMap<u64, Vec<(usize, &Seg)>> = BTreeMap::new();
        for (i, s) in src.iter().enumerate() { for g in &s.segs { sizes.entry(g.m).or_default().push((i, g)) } }
        let mut segs = vec![];
        for (m, gs) in sizes {
            let runs = gs.iter().flat_map(|(i, g)| g.runs.iter().map(|r| (first[*i] + r.0, r.1))).collect();
            let seg = Seg { runs, m, off: map.pos };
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
        // Timelines: gather events up to the usual budget, then rebuild one segment.
        let (mut ids, mut idx, mut evs): (Vec<[u8; 16]>, FxHashMap<[u8; 16], u32>, Vec<tl::Event>) = Default::default();
        let mut flush = |ids: &mut Vec<[u8; 16]>, evs: &mut Vec<tl::Event>| {
            if evs.is_empty() { return }
            let (d, i) = tl::build(ids, evs);
            let mut h = vec![];
            put_var(&mut h, tlf.pos); put_bytes(&mut h, &i);
            tlf.write_all(&d).unwrap();
            tld.write_all(&h).unwrap();
            ids.clear(); evs.clear();
        };
        for s in src {
            for (off, d) in s.timeline() {
                if evs.len() + d.events() > TIMELINE_EVENTS { flush(&mut ids, &mut evs); idx.clear() }
                let mut v = d.read_all(|o, n| s.read_timeline(off + o, n));
                // Back to arrival order; time breaks ties between segments that were built separately.
                v.sort_by_key(|(_, e)| e.row);
                let base = evs.last().map_or(0, |e| e.row + 1);
                for (k, (id, mut e)) in v.into_iter().enumerate() {
                    e.sess = *idx.entry(id).or_insert_with(|| { ids.push(id); ids.len() as u32 - 1 });
                    e.row = base + k as u32;
                    evs.push(e);
                }
            }
        }
        flush(&mut ids, &mut evs);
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
        let files = [("cells.bin", out), ("map.bin", map), ("timeline.bin", tlf), ("timeline.dir", tld), ("summary.bin", sum), ("dir.bin", df)]
            .into_iter().map(|(n, f)| { let (z, h) = f.finish(); (n.to_string(), z, h) }).collect();
        disk::sync_dir(dir);
        Built { raw: 0, rows: 0, open_end: false, files, alerts: vec![] }
    })
}
