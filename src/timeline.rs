//! Entity timeline (keyed by session) and the AiTM four-stage state machine.
use crate::codec::*;
use rustc_hash::FxHashMap;

pub const SIGNIN: u8 = 0;
pub const RULE: u8 = 4;
pub const SEND: u8 = 3;
const NAMES: [&[u8]; 6] = [b"SignIn", b"MailRead", b"FileAccess", b"MailSend", b"New-InboxRule", b"TeamsMessage"];
const BULK: u32 = 20;
const WINDOW: i64 = 86_400_000;

#[derive(Clone, Copy)]
pub struct Event { pub sess: u32, pub t: i64, pub asn: u32, pub kind: u8, pub ok: bool, pub row: u32 }

pub fn kind_of(name: &[u8]) -> u8 {
    NAMES.iter().position(|n| *n == name).unwrap_or(255) as u8
}

/// Per-session progress. Fixed size, so memory is bounded by the number of live sessions.
#[derive(Clone, Copy, Default)]
pub struct State { pub last: i64, t2: i64, t3: i64, asn1: u32, asn2: u32, sends: u32, signin: bool, shifted: bool, rule: bool }
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Verdict { None, Review, Alert }

impl State {
    pub fn write(&self, o: &mut Vec<u8>) {
        [self.last, self.t2, self.t3].iter().for_each(|&x| put_var(o, zig(x)));
        [self.asn1, self.asn2, self.sends].iter().for_each(|&x| put_var(o, x as u64));
        o.push(self.signin as u8 | (self.shifted as u8) << 1 | (self.rule as u8) << 2);
    }
    pub fn read(b: &[u8], p: &mut usize) -> State {
        let mut t = || unzig(get_var(b, p));
        let (last, t2, t3) = (t(), t(), t());
        let (asn1, asn2, sends) = (get_var(b, p) as u32, get_var(b, p) as u32, get_var(b, p) as u32);
        *p += 1;
        let f = b[*p - 1];
        State { last, t2, t3, asn1, asn2, sends, signin: f & 1 > 0, shifted: f & 2 > 0, rule: f & 4 > 0 }
    }
    pub fn step(&mut self, e: &Event) {
        self.last = self.last.max(e.t);
        if self.asn1 == 0 {
            // A session whose sign-in record was lost still gets a baseline network.
            self.asn1 = e.asn;
        }
        if !self.signin && e.kind == SIGNIN && e.ok {
            self.signin = true;
            self.asn1 = e.asn;
        } else if !self.shifted && e.asn != self.asn1 {
            self.shifted = true;
            self.asn2 = e.asn;
            self.t2 = e.t;
        }
        if self.shifted && e.asn == self.asn2 {
            if e.kind == RULE && !self.rule {
                self.rule = true;
                self.t3 = e.t;
                self.sends = 0;
            } else if e.kind == SEND && e.t - (if self.rule { self.t3 } else { self.t2 }) <= WINDOW {
                self.sends += 1;
            }
        }
    }
    pub fn verdict(&self) -> Verdict {
        match [self.signin, self.shifted, self.rule, self.sends >= BULK].iter().filter(|x| **x).count() {
            4 => Verdict::Alert,
            3 => Verdict::Review,
            _ => Verdict::None,
        }
    }
}

const BLOCK: usize = 8192;
/// Layout: sessions sorted by id; events grouped by session, then time.
/// Postings map each event kind to the sessions containing it (rarest-first entry point).
pub fn build(ids: &[[u8; 16]], ev: &[Event]) -> (Vec<u8>, Vec<u8>) {
    let mut order: Vec<u32> = (0..ids.len() as u32).collect();
    order.sort_unstable_by_key(|&i| ids[i as usize]);
    let mut rank = vec![0u32; ids.len()];
    order.iter().enumerate().for_each(|(r, &i)| rank[i as usize] = r as u32);
    let mut idx: Vec<u32> = (0..ev.len() as u32).collect();
    idx.sort_by_key(|&i| rank[ev[i as usize].sess as usize]); // stable: keeps time order
    let (mut data, mut dir) = (vec![], vec![]);
    let mut nblk = 0u64;
    let mut a = 0;
    let mut post: Vec<Vec<u32>> = vec![vec![]; 6];
    let mut blocks = vec![];
    while a < idx.len() {
        let mut b = (a + BLOCK).min(idx.len());
        while b < idx.len() && ev[idx[b] as usize].sess == ev[idx[b - 1] as usize].sess { b += 1 }
        let e: Vec<&Event> = idx[a..b].iter().map(|&i| &ev[i as usize]).collect();
        let first = rank[e[0].sess as usize];
        let mut cols: [Vec<u8>; 5] = Default::default();
        let (mut prev, mut asns): (Option<&Event>, Vec<u32>) = (None, vec![]);
        for x in &e {
            let r = rank[x.sess as usize];
            let same = prev.is_some_and(|p| p.sess == x.sess);
            let p = if same { prev } else { None };
            put_var(&mut cols[0], (r - prev.map_or(first, |q| rank[q.sess as usize])) as u64);
            put_var(&mut cols[1], zig(x.t - p.map_or(0, |q| q.t)));
            cols[2].push(x.kind << 1 | x.ok as u8);
            let k = asns.iter().position(|&y| y == x.asn).unwrap_or_else(|| { asns.push(x.asn); asns.len() - 1 });
            put_var(&mut cols[3], k as u64);
            put_var(&mut cols[4], x.row as u64 - p.map_or(0, |q| q.row as u64));
            if let Some(l) = post.get_mut(x.kind as usize) {
                if l.last() != Some(&r) { l.push(r) }
            }
            prev = Some(x);
        }
        let mut blk = vec![];
        put_var(&mut blk, asns.len() as u64);
        asns.iter().for_each(|&x| put_var(&mut blk, x as u64));
        for c in &cols {
            let z = pack(c);
            put_var(&mut blk, c.len() as u64);
            put_bytes(&mut blk, &z);
        }
        blocks.push((first, rank[e[e.len() - 1].sess as usize], e.len(), data.len(), blk.len(), crate::disk::sum(&blk)));
        data.extend_from_slice(&blk);
        nblk += 1;
        a = b;
    }
    put_var(&mut dir, nblk);
    for (f, l, n, o, z, c) in blocks { [f as u64, l as u64, n as u64, o as u64, z as u64, c as u64].iter().for_each(|&x| put_var(&mut dir, x)) }
    for p in &post { put_var(&mut dir, p.len() as u64); dir.extend(delta(p.iter().map(|&x| x as i64))) }
    let sorted: Vec<u8> = order.iter().flat_map(|&i| ids[i as usize]).collect();
    put_bytes(&mut dir, &sorted);
    (data, dir)
}

pub struct Dir { blocks: Vec<[u64; 6]>, post: Vec<Vec<u32>>, pub ids: Vec<u8> }
impl Dir {
    pub fn parse(b: &[u8]) -> Dir {
        let mut p = 0;
        let n = get_var(b, &mut p);
        let blocks = (0..n).map(|_| std::array::from_fn(|_| get_var(b, &mut p))).collect();
        let post = (0..6).map(|_| {
            let k = get_var(b, &mut p);
            let mut x = 0i64;
            (0..k).map(|_| { x += unzig(get_var(b, &mut p)); x as u32 }).collect()
        }).collect();
        Dir { blocks, post, ids: get_bytes(b, &mut p).to_vec() }
    }
    pub fn events(&self) -> usize { self.blocks.iter().map(|b| b[2] as usize).sum() }
    /// Every event with its session id, grouped by session.
    pub fn read_all(&self, mut read: impl FnMut(u64, usize) -> Vec<u8>) -> Vec<([u8; 16], Event)> {
        let mut out = Vec::with_capacity(self.events());
        for bl in &self.blocks {
            let b = read(bl[3], bl[4] as usize);
            if crate::disk::sum(&b) as u64 != bl[5] { crate::disk::corrupt(format!("timeline block at {}", bl[3])) }
            let mut p = 0;
            let na = get_var(&b, &mut p);
            let asns: Vec<u32> = (0..na).map(|_| get_var(&b, &mut p) as u32).collect();
            let cols: Vec<Vec<u8>> = (0..5).map(|_| { let raw = get_var(&b, &mut p) as usize; unpack(get_bytes(&b, &mut p).to_vec(), raw) }).collect();
            let (mut q, mut r, mut t, mut row) = ([0usize; 4], bl[0] as u32, 0i64, 0u64);
            for i in 0..bl[2] as usize {
                let step = get_var(&cols[0], &mut q[0]) as u32;
                if step > 0 { r += step; t = 0; row = 0 }
                t += unzig(get_var(&cols[1], &mut q[1]));
                let asn = asns[get_var(&cols[3], &mut q[2]) as usize];
                row += get_var(&cols[4], &mut q[3]);
                out.push((self.id(r), Event { sess: 0, t, asn, kind: cols[2][i] >> 1, ok: cols[2][i] & 1 == 1, row: row as u32 }));
            }
        }
        out
    }
    fn rank(&self, id: &[u8; 16]) -> Option<u32> {
        let (mut lo, mut hi) = (0, self.ids.len() / 16);
        while lo < hi {
            let m = (lo + hi) / 2;
            match self.ids[m * 16..][..16].cmp(&id[..]) { std::cmp::Ordering::Equal => return Some(m as u32), std::cmp::Ordering::Less => lo = m + 1, _ => hi = m }
        }
        None
    }
    fn id(&self, r: u32) -> [u8; 16] { self.ids[r as usize * 16..][..16].try_into().unwrap() }
}

/// Evaluate sessions that contain `kind` (None: every session) across segments in time order.
/// State is carried between segments, so sessions may span any number of them.
pub fn hunt(segs: &[Dir], kind: Option<u8>, read: impl FnMut(usize, u64, usize) -> Vec<u8>) -> (Vec<([u8; 16], Verdict)>, usize) {
    let (states, touched) = replay(segs, kind, read);
    let mut out: Vec<_> = states.into_iter().filter(|(_, s)| s.verdict() != Verdict::None).map(|(i, s)| (i, s.verdict())).collect();
    out.sort_unstable_by_key(|x| x.0);
    (out, touched)
}
pub fn expire(m: &mut Live) {
    let now = m.values().map(|s| s.last).max().unwrap_or(0);
    m.retain(|_, s| now - s.last <= IDLE);
}
/// Final state of every requested session.
pub fn replay(segs: &[Dir], kind: Option<u8>, mut read: impl FnMut(usize, u64, usize) -> Vec<u8>) -> (Live, usize) {
    let want: Option<Vec<[u8; 16]>> = kind.map(|k| {
        let mut v: Vec<_> = segs.iter().flat_map(|s| s.post[k as usize].iter().map(|&r| s.id(r))).collect();
        v.sort_unstable(); v.dedup(); v
    });
    let mut states: FxHashMap<[u8; 16], State> = Default::default();
    let mut touched = 0;
    for (si, d) in segs.iter().enumerate() {
        let cand: Option<Vec<u32>> = want.as_ref().map(|w| w.iter().filter_map(|i| d.rank(i)).collect());
        for bl in &d.blocks {
            if let Some(c) = &cand {
                let i = c.partition_point(|&x| (x as u64) < bl[0]);
                if i == c.len() || c[i] as u64 > bl[1] { continue }
            }
            touched += 1;
            let b = read(si, bl[3], bl[4] as usize);
            if crate::disk::sum(&b) as u64 != bl[5] { crate::disk::corrupt(format!("timeline segment {si}, block at {}", bl[3])) }
            let mut p = 0;
            let na = get_var(&b, &mut p);
            let asns: Vec<u32> = (0..na).map(|_| get_var(&b, &mut p) as u32).collect();
            let cols: Vec<Vec<u8>> = (0..4).map(|_| {
                let raw = get_var(&b, &mut p) as usize;
                unpack(get_bytes(&b, &mut p).to_vec(), raw)
            }).collect();
            let (mut q, mut r, mut t) = ([0usize; 3], bl[0] as u32, 0i64);
            let wanted = |r: u32| cand.as_ref().is_none_or(|c| c.binary_search(&r).is_ok());
            let mut on = wanted(r);
            let mut st = states.get(&d.id(r)).copied().unwrap_or_default();
            for i in 0..bl[2] as usize {
                let step = get_var(&cols[0], &mut q[0]) as u32;
                if step > 0 {
                    if on { states.insert(d.id(r), st); }
                    r += step;
                    t = 0;
                    on = wanted(r);
                    st = if on && si > 0 { states.get(&d.id(r)).copied().unwrap_or_default() } else { State::default() };
                }
                t += unzig(get_var(&cols[1], &mut q[1]));
                let a = asns[get_var(&cols[3], &mut q[2]) as usize];
                if on { st.step(&Event { sess: r, t, asn: a, kind: cols[2][i] >> 1, ok: cols[2][i] & 1 == 1, row: 0 }) }
            }
            if on { states.insert(d.id(r), st); }
        }
    }
    (states, touched)
}

/// Sessions idle for longer than this (in event time) are dropped from the live state.
const IDLE: i64 = 7 * 86_400_000;
pub type Live = FxHashMap<[u8; 16], State>;
/// Streaming detector, fed in arrival order. Returns sessions that have just reached Alert.
pub fn stream(ids: &[[u8; 16]], ev: &[Event], m: &mut Live) -> Vec<([u8; 16], i64)> {
    let mut out = vec![];
    let mut now = i64::MIN;
    for e in ev {
        let id = ids[e.sess as usize];
        let s = m.entry(id).or_default();
        let before = s.verdict() == Verdict::Alert;
        s.step(e);
        now = now.max(e.t);
        if !before && s.verdict() == Verdict::Alert { out.push((id, e.t)) }
    }
    m.retain(|_, s| now - s.last <= IDLE);
    out
}
pub fn write_live(m: &Live) -> Vec<u8> {
    let mut o = vec![];
    put_var(&mut o, m.len() as u64);
    for (k, s) in m { o.extend_from_slice(k); s.write(&mut o) }
    o
}
pub fn read_live(b: &[u8]) -> Live {
    let mut p = 0;
    (0..get_var(b, &mut p)).map(|_| { let k = b[p..p + 16].try_into().unwrap(); p += 16; (k, State::read(b, &mut p)) }).collect()
}
