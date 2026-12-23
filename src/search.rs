//! Runs a search program over a store.
//!
//! Work is ordered so that as little as possible is read: whole cells are skipped by time range and by the map,
//! conditions are tested once per dictionary entry, rows are grouped by dictionary code, and lines are
//! rebuilt only for rows that are shown. Cells are independent, so every thread takes the next one.
use crate::{codec::*, db::Db, disk::guard, fields::{self, Defs, Json, Piece, Spec}, lexer::*, spl::*, store::{Core, Data, Query, Store, View}};
use rustc_hash::{FxHashMap, FxHashSet};
use std::{cell::{OnceCell, RefCell}, cmp::Ordering, collections::BTreeMap, rc::Rc, sync::{atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed}, Arc, Mutex}, time::{Duration, Instant}};
use xxhash_rust::xxh3::xxh3_128;

pub struct Options {
    /// Milliseconds since 1970: what relative times refer to.
    pub now: i64,
    /// Offset of the time zone for day boundaries and for times without a zone, in milliseconds.
    pub tz: i64,
    pub threads: usize,
    /// Rows in the answer; `Answer::truncated` says whether there were more.
    pub max_rows: usize,
    /// Groups, distinct values and sorted rows kept in memory. More than that is an error, never a partial answer.
    pub max_held: usize,
    pub timeout: Option<Duration>,
    pub cancel: Option<Arc<AtomicBool>>,
    pub defs: Defs,
}
impl Default for Options {
    fn default() -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        Options { now, tz: 0, threads: std::thread::available_parallelism().map_or(1, |n| n.get()), max_rows: 10_000, max_held: 5_000_000, timeout: None, cancel: None, defs: Defs::default() }
    }
}
/// Values taken from the log are texts; results of functions are numbers.
#[derive(Clone, Debug)]
pub enum V { Null, Time(i64), Num(Num), Str(Vec<u8>) }
#[derive(Default, Debug)]
pub struct Answer {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<V>>,
    /// What could not be read. The answer covers everything else.
    pub damaged: Vec<String>,
    /// "timeout" or "cancelled": the answer covers only part of the store.
    pub stopped: Option<&'static str>,
    /// There were more rows than `max_rows`.
    pub truncated: bool,
    /// Lines without a time that a time range left out.
    pub untimed: u64,
    pub cells: usize,
    pub cells_read: usize,
    pub bytes_read: u64,
}
impl Answer { pub fn complete(&self) -> bool { self.damaged.is_empty() && self.stopped.is_none() } }

// ---------------------------------------------------------------- values

impl V {
    pub fn text(&self) -> Vec<u8> {
        match self { V::Null => vec![], V::Time(t) => { let mut o = vec![]; write_time(*t, &mut o); o } V::Num(n) => n.to_string().into_bytes(), V::Str(s) => s.clone() }
    }
    fn num(&self) -> Option<Num> { match self { V::Num(n) => Some(*n), V::Str(s) => Num::parse(s), V::Time(t) => Some(Num::exact(*t as i128 * (NANO / 1000))), V::Null => None } }
    fn is_null(&self) -> bool { matches!(self, V::Null) }
    /// Numbers by value, then texts by their bytes, then missing values.
    pub fn cmp(&self, o: &V) -> Ordering {
        match (self, o) { (V::Num(a), V::Num(b)) => return a.cmp(*b), (V::Str(a), V::Str(b)) if a == b => return Ordering::Equal, _ => {} }
        self.cmp_as(self.num(), o, o.num())
    }
    /// The same for values whose numbers are known.
    fn cmp_as(&self, a: Option<Num>, o: &V, b: Option<Num>) -> Ordering {
        let rank = |v: &V, n: &Option<Num>| if v.is_null() { 2 } else { n.is_none() as u8 };
        // "1" and "1.0" are equal as numbers: the text decides, so that the order is always the same.
        rank(self, &a).cmp(&rank(o, &b)).then_with(|| if let (Some(a), Some(b)) = (a, b) { a.cmp(b) } else { Ordering::Equal }).then_with(|| if let (V::Str(a), V::Str(b)) = (self, o) { a.cmp(b) } else { Ordering::Equal })
    }
    fn key(&self, o: &mut Vec<u8>) {
        match self {
            V::Null => o.push(0),
            V::Time(t) => { o.push(1); o.extend_from_slice(&t.to_le_bytes()) }
            V::Num(n) => { o.push(2); put_bytes(o, n.to_string().as_bytes()) }
            V::Str(s) => { o.push(3); put_bytes(o, s) }
        }
    }
    fn from_key(b: &[u8], p: &mut usize) -> V {
        *p += 1;
        match b[*p - 1] {
            0 => V::Null,
            1 => { *p += 8; V::Time(i64::from_le_bytes(b[*p - 8..*p].try_into().unwrap())) }
            2 => V::Num(Num::parse(get_bytes(b, p)).unwrap_or(Num::I(0))),
            _ => V::Str(get_bytes(b, p).to_vec()),
        }
    }
}
fn test_text(t: &Test, v: &[u8]) -> bool {
    match t {
        Test::Any => true,
        Test::Is(x) => v == &x[..],
        Test::IsNot(x) => v != &x[..],
        Test::Like(g) => g.matches(v),
        Test::NotLike(g) => !g.matches(v),
        Test::Order(op, Some(n), _) => Num::parse(v).is_some_and(|x| op.holds(x.cmp(*n))),
        Test::Order(op, None, x) | Test::Text(op, x) => op.holds(v.cmp(&x[..])),
        Test::Num(op, n) => Num::parse(v).map_or(*op == Op::Ne, |x| op.holds(x.cmp(*n))),
    }
}
fn test_value(t: &Test, v: &V) -> bool {
    match (v, t) {
        (V::Str(s), t) => test_text(t, s),
        (V::Time(ms), Test::Num(op, n)) => op.holds(Num::I(*ms).cmp(*n)),
        (V::Num(x), Test::Num(op, n) | Test::Order(op, Some(n), _)) => op.holds(x.cmp(*n)),
        (V::Num(x), Test::Text(op, s)) if Num::parse(s).is_some() => op.holds(x.cmp(Num::parse(s).unwrap())),
        (v, t) => test_text(t, &v.text()),
    }
}
fn compare(a: &V, op: Op, b: &V) -> u8 {
    if a.is_null() || b.is_null() { return 2 }
    op.holds(match (a.num(), b.num()) { (Some(x), Some(y)) => x.cmp(y), _ => a.text().cmp(&b.text()) }) as u8
}

// ---------------------------------------------------------------- conditions

/// A condition with field names replaced by numbers. Results are 0 no, 1 yes, 2 unknown.
enum X { Const(u8), And(Vec<X>), Or(Vec<X>), Not(Box<X>), Test(usize, Test, u8, usize), Fields(usize, Op, usize), Null(usize), Text(Query, usize), Word(Word, usize), Time(i64, i64) }
#[derive(Default)]
struct Names { v: Vec<String>, tests: usize }
impl Names {
    fn of(&mut self, n: &str) -> usize { self.v.iter().position(|x| x == n).unwrap_or_else(|| { self.v.push(n.into()); self.v.len() - 1 }) }
    fn compile(&mut self, e: &Expr) -> X {
        self.tests += 1;
        let id = self.tests;
        match e {
            Expr::All => X::Const(1),
            Expr::Const(b) => X::Const(*b as u8),
            Expr::And(v) => X::And(v.iter().map(|e| self.compile(e)).collect()),
            Expr::Or(v) => X::Or(v.iter().map(|e| self.compile(e)).collect()),
            Expr::Not(e) => X::Not(self.compile(e).into()),
            Expr::Test { field, test, strict } => X::Test(self.of(field), test.clone(), if *strict { 2 } else { 0 }, id),
            Expr::Fields(a, op, b) => X::Fields(self.of(a), *op, self.of(b)),
            Expr::Null(f) => X::Null(self.of(f)),
            Expr::Text(t) => X::Text(Query::new(t), id),
            Expr::Word(w) => X::Word(w.clone(), id),
            Expr::Time(a, b) => X::Time(*a, *b),
        }
    }
}
impl X {
    /// For rows of a table.
    fn row(&self, get: &dyn Fn(usize) -> V) -> u8 {
        match self {
            X::Const(c) => *c,
            X::And(v) => v.iter().fold(1, |a, x| and(a, x.row(get))),
            X::Or(v) => v.iter().fold(0, |a, x| or(a, x.row(get))),
            X::Not(x) => not(x.row(get)),
            X::Test(f, t, miss, _) => match get(*f) { V::Null => *miss, v => test_value(t, &v) as u8 },
            X::Fields(a, op, b) => compare(&get(*a), *op, &get(*b)),
            X::Null(f) => get(*f).is_null() as u8,
            X::Text(..) | X::Word(..) | X::Time(..) => unreachable!("only in the first stage"),
        }
    }
}
fn and(a: u8, b: u8) -> u8 { if a == 0 || b == 0 { 0 } else { a.max(b) } }
fn or(a: u8, b: u8) -> u8 { if a == 1 || b == 1 { 1 } else { a.max(b) } }
fn not(a: u8) -> u8 { [1, 0, 2][a as usize] }
/// Results for all rows of a frame.
enum M { All(u8), Rows(Vec<u8>) }
impl M {
    fn zip(self, o: M, f: impl Fn(u8, u8) -> u8) -> M {
        match (self, o) {
            (M::All(a), M::All(b)) => M::All(f(a, b)),
            (M::All(a), M::Rows(mut v)) | (M::Rows(mut v), M::All(a)) => { v.iter_mut().for_each(|x| *x = f(*x, a)); M::Rows(v) }
            (M::Rows(mut v), M::Rows(w)) => { v.iter_mut().zip(w).for_each(|(x, y)| *x = f(*x, y)); M::Rows(v) }
        }
    }
}

// ---------------------------------------------------------------- frames: rows with one skeleton

/// The values of a shared dictionary as one kind of field reads them. Numbers become text only if someone asks.
struct Dict { id: usize, n: usize, d: Data, text: OnceCell<Strs>, miss: Option<Vec<bool>>, ints: OnceCell<Option<(Vec<i64>, i64)>>, nums: OnceCell<Vec<Option<Num>>> }
impl Dict {
    fn s(&self) -> &Strs {
        if let Data::Str(s) = &self.d { return s }
        self.text.get_or_init(|| {
            let mut s = Strs::new();
            match &self.d { Data::Int(v) => for &x in v { put_int(x, &mut s.buf); s.end() }, Data::Time(v) => for &x in v { write_time(x, &mut s.buf); s.end() }, _ => unreachable!() }
            s
        })
    }
    fn missing(&self, i: usize) -> bool { self.miss.as_ref().is_some_and(|m| m[i]) }
    fn nums(&self) -> &[Option<Num>] {
        self.nums.get_or_init(|| match &self.d { Data::Int(v) => v.iter().map(|&x| Some(Num::I(x))).collect(), Data::Str(s) => (0..self.n).map(|i| if self.missing(i) { None } else { Num::parse(s.get(i)) }).collect(), _ => vec![None; self.n] })
    }
    /// The values and their largest magnitude, if all are integers.
    fn ints(&self) -> Option<(&[i64], i64)> {
        let i = self.ints.get_or_init(|| { let v = if let Data::Int(v) = &self.d { v.clone() } else { self.nums().iter().map(|n| if let Some(Num::I(i)) = n { Some(*i) } else { None }).collect::<Option<Vec<_>>>()? }; let m = largest(&v); Some((v, m)) });
        i.as_ref().map(|x| (&x.0[..], x.1))
    }
    fn v(&self, i: usize) -> V { if self.missing(i) { V::Null } else { V::Str(self.s().get(i).to_vec()) } }
}
fn largest(v: &[i64]) -> i64 { v.iter().fold(0, |a, x| a.max(x.saturating_abs())) }
enum D { Missing, Const(Vec<u8>), Dict(usize, Rc<Dict>), Int(Vec<i64>), /** a time as the text of a field */ Time(Vec<i64>), /** `_time` */ Ms(Vec<i64>), /** `_pos` */ Pos(Vec<i64>), Str(Strs) }
struct Col { d: D, null: Option<Vec<bool>> }
impl From<D> for Col { fn from(d: D) -> Col { Col { d, null: None } } }

/// Lines kept as text: those that fit no group, and those not in a part yet.
struct Lines { skel: Vec<u8>, nos: Vec<u32>, nc: usize, toks: Vec<(u32, u32)>, span: Vec<(u32, u32)> }
fn split_lines(buf: &[u8]) -> Vec<Lines> {
    let mut at: FxHashMap<Vec<u8>, usize> = Default::default();
    let (mut out, mut p, mut no): (Vec<Lines>, usize, u32) = (vec![], 0, 0);
    let (mut skel, mut toks) = (vec![], vec![]);
    while p < buf.len() {
        let e = memchr::memchr(b'\n', &buf[p..]).map_or(buf.len(), |x| p + x);
        skel.clear();
        toks.clear();
        lex_any(&buf[p..e], &mut skel, &mut toks);
        let k = match at.get(&skel) { Some(&k) => k, None => { at.insert(skel.clone(), out.len()); out.push(Lines { skel: skel.clone(), nos: vec![], nc: toks.len(), toks: vec![], span: vec![] }); out.len() - 1 } };
        let l = &mut out[k];
        l.nos.push(no);
        l.span.push((p as u32, e as u32));
        l.toks.extend(toks.iter().map(|&(a, b)| (a + p as u32, b + p as u32)));
        no += 1;
        p = e + 1;
    }
    out
}

struct Resolved { fields: Vec<Option<Spec>>, time: Option<fields::TimeHole> }
/// What a cell shares between its frames.
struct Cell<'a> {
    st: Option<(&'a Store, usize)>,
    view: Option<View<'a>>,
    text: Rc<Vec<u8>>,
    at: Option<u64>,
    dicts: RefCell<Vec<((u16, usize), Rc<Dict>)>>,
    memo: RefCell<FxHashMap<(usize, usize), Rc<Vec<u8>>>>,
    hits: RefCell<FxHashMap<usize, Rc<Vec<Vec<u32>>>>>,
    order: OnceCell<Vec<Vec<u32>>>,
    starts: OnceCell<Vec<u32>>,
}
impl Cell<'_> {
    /// Line numbers of the raw lines, then of the rows of each group.
    fn order(&self) -> &[Vec<u32>] {
        self.order.get_or_init(|| {
            let v = self.view.as_ref().unwrap();
            let mut o: Vec<Vec<u32>> = std::iter::once(0).chain((0..v.groups()).map(|g| v.rows(g))).map(Vec::with_capacity).collect();
            v.order().iter().enumerate().for_each(|(i, &g)| o[g as usize].push(i as u32));
            o
        })
    }
    /// Offset of every line of the cell.
    fn starts(&self) -> &[u32] {
        self.starts.get_or_init(|| {
            let mut b = vec![];
            let t = match self.st { Some((s, ci)) => { s.decode_cell(ci, &mut b).unwrap_or_else(|e| crate::disk::corrupt(e)); &b } None => &*self.text };
            std::iter::once(0).chain(memchr::memchr_iter(b'\n', t).map(|i| i as u32 + 1)).collect()
        })
    }
    /// Dictionary `k` as read by variant `kind`; `make` turns an entry into the field's value.
    fn dict(&self, k: u16, kind: usize, make: impl FnOnce(Data) -> (Data, Option<Vec<bool>>)) -> Rc<Dict> {
        if let Some(d) = self.dicts.borrow().iter().find(|d| d.0 == (k, kind)) { return d.1.clone() }
        let (d, miss) = make(self.view.as_ref().unwrap().class(k));
        let n = match &d { Data::Str(s) => s.len(), Data::Int(v) | Data::Time(v) => v.len(), _ => unreachable!() };
        let d = Rc::new(Dict { id: self.dicts.borrow().len(), n, d, text: OnceCell::new(), miss, ints: OnceCell::new(), nums: OnceCell::new() });
        self.dicts.borrow_mut().push(((k, kind), d.clone()));
        d
    }
}
enum Src { Group(usize), Text(Lines) }
struct Frame<'c, 'a> { c: &'c Cell<'a>, p: &'c Plan, n: usize, r: Rc<Resolved>, src: Src, cols: RefCell<Vec<Option<Rc<Col>>>> }
/// Read access to a column by row.
enum Get<'c> { Col(&'c Col), Coded(&'c Dict, Rc<Vec<u32>>) }
impl Get<'_> {
    fn v(&self, r: usize) -> V {
        match self {
            Get::Coded(d, k) => d.v(k[r] as usize),
            Get::Col(c) => {
                if c.null.as_ref().is_some_and(|n| n[r]) { return V::Null }
                match &c.d {
                    D::Missing => V::Null, D::Const(v) => V::Str(v.clone()), D::Int(v) => V::Str(v[r].to_string().into_bytes()), D::Str(s) => V::Str(s.get(r).to_vec()),
                    D::Time(v) => V::Str(V::Time(v[r]).text()), D::Ms(v) => V::Time(v[r]), D::Pos(v) => V::Num(Num::I(v[r])), D::Dict(..) => unreachable!(),
                }
            }
        }
    }
    fn put(&self, r: usize, o: &mut Vec<u8>) {
        match self {
            Get::Coded(d, k) => o.extend_from_slice(d.s().get(k[r] as usize)),
            Get::Col(Col { d: D::Str(s), .. }) => o.extend_from_slice(s.get(r)),
            Get::Col(Col { d: D::Const(v), .. }) => o.extend_from_slice(v),
            g => o.extend(g.v(r).text()),
        }
    }
}
const RAW: usize = 0; // variant numbers of `Cell::dict`: raw, string, scalar, then parts by field number
impl<'c> Frame<'c, '_> {
    fn view(&self) -> &View<'_> { self.c.view.as_ref().unwrap() }
    fn codes(&self, hole: usize) -> Rc<Vec<u32>> { let Src::Group(g) = self.src else { unreachable!() }; self.view().codes(g, hole) }
    fn get<'x>(&self, c: &'x Col) -> Get<'x> { if let D::Dict(h, d) = &c.d { Get::Coded(d, self.codes(*h)) } else { Get::Col(c) } }
    fn col(&self, f: usize) -> Rc<Col> {
        if let Some(c) = &self.cols.borrow()[f] { return c.clone() }
        let c = Rc::new(match &self.p.names[f][..] {
            "_time" => self.time(),
            "_raw" => D::Str(self.lines(None)).into(),
            "_pos" => match self.c.at { None => D::Missing.into(), Some(at) => { let s = self.c.starts(); D::Pos((0..self.n).map(|r| (at + s[self.line(r) as usize] as u64) as i64).collect()).into() } },
            _ => match &self.r.fields[f] { None => D::Missing.into(), Some(s) => self.spec(s, f) },
        });
        self.cols.borrow_mut()[f] = Some(c.clone());
        c
    }
    fn line(&self, r: usize) -> u32 {
        match &self.src { Src::Group(g) => self.c.order()[g + 1][r], Src::Text(l) => if self.c.view.is_some() { self.c.order()[0][l.nos[r] as usize] } else { l.nos[r] } }
    }
    fn lines(&self, rows: Option<&[u32]>) -> Strs {
        match &self.src {
            Src::Group(g) => self.view().lines(*g, rows),
            Src::Text(l) => {
                let mut s = Strs::new();
                let mut put = |r: usize| { let (a, b) = l.span[r]; s.buf.extend_from_slice(&self.c.text[a as usize..b as usize]); s.end() };
                match rows { Some(w) => w.iter().for_each(|&r| put(r as usize)), None => (0..self.n).for_each(put) }
                s
            }
        }
    }
    /// Values of one hole, read as JSON if asked to.
    fn hole(&self, h: usize, json: Json) -> Col {
        let fix = |s: Strs| -> (Strs, Option<Vec<bool>>) {
            match json {
                Json::String if memchr::memchr(b'\\', &s.buf).is_some() => {
                    let mut o = Strs::new();
                    for i in 0..s.len() { let v = s.get(i); match fields::unescape(v) { Some(x) => o.buf.extend(x), None => o.buf.extend_from_slice(v) } o.end() }
                    (o, None)
                }
                Json::Scalar => { let m: Vec<bool> = (0..s.len()).map(|i| s.get(i) == b"null").collect(); let any = m.contains(&true); (s, any.then_some(m)) }
                _ => (s, None),
            }
        };
        match &self.src {
            Src::Group(g) => match self.view().col(*g, h) {
                Data::Class(k) => D::Dict(h, self.c.dict(k, match json { Json::No => RAW, Json::String => 1, Json::Scalar => 2 }, |d| match d { Data::Str(s) => { let (s, m) = fix(s); (Data::Str(s), m) } d => (d, None) })).into(),
                Data::Const(v) => if json == Json::Scalar && v == b"null" { D::Missing } else { D::Const(if json == Json::String { fields::unescape(&v).unwrap_or(v) } else { v }) }.into(),
                Data::Int(v) => D::Int(v).into(),
                Data::Time(v) => D::Time(v).into(),
                Data::Str(s) => { let (s, null) = fix(s); Col { d: D::Str(s), null } }
            },
            Src::Text(l) => {
                let mut s = Strs::new();
                for t in l.toks[h..].iter().step_by(l.nc) { s.buf.extend_from_slice(&self.c.text[t.0 as usize..t.1 as usize]); s.end() }
                let (s, null) = fix(s);
                Col { d: D::Str(s), null }
            }
        }
    }
    fn spec(&self, s: &Spec, f: usize) -> Col {
        match s {
            Spec::Pieces(p, json) => {
                if let [Piece::Hole(h)] = p[..] { return self.hole(h, *json) }
                let cols: Vec<Col> = p.iter().map(|x| match x { Piece::Lit(l) => D::Const(l.clone()).into(), Piece::Hole(h) => self.hole(*h, Json::No) }).collect();
                let get: Vec<Get> = cols.iter().map(|c| self.get(c)).collect();
                let mut o = Strs::new();
                for r in 0..self.n { get.iter().for_each(|g| g.put(r, &mut o.buf)); o.end() }
                D::Str(o).into()
            }
            Spec::Part(base, of, name) => {
                let cut = |s: &Strs, miss: &dyn Fn(usize) -> bool| -> (Strs, Option<Vec<bool>>) {
                    let (mut o, mut m) = (Strs::new(), vec![]);
                    for i in 0..s.len() {
                        let v = if miss(i) { None } else { self.p.defs.part(of, name, s.get(i)) };
                        if let Some(v) = v { o.buf.extend_from_slice(v) }
                        m.push(v.is_none());
                        o.end();
                    }
                    (o, Some(m))
                };
                let b = self.spec(base, f);
                match &b.d {
                    D::Missing => D::Missing.into(),
                    D::Const(v) => self.p.defs.part(of, name, v).map_or(D::Missing, |v| D::Const(v.to_vec())).into(),
                    D::Dict(h, d) => { let Src::Group(g) = self.src else { unreachable!() }; let Data::Class(k) = self.view().col(g, *h) else { unreachable!() }; D::Dict(*h, self.c.dict(k, 3 + f, |_| { let (s, m) = cut(d.s(), &|i| d.missing(i)); (Data::Str(s), m) })).into() }
                    _ => { let g = self.get(&b); let mut s = Strs::new(); for r in 0..self.n { g.put(r, &mut s.buf); s.end() } let (s, m) = cut(&s, &|i| b.null.as_ref().is_some_and(|n| n[i])); Col { d: D::Str(s), null: m } }
                }
            }
        }
    }
    fn time(&self) -> Col {
        let parsed = |f: &dyn Fn(&[u8]) -> Option<i64>, c: &Col| -> Col {
            let t: Vec<Option<i64>> = match &c.d {
                D::Missing => return D::Missing.into(),
                D::Dict(h, d) => { let v: Vec<Option<i64>> = (0..d.n).map(|i| if d.missing(i) { None } else { f(d.s().get(i)) }).collect(); self.codes(*h).iter().map(|&k| v[k as usize]).collect() }
                _ => { let g = self.get(c); let mut b = vec![]; (0..self.n).map(|r| { b.clear(); g.put(r, &mut b); f(&b) }).collect() }
            };
            let null = t.iter().any(|x| x.is_none()).then(|| t.iter().map(|x| x.is_none()).collect());
            Col { d: D::Ms(t.into_iter().map(|x| x.unwrap_or(0)).collect()), null }
        };
        let (c, f): (Col, Box<dyn Fn(&[u8]) -> Option<i64>>) = match (&self.p.defs.time, &self.r.time) {
            (Some(_), _) => (match &self.r.fields[self.p.time_field] { None => D::Missing.into(), Some(s) => self.spec(s, self.p.time_field) }, Box::new(fields::parse_when)),
            (None, Some(h)) => (self.hole(h.hole, Json::No), Box::new(|v: &[u8]| h.parse(v))),
            (None, None) => return D::Missing.into(),
        };
        if let D::Time(v) = c.d { return Col { d: D::Ms(v), null: c.null } }
        parsed(&*f, &c)
    }

    // --- conditions
    fn eval(&self, x: &X) -> M {
        match x {
            X::Const(c) => M::All(*c),
            X::And(v) => { let mut m = M::All(1); for x in v { if matches!(m, M::All(0)) { break } m = m.zip(self.eval(x), and) } m }
            X::Or(v) => { let mut m = M::All(0); for x in v { if matches!(m, M::All(1)) { break } m = m.zip(self.eval(x), or) } m }
            X::Not(x) => match self.eval(x) { M::All(a) => M::All(not(a)), M::Rows(mut v) => { v.iter_mut().for_each(|x| *x = not(*x)); M::Rows(v) } },
            X::Test(f, t, miss, id) => {
                if let Some(Spec::Pieces(p, _)) = &self.r.fields[*f] {
                    match (&p[..], t, &self.src) {
                        // Addresses and ids are compared as stored.
                        ([Piece::Hole(h)], Test::Is(v), Src::Group(g)) => if let Some(hit) = self.view().equal(*g, *h, &Needle::new(v)) {
                            if hit.is_empty() && !matches!(self.view().col(*g, *h), Data::Str(_)) { return M::All(0) }
                            if !hit.is_empty() { let mut m = vec![0; self.n]; hit.iter().for_each(|&r| m[r as usize] = 1); return M::Rows(m) }
                        },
                        // A text without delimiters cannot reach across the fixed text between two values.
                        ([_, _, ..], Test::Like(g), _) if g.contains().is_some_and(|l| !l.iter().any(|&c| is_delim(c))) && p.windows(2).all(|w| !matches!(w, [Piece::Hole(_), Piece::Hole(_)])) => {
                            let mut m = M::All(0);
                            for h in p { if let Piece::Hole(h) = h { m = m.zip(self.test(&self.hole(*h, Json::No), t, *miss, *id), or) } }
                            return m;
                        }
                        _ => {}
                    }
                }
                self.test(&self.col(*f), t, *miss, *id)
            }
            X::Null(f) => {
                let c = self.col(*f);
                match (&c.d, &c.null) {
                    (D::Missing, _) => M::All(1),
                    (D::Dict(h, d), _) => match &d.miss { None => M::All(0), Some(m) => M::Rows(self.codes(*h).iter().map(|&k| m[k as usize] as u8).collect()) },
                    (_, None) => M::All(0),
                    (_, Some(n)) => M::Rows(n.iter().map(|&x| x as u8).collect()),
                }
            }
            X::Fields(a, op, b) => { let (a, b) = (self.col(*a), self.col(*b)); let (a, b) = (self.get(&a), self.get(&b)); M::Rows((0..self.n).map(|r| compare(&a.v(r), *op, &b.v(r))).collect()) }
            X::Text(q, id) => match &self.src {
                Src::Group(g) => {
                    let h = self.c.hits.borrow().get(id).cloned();
                    let h = h.unwrap_or_else(|| { let h = Rc::new(self.view().hits(q)); self.c.hits.borrow_mut().insert(*id, h.clone()); h });
                    if h[*g].is_empty() { return M::All(0) }
                    let mut m = vec![0; self.n];
                    h[*g].iter().for_each(|&r| m[r as usize] = 1);
                    M::Rows(m)
                }
                Src::Text(l) => M::Rows(l.span.iter().map(|&(a, b)| q.line(&self.c.text[a as usize..b as usize]) as u8).collect()),
            },
            X::Word(w, id) => {
                let n = match &self.src { Src::Group(g) => memchr::memchr_iter(HOLE, self.view().skel(*g)).count(), Src::Text(l) => l.nc };
                let mut m = M::All(0);
                for h in 0..n { if matches!(m, M::All(1)) { break } m = m.zip(self.each(&self.hole(h, Json::No), &|v| w.matches(v), 0, *id), or) }
                m
            }
            X::Time(a, b) => {
                let f = self.p.names.iter().position(|n| n == "_time").unwrap();
                let c = self.col(f);
                match (&c.d, &c.null) {
                    (D::Ms(v), None) => M::Rows(v.iter().map(|t| (a <= t && t < b) as u8).collect()),
                    (D::Ms(v), Some(n)) => M::Rows(v.iter().zip(n).map(|(t, n)| (a <= t && t < b && !n) as u8).collect()),
                    _ => M::All(0),
                }
            }
        }
    }
    /// Apply `f` to every value, but only once to an entry of a shared dictionary.
    fn each(&self, c: &Col, f: &dyn Fn(&[u8]) -> bool, miss: u8, id: usize) -> M { self.entries(c, f, &|d| (0..d.n).map(|i| f(d.s().get(i)) as u8).collect(), miss, id) }
    /// `all`: how to test a whole dictionary.
    fn entries(&self, c: &Col, f: &dyn Fn(&[u8]) -> bool, all: &dyn Fn(&Dict) -> Vec<u8>, miss: u8, id: usize) -> M {
        let mut v: Vec<u8> = match &c.d {
            D::Missing => return M::All(miss),
            D::Const(v) => return M::All(f(v) as u8),
            D::Dict(h, d) => {
                let on = self.c.memo.borrow().get(&(id, d.id)).cloned();
                let on = on.unwrap_or_else(|| {
                    let o: Rc<Vec<u8>> = { let mut o = all(d); if let Some(m) = &d.miss { o.iter_mut().zip(m).for_each(|(x, &m)| if m { *x = miss }) } Rc::new(o) };
                    self.c.memo.borrow_mut().insert((id, d.id), o.clone());
                    o
                });
                let Src::Group(g) = self.src else { unreachable!() };
                let (ids, _) = self.view().used(g, *h);
                let first = on[ids[0] as usize];
                if ids.iter().all(|&i| on[i as usize] == first) { return M::All(first) }
                return M::Rows(self.codes(*h).iter().map(|&k| on[k as usize]).collect());
            }
            D::Str(s) => (0..self.n).map(|r| f(s.get(r)) as u8).collect(),
            _ => { let g = self.get(c); let mut b = vec![]; (0..self.n).map(|r| { b.clear(); g.put(r, &mut b); f(&b) as u8 }).collect() }
        };
        if let Some(n) = &c.null { v.iter_mut().zip(n).for_each(|(x, &n)| if n { *x = miss }) }
        M::Rows(v)
    }
    fn test(&self, c: &Col, t: &Test, miss: u8, id: usize) -> M {
        let ints = |v: &[i64], op: Op, n: i64| -> Vec<u8> {
            match op { Op::Eq => v.iter().map(|&x| (x == n) as u8).collect(), Op::Ne => v.iter().map(|&x| (x != n) as u8).collect(), Op::Lt => v.iter().map(|&x| (x < n) as u8).collect(), Op::Le => v.iter().map(|&x| (x <= n) as u8).collect(), Op::Gt => v.iter().map(|&x| (x > n) as u8).collect(), Op::Ge => v.iter().map(|&x| (x >= n) as u8).collect() }
        };
        let mut v = match (&c.d, t) {
            (D::Int(v) | D::Pos(v) | D::Ms(v), Test::Num(op, Num::I(n)) | Test::Order(op, Some(Num::I(n)), _)) => ints(v, *op, *n),
            (D::Int(v) | D::Pos(v), Test::Is(x)) => match parse_int(x) { Some(n) => ints(v, Op::Eq, n as i64), None => return M::All(0) },
            (D::Ms(_) | D::Pos(_), _) => { let g = Get::Col(c); (0..self.n).map(|r| match g.v(r) { V::Null => miss, v => test_value(t, &v) as u8 }).collect() }
            (D::Int(_), Test::Like(g)) if g.contains().is_some_and(|l| !l.iter().all(|c| c.is_ascii_digit())) => return M::All(0),
            (D::Str(s), Test::Like(g)) if g.contains().is_some() => find_all(s, g.contains().unwrap()),
            (D::Dict(..), Test::Like(g)) if g.contains().is_some() => {
                let l = g.contains().unwrap();
                let all = |d: &Dict| if matches!(d.d, Data::Int(_)) && !l.iter().all(|c| c.is_ascii_digit()) { vec![0; d.n] } else { find_all(d.s(), l) };
                return self.entries(c, &|v| g.matches(v), &all, miss, id);
            }
            (D::Dict(_, d), Test::Num(op, Num::I(n)) | Test::Order(op, Some(Num::I(n)), _)) if matches!(d.d, Data::Int(_)) => return self.entries(c, &|_| false, &|d| ints(d.ints().unwrap().0, *op, *n), miss, id),
            _ => return self.each(c, &|v| test_text(t, v), miss, id),
        };
        if let Some(n) = &c.null { v.iter_mut().zip(n).for_each(|(x, &n)| if n { *x = miss }) }
        M::Rows(v)
    }
}

/// Which values contain `l`? One pass over all of them; a hit is then assigned to its value.
fn find_all(s: &Strs, l: &[u8]) -> Vec<u8> {
    let (mut m, mut r, mut from) = (vec![0u8; s.len()], 0, 0);
    let f = memchr::memmem::Finder::new(l);
    while let Some(i) = f.find(&s.buf[from..]).map(|i| i + from) {
        while s.off[r + 1] as usize <= i { r += 1 }
        // A hit that reaches into the next value is none.
        if i + l.len() <= s.off[r + 1] as usize { m[r] = 1; from = s.off[r + 1] as usize } else { from = i + 1 }
    }
    m
}

// ---------------------------------------------------------------- aggregation

#[derive(Clone, Default, Debug)]
struct Total { int: i128, nano: i128, f: f64, n: u64 }
impl Total {
    fn add(&mut self, x: Num) { self.n += 1; match x { Num::I(i) => self.int += i as i128, Num::D(d) => self.nano += d, Num::F(f) => self.f += f } }
    fn merge(&mut self, o: &Total) { self.int += o.int; self.nano += o.nano; self.f += o.f; self.n += o.n }
    fn exact(&self) -> i128 { self.int * NANO + self.nano }
}
#[derive(Clone, Debug)]
enum St { Count(u64), Sum(Total), Avg(Total), Min(Option<V>), Max(Option<V>), Dc(FxHashSet<u128>) }
impl St {
    fn new(f: Func) -> St { match f { Func::Count => St::Count(0), Func::Sum => St::Sum(Total::default()), Func::Avg => St::Avg(Total::default()), Func::Min => St::Min(None), Func::Max => St::Max(None), Func::Dc => St::Dc(Default::default()) } }
    fn better(&mut self, v: V) {
        let (o, want) = match self { St::Min(o) => (o, Ordering::Less), St::Max(o) => (o, Ordering::Greater), _ => unreachable!() };
        if o.as_ref().is_none_or(|x| v.cmp(x) == want) { *o = Some(v) }
    }
    fn add(&mut self, v: &V) {
        if v.is_null() { return }
        match self {
            St::Count(n) => *n += 1,
            St::Sum(t) | St::Avg(t) => if let Some(x) = v.num() { t.add(x) },
            St::Dc(s) => { s.insert(xxh3_128(&v.text())); }
            _ => self.better(v.clone()),
        }
    }
    fn merge(&mut self, o: St) {
        match (&mut *self, o) {
            (St::Count(a), St::Count(b)) => *a += b,
            (St::Sum(a), St::Sum(b)) | (St::Avg(a), St::Avg(b)) => a.merge(&b),
            (St::Dc(a), St::Dc(mut b)) => { if b.len() > a.len() { std::mem::swap(a, &mut b) } a.extend(b) }
            (St::Min(_), St::Min(Some(v))) | (St::Max(_), St::Max(Some(v))) => self.better(v),
            _ => {}
        }
    }
    fn result(&self) -> V {
        match self {
            St::Count(n) => V::Num(Num::I(*n as i64)),
            St::Sum(t) if t.n == 0 => V::Null,
            St::Sum(t) => V::Num(if t.f == 0.0 { Num::exact(t.exact()) } else { Num::F(t.exact() as f64 / 1e9 + t.f) }),
            St::Avg(t) if t.n == 0 => V::Null,
            St::Avg(t) => V::Num(Num::F((t.exact() as f64 / 1e9 + t.f) / t.n as f64)),
            St::Min(v) | St::Max(v) => match v { None => V::Null, Some(V::Str(s)) => Num::parse(s).map_or_else(|| V::Str(s.clone()), V::Num), Some(v) => v.clone() },
            St::Dc(s) => V::Num(Num::I(s.len() as i64)),
        }
    }
}
type Groups = FxHashMap<Vec<u8>, Vec<St>>;

/// Values of a group key, by code.
enum KeyVals { One(V), Dict(Rc<Dict>), List(Vec<V>), /** start of interval 0 and length */ Span(i64, i64) }
impl KeyVals { fn v(&self, i: usize) -> V { match self { KeyVals::One(v) => v.clone(), KeyVals::Dict(d) => d.v(i), KeyVals::List(l) => l[i].clone(), KeyVals::Span(a, s) => V::Time(a + i as i64 * s) } } }
/// Partial results of one cell. A group is a combination of key codes, or an entry of `rep` if there would be too many.
struct Acc { keys: Vec<KeyVals>, cards: Vec<usize>, rep: Option<Vec<Vec<u32>>>, rows: Vec<u32>, arrs: Vec<Arr> }
enum Arr {
    /// All rows of the group.
    Rows,
    Count(Vec<u32>),
    Sum { v: Vec<(i64, u64)>, bound: i128, rest: Option<Vec<Total>> },
    Best { max: bool, int: Vec<i64>, any: Option<Vec<St>> },
    Dc { codes: Vec<(Rc<Dict>, Vec<u64>)>, hashes: Vec<(u32, u128)> },
}
impl Acc {
    fn new(keys: Vec<KeyVals>, cards: Vec<usize>, rep: Option<Vec<Vec<u32>>>, n: usize, aggs: &[(Func, Option<usize>)]) -> Acc {
        let arrs = aggs.iter().map(|&(f, c)| match f {
            Func::Count => if c.is_none() { Arr::Rows } else { Arr::Count(vec![0; n]) },
            Func::Sum | Func::Avg => Arr::Sum { v: vec![(0, 0); n], bound: 0, rest: None },
            Func::Min => Arr::Best { max: false, int: vec![i64::MAX; n], any: None },
            Func::Max => Arr::Best { max: true, int: vec![i64::MIN; n], any: None },
            Func::Dc => Arr::Dc { codes: vec![], hashes: vec![] },
        }).collect();
        Acc { keys, cards, rep, rows: vec![0; n], arrs }
    }
    fn flush(self, aggs: &[(Func, Option<usize>)], keep_null: bool, out: &mut Groups, held: &AtomicUsize) {
        let mut key = vec![];
        let mut slot: FxHashMap<u32, Vec<u8>> = Default::default();
        let dc = self.arrs.iter().any(|a| matches!(a, Arr::Dc { .. }));
        let before = out.len();
        let mut codes = vec![0; self.keys.len()];
        for g in 0..self.rows.len() {
            if self.rows[g] == 0 { continue }
            key.clear();
            let mut x = g;
            for k in (0..self.keys.len()).rev() { match &self.rep { Some(r) => codes[k] = r[k][g] as usize, None => { codes[k] = x % self.cards[k]; x /= self.cards[k] } } }
            let mut null = false;
            for (k, &c) in self.keys.iter().zip(&codes) {
                // The common case without a copy of the text.
                if let KeyVals::Dict(d) = k { if !d.missing(c) { key.push(3); put_bytes(&mut key, d.s().get(c)); continue } }
                let v = k.v(c);
                null |= v.is_null();
                v.key(&mut key);
            }
            if null && !keep_null { continue }
            if dc { slot.insert(g as u32, key.clone()); }
            let group = match out.get_mut(&key) { Some(g) => g, None => out.entry(key.clone()).or_insert_with(|| aggs.iter().map(|a| St::new(a.0)).collect()) };
            for (st, a) in group.iter_mut().zip(&self.arrs) {
                match (st, a) {
                    (St::Count(n), Arr::Rows) => *n += self.rows[g] as u64,
                    (St::Count(n), Arr::Count(v)) => *n += v[g] as u64,
                    (St::Sum(t) | St::Avg(t), Arr::Sum { v, rest, .. }) => { t.int += v[g].0 as i128; t.n += v[g].1; if let Some(r) = rest { t.merge(&r[g]) } }
                    (st @ (St::Min(_) | St::Max(_)), Arr::Best { max, int, any }) => {
                        if int[g] != if *max { i64::MIN } else { i64::MAX } { st.better(V::Num(Num::I(int[g]))) }
                        if let Some(a) = any { st.merge(a[g].clone()) }
                    }
                    _ => {}
                }
            }
        }
        let mut new = out.len() - before;
        for (i, a) in self.arrs.into_iter().enumerate() {
            let Arr::Dc { codes, hashes } = a else { continue };
            let mut put = |g: u32, h: u128| if let Some(k) = slot.get(&g) { if let St::Dc(s) = &mut out.get_mut(k).unwrap()[i] { new += s.insert(h) as usize } };
            for (d, mut p) in codes {
                p.sort_unstable();
                p.dedup();
                let mut h: FxHashMap<u32, u128> = Default::default();
                for x in p { let c = x as u32; if !d.missing(c as usize) { put((x >> 32) as u32, *h.entry(c).or_insert_with(|| xxh3_128(d.s().get(c as usize)))) } }
            }
            hashes.into_iter().for_each(|(g, h)| put(g, h));
        }
        held.fetch_add(new, Relaxed);
    }
}

/// The aggregation that runs inside the cells.
struct AggPlan { keys: Vec<usize>, span: Option<(i64, i64)>, aggs: Vec<(Func, Option<usize>)>, keep_null: bool }
const DENSE: usize = 1 << 18;
#[derive(Default)]
struct Accs { shared: Vec<(Vec<u8>, Acc)>, own: Vec<Acc> }

/// Selected rows (None: all).
type Sel = Option<Vec<u32>>;
macro_rules! rows { ($n:expr, $sel:expr, $g:expr, |$r:ident, $k:ident| $b:expr) => { match ($sel, $g) {
    (None, None) => { let $k = 0usize; for $r in 0..$n { $b } }
    (None, Some(g)) => for ($r, &k) in g.iter().enumerate() { let $k = k as usize; $b },
    (Some(s), None) => { let $k = 0usize; for &r in s.iter() { let $r = r as usize; $b } }
    (Some(s), Some(g)) => for (&r, &k) in s.iter().zip(g.iter()) { let ($r, $k) = (r as usize, k as usize); $b },
} } }
impl Frame<'_, '_> {
    fn aggregate(&self, a: &AggPlan, sel: &Sel, times: Option<(i64, i64)>, out: &mut Accs) {
        let n = self.n;
        let m = sel.as_ref().map_or(n, |s| s.len());
        let cols: Vec<Rc<Col>> = a.keys.iter().map(|&f| self.col(f)).collect();
        if !a.keep_null && cols.iter().any(|c| matches!(c.d, D::Missing)) { return }
        let mut sig = vec![];
        let mut share = true;
        // The number of rows per value may already be part of the rules.
        if let (None, None, [c], true) = (sel, a.span, &cols[..], a.aggs.iter().all(|x| x.0 == Func::Count && x.1.is_none())) {
            if let (D::Dict(h, d), Src::Group(g)) = (&c.d, &self.src) {
                if let (ids, Some(counts)) = self.view().used(*g, *h) {
                    put_var(&mut sig, d.id as u64 * 2);
                    let acc = out.shared(sig, || (vec![KeyVals::Dict(d.clone())], vec![d.n]), d.n, a);
                    ids.iter().zip(counts).for_each(|(&i, &c)| acc.rows[i as usize] += c);
                    return;
                }
            }
        }
        let mut keys: Vec<KeyVals> = vec![];
        let mut cards: Vec<usize> = vec![];
        let mut codes: Vec<Option<Rc<Vec<u32>>>> = vec![]; // for all rows
        if let Some((span, off)) = a.span {
            let c = self.col(self.p.time_col);
            let D::Ms(t) = &c.d else { return };
            let b = |t: i64| (t - off).div_euclid(span);
            let null = |r: usize| c.null.as_ref().is_some_and(|n| n[r]);
            let (lo, hi) = times.filter(|x| (b(x.1) - b(x.0)) < 1 << 16).unwrap_or_else(|| {
                share = false;
                let v = |r: usize| (!null(r)).then_some(t[r]);
                match sel { None => (0..n).filter_map(v).fold((i64::MAX, i64::MIN), |a, t| (a.0.min(t), a.1.max(t))), Some(s) => s.iter().filter_map(|&r| v(r as usize)).fold((i64::MAX, i64::MIN), |a, t| (a.0.min(t), a.1.max(t))) }
            });
            if lo > hi { return }
            let (lo, hi) = (b(lo), b(hi));
            // Rows without a time do not reach this point: a span always comes with a time range.
            if hi - lo < 1 << 20 {
                keys.push(KeyVals::Span(lo * span + off, span));
                cards.push((hi - lo + 1) as usize);
                codes.push((hi > lo).then(|| Rc::new(t.iter().map(|&t| (b(t) - lo) as u32).collect())));
            } else {
                let mut l = Intern::default();
                codes.push(Some(Rc::new((0..n).map(|r| l.code(V::Time(b(t[r]) * span + off))).collect())));
                cards.push(l.v.len());
                keys.push(KeyVals::List(l.v));
            }
        }
        for c in &cols {
            match &c.d {
                D::Dict(h, d) => { put_var(&mut sig, d.id as u64 * 2); cards.push(d.n); codes.push(Some(self.codes(*h))); keys.push(KeyVals::Dict(d.clone())) }
                D::Const(_) | D::Missing => { let v = Get::Col(c).v(0); put_var(&mut sig, 1); v.key(&mut sig); cards.push(1); codes.push(None); keys.push(KeyVals::One(v)) }
                _ => {
                    share = false;
                    let g = self.get(c);
                    let mut l = Intern::default();
                    let mut k = vec![0; n];
                    match sel { None => (0..n).for_each(|r| k[r] = l.code(g.v(r))), Some(s) => s.iter().for_each(|&r| k[r as usize] = l.code(g.v(r as usize))) }
                    cards.push(l.v.len());
                    codes.push(Some(Rc::new(k)));
                    keys.push(KeyVals::List(l.v));
                }
            }
        }
        let prod = cards.iter().try_fold(1usize, |a, &c| a.checked_mul(c)).unwrap_or(usize::MAX);
        let live: Vec<usize> = (0..codes.len()).filter(|&i| codes[i].is_some()).collect();
        let dense = prod <= if share { DENSE } else { 4 * m + 1024 };
        // Group number of every selected row; None: there is just one group.
        let mut rep = None;
        let gid: Option<Rc<Vec<u32>>> = match (&live[..], dense) {
            ([], _) => None,
            ([k], true) => { let c = codes[*k].as_ref().unwrap(); Some(match sel { None => c.clone(), Some(s) => Rc::new(s.iter().map(|&r| c[r as usize]).collect()) }) }
            (_, true) => {
                let mut g = vec![0u32; m];
                for &k in &live {
                    let (c, w) = (codes[k].as_ref().unwrap(), cards[k] as u32);
                    match sel { None => g.iter_mut().zip(c.iter()).for_each(|(g, &x)| *g = *g * w + x), Some(s) => g.iter_mut().zip(s).for_each(|(g, &r)| *g = *g * w + c[r as usize]) }
                }
                Some(Rc::new(g))
            }
            _ => {
                let row = |i: usize| sel.as_ref().map_or(i, |s| s[i] as usize);
                let (mut g, mut first) = (vec![0u32; m], vec![0usize]);
                for &k in &live {
                    let c = codes[k].as_ref().unwrap();
                    let mut ids: FxHashMap<u64, u32> = Default::default();
                    first.clear();
                    for (i, g) in g.iter_mut().enumerate() { *g = *ids.entry((*g as u64) << 32 | c[row(i)] as u64).or_insert_with(|| { first.push(row(i)); first.len() as u32 - 1 }) }
                }
                rep = Some(codes.iter().map(|c| first.iter().map(|&r| c.as_ref().map_or(0, |c| c[r])).collect::<Vec<u32>>()).collect::<Vec<_>>());
                share = false;
                Some(Rc::new(g))
            }
        };
        let size = rep.as_ref().map_or(prod, |r| r.first().map_or(1, |r| r.len()));
        let acc = if share { out.shared(sig, || (keys, cards), size, a) } else { out.own.push(Acc::new(keys, cards, rep, size, &a.aggs)); out.own.last_mut().unwrap() };
        let (sel, gid) = (sel.as_ref(), gid.as_ref());
        match (sel, gid) { (_, None) => acc.rows[0] += m as u32, (_, Some(g)) => g.iter().for_each(|&k| acc.rows[k as usize] += 1) }
        let slots = acc.rows.len();
        for (arr, &(f, c)) in acc.arrs.iter_mut().zip(&a.aggs) {
            let Some(c) = c else { continue };
            let c = self.col(c);
            let null = |r: usize| c.null.as_ref().is_some_and(|n| n[r]);
            if matches!(c.d, D::Missing) { continue }
            match arr {
                Arr::Rows => {}
                Arr::Count(v) => match &c.d {
                    D::Dict(h, d) if d.miss.is_some() => { let k = self.codes(*h); rows!(n, sel, gid, |r, g| v[g] += !d.missing(k[r] as usize) as u32) }
                    _ => rows!(n, sel, gid, |r, g| v[g] += !null(r) as u32),
                },
                Arr::Sum { v, bound, rest } => {
                    let mut reserve = |v: &mut Vec<(i64, u64)>, top: i64, rest: &mut Option<Vec<Total>>| {
                        *bound += top as i128 * m as i128;
                        if *bound < i64::MAX as i128 { return true }
                        // Move what is there to the wide totals before it can overflow.
                        let r = rest.get_or_insert_with(|| vec![Total::default(); slots]);
                        v.iter_mut().zip(r).for_each(|(v, r)| { r.int += v.0 as i128; v.0 = 0 });
                        *bound = top as i128 * m as i128;
                        *bound < i64::MAX as i128
                    };
                    match &c.d {
                        D::Int(x) if c.null.is_none() && reserve(v, largest(x), rest) => { rows!(n, sel, gid, |r, g| { let s = &mut v[g]; s.0 += x[r]; s.1 += 1 }); continue }
                        D::Dict(h, d) if d.ints().is_some_and(|x| reserve(v, x.1, rest)) => { let (x, k) = (d.ints().unwrap().0, self.codes(*h)); rows!(n, sel, gid, |r, g| { let s = &mut v[g]; s.0 += x[k[r] as usize]; s.1 += 1 }); continue }
                        _ => {}
                    }
                    let rest = rest.get_or_insert_with(|| vec![Total::default(); slots]);
                    match &c.d {
                        D::Const(x) => if let Some(x) = Num::parse(x) { rows!(n, sel, gid, |_r, g| rest[g].add(x)) },
                        D::Dict(h, d) => { let (x, k) = (d.nums(), self.codes(*h)); rows!(n, sel, gid, |r, g| if let Some(x) = x[k[r] as usize] { rest[g].add(x) }) }
                        D::Str(s) => rows!(n, sel, gid, |r, g| if let Some(x) = if null(r) { None } else { Num::parse(s.get(r)) } { rest[g].add(x) }),
                        _ => { let get = self.get(&c); rows!(n, sel, gid, |r, g| if let Some(x) = get.v(r).num() { rest[g].add(x) }) }
                    }
                }
                Arr::Best { max, int, any } => {
                    macro_rules! best { ($v:expr) => { if *max { rows!(n, sel, gid, |r, g| int[g] = int[g].max($v(r))) } else { rows!(n, sel, gid, |r, g| int[g] = int[g].min($v(r))) } } }
                    match &c.d {
                        D::Int(x) if c.null.is_none() => { best!(|r: usize| x[r]); continue }
                        D::Dict(h, d) if d.ints().is_some() => { let (x, k) = (d.ints().unwrap().0, self.codes(*h)); best!(|r: usize| x[k[r] as usize]); continue }
                        _ => {}
                    }
                    let any = any.get_or_insert_with(|| vec![St::new(f); slots]);
                    if let D::Dict(h, d) = &c.d {
                        // Compare each combination of group and value once.
                        let k = self.codes(*h);
                        let mut p = Vec::with_capacity(m);
                        rows!(n, sel, gid, |r, g| p.push((g as u64) << 32 | k[r] as u64));
                        p.sort_unstable();
                        p.dedup();
                        for x in p { any[(x >> 32) as usize].add(&d.v(x as u32 as usize)) }
                    } else { let get = self.get(&c); rows!(n, sel, gid, |r, g| any[g].add(&get.v(r))) }
                }
                Arr::Dc { codes, hashes } => if let D::Dict(h, d) = &c.d {
                    let k = self.codes(*h);
                    let i = codes.iter().position(|x| x.0.id == d.id).unwrap_or_else(|| { codes.push((d.clone(), vec![])); codes.len() - 1 });
                    let p = &mut codes[i].1;
                    rows!(n, sel, gid, |r, g| p.push((g as u64) << 32 | k[r] as u64));
                } else {
                    let get = self.get(&c);
                    let mut b = vec![];
                    rows!(n, sel, gid, |r, g| if !null(r) { b.clear(); get.put(r, &mut b); hashes.push((g as u32, xxh3_128(&b))) });
                },
            }
        }
    }
}
#[derive(Default)]
struct Intern { v: Vec<V>, at: FxHashMap<Vec<u8>, u32> }
impl Intern {
    fn code(&mut self, v: V) -> u32 {
        let mut k = vec![];
        v.key(&mut k);
        *self.at.entry(k).or_insert_with(|| { self.v.push(v); self.v.len() as u32 - 1 })
    }
}
impl Accs {
    fn shared(&mut self, sig: Vec<u8>, make: impl FnOnce() -> (Vec<KeyVals>, Vec<usize>), n: usize, a: &AggPlan) -> &mut Acc {
        let i = self.shared.iter().position(|x| x.0 == sig).unwrap_or_else(|| { let (k, c) = make(); self.shared.push((sig, Acc::new(k, c, None, n, &a.aggs))); self.shared.len() - 1 });
        &mut self.shared[i].1
    }
}

// ---------------------------------------------------------------- scanning

/// A cell, or a stretch of lines that are not in a part yet.
struct Unit { src: Where, at: Option<u64>, /** no line needs a test of its time */ in_time: bool, times: Option<(i64, i64)> }
enum Where { Cell(usize, usize), Text(usize, usize, usize) }
struct Plan { names: Vec<String>, defs: Defs, time_field: usize, time_col: usize, filter: X, time: Option<(i64, i64)>, agg: Option<AggPlan>, sort: Vec<(usize, bool)>, limit: usize }
/// Where a row of the answer came from: unit, frame (0: text), row in it, line number.
#[derive(Clone, Copy)]
struct At { unit: u32, group: u32, row: u32, line: u32 }
struct Row { v: Vec<V>, at: Option<At> }
struct Job<'a> { parts: Vec<Option<Arc<Core>>>, tails: Vec<&'a [u8]>, units: Vec<Unit>, stop: AtomicBool, why: Mutex<Option<Result<&'static str, String>>>, held: AtomicUsize, bytes: AtomicU64, read: AtomicUsize, untimed: AtomicU64, deadline: Option<Instant>, o: &'a Options }
struct Worker<'a> { job: &'a Job<'a>, open: Option<(usize, Store)>, skels: FxHashMap<Vec<u8>, Rc<Resolved>> }
impl Drop for Worker<'_> { fn drop(&mut self) { self.close() } }
impl<'a> Worker<'a> {
    fn close(&mut self) { if let Some((_, s)) = self.open.take() { self.job.bytes.fetch_add(s.bytes.get(), Relaxed); } }
    fn resolve(&mut self, p: &Plan, skel: &[u8]) -> Rc<Resolved> {
        if let Some(r) = self.skels.get(skel) { return r.clone() }
        let mut all = p.defs.resolve(skel);
        let r = Rc::new(Resolved { fields: p.names.iter().map(|n| all.iter().position(|x| x.0 == *n).map(|i| all.swap_remove(i).1)).collect(), time: if p.defs.time.is_some() { None } else { fields::time_hole(skel) } });
        if self.skels.len() >= 4096 { self.skels.clear() }
        self.skels.insert(skel.to_vec(), r.clone());
        r
    }
    /// Run `f` on each frame of a unit.
    fn frames(&mut self, p: &Plan, u: usize, f: &mut dyn FnMut(&Frame)) {
        let unit = &self.job.units[u];
        let (store, text) = match unit.src {
            Where::Cell(i, _) => {
                if self.open.as_ref().is_none_or(|x| x.0 != i) { self.close(); self.open = Some((i, Store::reader(self.job.parts[i].clone().unwrap()))) }
                (self.open.take(), Rc::default())
            }
            Where::Text(t, a, b) => { self.job.bytes.fetch_add((b - a) as u64, Relaxed); (None, Rc::new(self.job.tails[t][a..b].to_vec())) }
        };
        // Damage unwinds: put the reader back first, so that what it read is still counted.
        let r = guard(|| {
            let (st, view) = match (&store, &unit.src) { (Some((_, s)), Where::Cell(_, ci)) => (Some((s, *ci)), Some(s.view(*ci))), _ => (None, None) };
            let raw = view.as_ref().map_or(Some(text), |v| v.raw());
            let c = Cell { st, view, text: raw.unwrap_or_default(), at: unit.at, dicts: Default::default(), memo: Default::default(), hits: Default::default(), order: OnceCell::new(), starts: OnceCell::new() };
            let c = &c;
            let mut go = |n: usize, r: Rc<Resolved>, src: Src| f(&Frame { c, p, n, r, src, cols: RefCell::new(vec![None; p.names.len()]) });
            for g in 0..c.view.as_ref().map_or(0, |v| v.groups()) { let v = c.view.as_ref().unwrap(); let r = self.resolve(p, v.skel(g)); go(v.rows(g), r, Src::Group(g)) }
            if !c.text.is_empty() { for l in split_lines(&c.text) { let r = self.resolve(p, &l.skel); go(l.nos.len(), r, Src::Text(l)) } }
        });
        if store.is_some() { self.open = store }
        if let Err(e) = r { crate::disk::corrupt(match unit.src { Where::Cell(_, ci) => format!("cell {ci} of {e}"), _ => e }) }
    }
}
impl Job<'_> {
    /// The rows of a frame that pass the filter. None: no row does.
    fn select(&self, p: &Plan, u: &Unit, f: &Frame) -> Option<Sel> {
        let mut m = f.eval(&p.filter);
        if let (Some((a, b)), false) = (p.time, u.in_time) {
            if !matches!(m, M::All(0 | 2)) { m = m.zip(f.eval(&X::Time(a, b)), and) }
            if u.times.is_none() {
                let c = f.col(p.time_col);
                self.untimed.fetch_add(match (&c.d, &c.null) { (D::Missing, _) => f.n as u64, (_, Some(n)) => n.iter().filter(|&&x| x).count() as u64, _ => 0 }, Relaxed);
            }
        }
        match m {
            M::All(1) => Some(None),
            M::All(_) => None,
            M::Rows(v) => {
                let n = v.iter().filter(|&&x| x == 1).count();
                if n == 0 { None } else if n == v.len() { Some(None) } else {
                    let mut s = Vec::with_capacity(n);
                    v.iter().enumerate().for_each(|(i, &x)| if x == 1 { s.push(i as u32) });
                    Some(Some(s))
                }
            }
        }
    }
}
impl Job<'_> {
    fn abort(&self, why: Result<&'static str, String>) { self.why.lock().unwrap().get_or_insert(why); self.stop.store(true, Relaxed) }
    fn check(&self) {
        if self.o.cancel.as_ref().is_some_and(|c| c.load(Relaxed)) { self.abort(Ok("cancelled")) }
        if self.deadline.is_some_and(|d| Instant::now() >= d) { self.abort(Ok("timeout")) }
        if self.held.load(Relaxed) > self.o.max_held { self.abort(Err(format!("the search needs more than {} groups, values or rows in memory; narrow it down or aggregate first", self.o.max_held))) }
    }
    /// Give units to threads in order. `f` returns the number of rows it found; once the units done so far,
    /// without gaps, have `enough`, no new one is started. Returns the results of every thread and all damage.
    fn run<T: Send>(&self, units: &[usize], enough: usize, new: impl Fn() -> T + Sync, f: impl Fn(&mut Worker, &mut T, usize) -> usize + Sync) -> (Vec<T>, Vec<(usize, String)>) {
        let (next, prefix) = (AtomicUsize::new(0), Mutex::new((0usize, 0usize, BTreeMap::<usize, usize>::new())));
        let bad = Mutex::new(vec![]);
        let full = AtomicBool::new(false);
        let work = || {
            let (mut w, mut t) = (Worker { job: self, open: None, skels: Default::default() }, new());
            loop {
                self.check();
                if self.stop.load(Relaxed) || full.load(Relaxed) { break }
                let i = next.fetch_add(1, Relaxed);
                let Some(&u) = units.get(i) else { break };
                let n = guard(|| f(&mut w, &mut t, u)).unwrap_or_else(|e| { bad.lock().unwrap().push((u, e)); 0 });
                if enough < usize::MAX {
                    let p = &mut *prefix.lock().unwrap();
                    p.2.insert(i, n);
                    while let Some(n) = p.2.remove(&p.0) { p.0 += 1; p.1 += n }
                    if p.1 >= enough { full.store(true, Relaxed) }
                }
            }
            t
        };
        let th = self.o.threads.max(1).min(units.len());
        let r = if th <= 1 { vec![work()] } else { std::thread::scope(|s| { let h: Vec<_> = (0..th).map(|_| s.spawn(work)).collect(); h.into_iter().map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect() }) };
        let mut bad = bad.into_inner().unwrap();
        bad.sort();
        (r, bad)
    }
}
/// Cells of a part that can hold a match, judged by the map alone. None: no statement.
fn candidates(st: &Store, e: &Expr) -> Option<Vec<usize>> {
    match e {
        Expr::And(v) => v.iter().filter_map(|e| candidates(st, e)).reduce(|a, b| a.into_iter().filter(|x| b.binary_search(x).is_ok()).collect()),
        Expr::Or(v) => { let mut a: Vec<usize> = v.iter().map(|e| candidates(st, e)).collect::<Option<Vec<_>>>()?.concat(); a.sort_unstable(); a.dedup(); Some(a) }
        Expr::Test { field, test: Test::Is(v) | Test::Text(Op::Eq, v), .. } if !field.starts_with('_') => {
            // JSON may spell these with an escape, and then the map knows them by another name.
            if v.iter().any(|c| !c.is_ascii() || c.is_ascii_control() || br#"<>&'"\+=`"#.contains(c)) { return None }
            // Times are one value although they contain delimiters.
            if parse_time(v).is_some() || v.iter().any(|&c| c == HOLE) { return None }
            let mut t = vec![];
            let mut from = 0;
            for i in 0..=v.len() { if i == v.len() || is_delim(v[i]) { if i > from && v.get(i) != Some(&b'/') { t.push(&v[from..i]) } from = i + 1 } }
            (!t.is_empty()).then(|| st.candidates(&t))
        }
        Expr::Text(t) => { let q = Query::new(t); Some(st.candidates(&q.parts())) }
        Expr::Const(false) => Some(vec![]),
        _ => None,
    }
}
/// Range of `_pos` that a condition allows.
fn positions(e: &Expr) -> (i64, i64) {
    match e {
        Expr::And(v) => v.iter().map(positions).fold((i64::MIN, i64::MAX), |a, b| (a.0.max(b.0), a.1.min(b.1))),
        Expr::Test { field, test, .. } if field == "_pos" => match test {
            Test::Is(v) => parse_int(v).map_or((0, -1), |n| (n as i64, n as i64)),
            Test::Order(op, Some(Num::I(n)), _) | Test::Num(op, Num::I(n)) => match op { Op::Eq => (*n, *n), Op::Lt | Op::Le => (i64::MIN, *n), Op::Gt | Op::Ge => (*n, i64::MAX), Op::Ne => (i64::MIN, i64::MAX) },
            _ => (i64::MIN, i64::MAX),
        },
        _ => (i64::MIN, i64::MAX),
    }
}

// ---------------------------------------------------------------- tables

struct Table { names: Vec<String>, rows: Vec<Row>, /** column names depend on the data */ open: bool }
impl Table {
    fn find(&self, n: &str) -> Result<Option<usize>, String> {
        match self.names.iter().position(|x| x == n) {
            None if !self.open => Err(format!("there is no column `{n}` at this point; available: {}", self.names.join(", "))),
            i => Ok(i),
        }
    }
    fn keep(&mut self, e: &Expr) -> Result<(), String> {
        let mut names = Names::default();
        let x = names.compile(e);
        let at = names.v.iter().map(|n| self.find(n)).collect::<Result<Vec<_>, _>>()?;
        self.rows.retain(|r| x.row(&|f| at[f].map_or(V::Null, |i| r.v[i].clone())) == 1);
        Ok(())
    }
    fn sort(&mut self, keys: &[(String, bool)], n: usize) -> Result<(), String> {
        let k = keys.iter().map(|(f, d)| Ok(self.find(f)?.map(|i| (i, *d)))).collect::<Result<Vec<_>, String>>()?;
        let k: Vec<(usize, bool)> = k.into_iter().flatten().collect();
        sort_rows(&mut self.rows, &k);
        self.rows.truncate(n);
        Ok(())
    }
    fn group(&self, a: &AggPlan, names: &[String]) -> Result<Groups, String> {
        let at = names.iter().map(|n| self.find(n)).collect::<Result<Vec<_>, _>>()?;
        let get = |r: &Row, f: usize| at[f].map_or(V::Null, |i| r.v[i].clone());
        let time = if a.span.is_some() { self.find("_time")? } else { None };
        let mut out = Groups::default();
        for r in &self.rows {
            let mut key = vec![];
            if let Some((span, off)) = a.span { let Some(V::Time(t)) = time.map(|i| &r.v[i]) else { continue }; V::Time((t - off).div_euclid(span) * span + off).key(&mut key) }
            let k: Vec<V> = a.keys.iter().map(|&f| get(r, f)).collect();
            if !a.keep_null && k.iter().any(|v| v.is_null()) { continue }
            k.iter().for_each(|v| v.key(&mut key));
            let st = out.entry(key).or_insert_with(|| a.aggs.iter().map(|a| St::new(a.0)).collect());
            for (s, a) in st.iter_mut().zip(&a.aggs) { match a.1 { None => if let St::Count(n) = s { *n += 1 }, Some(f) => s.add(&get(r, f)) } }
        }
        Ok(out)
    }
}
/// Stable. The numbers in the sort columns are parsed once.
fn sort_rows(rows: &mut Vec<Row>, k: &[(usize, bool)]) {
    let mut v: Vec<(Vec<Option<Num>>, Row)> = std::mem::take(rows).into_iter().map(|r| (k.iter().map(|x| r.v[x.0].num()).collect(), r)).collect();
    v.sort_by(|(na, a), (nb, b)| k.iter().enumerate().map(|(j, &(i, d))| match (a.v[i].is_null(), b.v[i].is_null()) { (false, false) => { let o = a.v[i].cmp_as(na[j], &b.v[i], nb[j]); if d { o.reverse() } else { o } } (x, y) => x.cmp(&y) }).find(|o| o.is_ne()).unwrap_or(Ordering::Equal));
    rows.extend(v.into_iter().map(|x| x.1));
}
fn by_keys(k: &[(usize, bool)], a: &[V], b: &[V]) -> Ordering {
    k.iter().map(|&(i, d)| match (a[i].is_null(), b[i].is_null()) { (false, false) => { let o = a[i].cmp(&b[i]); if d { o.reverse() } else { o } } (x, y) => x.cmp(&y) }).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
}
/// The aggregation behind stats, timechart, top and rare.
fn agg_plan(c: &Cmd, names: &mut Names, tz: i64, span: Option<i64>) -> Option<AggPlan> {
    let mut list = |a: &[Agg]| a.iter().map(|a| (a.f, a.field.as_ref().map(|f| names.of(f)))).collect::<Vec<_>>();
    Some(match c {
        Cmd::Stats { aggs, by } => { let aggs = list(aggs); AggPlan { keys: by.iter().map(|f| names.of(f)).collect(), span: None, aggs, keep_null: false } }
        Cmd::Timechart { agg, by, .. } => { let aggs = list(agg); let s = span.unwrap(); AggPlan { keys: by.iter().map(|f| names.of(f)).collect(), span: Some((s, origin(s, tz))), aggs, keep_null: true } }
        Cmd::Top { fields, by, .. } => AggPlan { keys: by.iter().chain(fields).map(|f| names.of(f)).collect(), span: None, aggs: vec![(Func::Count, None)], keep_null: false },
        _ => return None,
    })
}
/// Turn groups into the table that the command shows.
fn finish(c: &Cmd, g: Groups, span: Option<i64>, tz: i64, range: (Option<i64>, Option<i64>)) -> Result<Table, String> {
    let nk = match c { Cmd::Stats { by, .. } => by.len(), Cmd::Timechart { by, .. } => 1 + by.is_some() as usize, Cmd::Top { fields, by, .. } => fields.len() + by.len(), _ => unreachable!() };
    let v: Vec<(Vec<V>, Vec<St>)> = g.into_iter().map(|(k, s)| { let p = &mut 0; ((0..nk).map(|_| V::from_key(&k, p)).collect(), s) }).collect();
    let all: Vec<(usize, bool)> = (0..nk).map(|i| (i, false)).collect();
    // Parse every key once, not in every comparison.
    let mut keyed: Vec<(Vec<Option<Num>>, (Vec<V>, Vec<St>))> = v.into_iter().map(|x| (x.0.iter().map(|v| v.num()).collect(), x)).collect();
    keyed.sort_by(|(na, a), (nb, b)| (0..nk).map(|i| a.0[i].cmp_as(na[i], &b.0[i], nb[i])).find(|o| o.is_ne()).unwrap_or(Ordering::Equal));
    let mut v: Vec<(Vec<V>, Vec<St>)> = keyed.into_iter().map(|x| x.1).collect();
    let row = |v: Vec<V>| Row { v, at: None };
    Ok(match c {
        Cmd::Stats { aggs, by } => {
            // Without `by` there is always an answer, also for no rows at all.
            if by.is_empty() && v.is_empty() { v.push((vec![], aggs.iter().map(|a| St::new(a.f)).collect())) }
            Table { names: by.iter().cloned().chain(aggs.iter().map(|a| a.name.clone())).collect(), rows: v.into_iter().map(|(k, s)| row(k.into_iter().chain(s.iter().map(|s| s.result())).collect())).collect(), open: false }
        }
        Cmd::Top { n, fields, by, rare } => {
            let nb = by.len();
            let mut out: Vec<Vec<(Vec<V>, i64)>> = vec![];
            for (k, s) in v {
                let St::Count(c) = s[0] else { unreachable!() };
                if !out.last().is_some_and(|g| by_keys(&all[..nb], &g[0].0, &k).is_eq()) { out.push(vec![]) }
                out.last_mut().unwrap().push((k, c as i64));
            }
            let mut rows = vec![];
            for mut g in out {
                let total: i64 = g.iter().map(|x| x.1).sum();
                g.sort_by(|a, b| if *rare { a.1.cmp(&b.1) } else { b.1.cmp(&a.1) });
                g.truncate(*n);
                rows.extend(g.into_iter().map(|(mut k, c)| { k.push(V::Num(Num::I(c))); k.push(V::Num(Num::F(c as f64 * 100.0 / total as f64))); row(k) }));
            }
            Table { names: by.iter().chain(fields).cloned().chain(["count".into(), "percent".into()]).collect(), rows, open: false }
        }
        Cmd::Timechart { limit, agg, by, .. } => {
            let s = span.unwrap();
            let time = |k: &[V]| if let V::Time(t) = k[0] { t } else { unreachable!() };
            // The largest series by the total of the first function; the others are added up.
            let mut series: Vec<(V, f64)> = vec![];
            if by.is_some() {
                let mut sum: BTreeMap<Vec<u8>, (V, f64)> = BTreeMap::new();
                for (k, st) in &v { let mut b = vec![]; k[1].key(&mut b); sum.entry(b).or_insert((k[1].clone(), 0.0)).1 += st[0].result().num().map_or(0.0, |n| n.f64()) }
                series = sum.into_values().collect();
                series.sort_by(|a, b| b.1.total_cmp(&a.1));
            }
            let named = series.iter().filter(|x| !x.0.is_null()).count();
            let cut = *limit > 0 && named > *limit;
            let mut keep: Vec<V> = series.iter().map(|x| x.0.clone()).filter(|x| !x.is_null()).take(if cut { *limit } else { usize::MAX }).collect();
            keep.sort_by(|a, b| a.cmp(b));
            let mut slots: FxHashMap<Vec<u8>, usize> = Default::default();
            for (i, k) in keep.iter().enumerate() { let mut b = vec![]; k.key(&mut b); slots.insert(b, i); }
            let mut labels: Vec<String> = keep.iter().map(|k| String::from_utf8_lossy(&k.text()).into_owned()).collect();
            let null = series.len() > named;
            if null { labels.push("NULL".into()) }
            if cut { labels.push("OTHER".into()) }
            let width = if by.is_some() { labels.len() } else { 1 };
            let mut m: BTreeMap<i64, Vec<Vec<St>>> = BTreeMap::new();
            let blank = || vec![agg.iter().map(|a| St::new(a.f)).collect::<Vec<_>>(); width];
            for (k, st) in v {
                let i = if by.is_none() { 0 } else if k[1].is_null() { keep.len() } else { let mut b = vec![]; k[1].key(&mut b); slots.get(&b).copied().unwrap_or(width - 1) };
                m.entry(time(&k)).or_insert_with(blank)[i].iter_mut().zip(st).for_each(|(a, b)| a.merge(b));
            }
            // Intervals without rows are shown too: a gap in a log is information.
            let snap = |t: i64| (t - origin(s, tz)).div_euclid(s) * s + origin(s, tz);
            if let (Some(a), Some(b)) = (range.0.map(snap).or(m.keys().next().copied()), range.1.map(|t| snap(t - 1)).or(m.keys().next_back().copied())) {
                if (b - a) / s > 100_000 { return Err("timechart: more than 100000 intervals; use a larger span or a time range".into()) }
                let mut t = a;
                while t <= b { m.entry(t).or_insert_with(blank); t += s }
            }
            let names: Vec<String> = std::iter::once("_time".into()).chain(agg.iter().flat_map(|a| if by.is_none() { vec![a.name.clone()] } else if agg.len() == 1 { labels.clone() } else { labels.iter().map(|l| format!("{}: {l}", a.name)).collect() })).collect();
            let rows = m.into_iter().map(|(t, s)| row(std::iter::once(V::Time(t)).chain((0..agg.len()).flat_map(|i| s.iter().map(move |x| x[i].result()))).collect())).collect();
            Table { names, rows, open: by.is_some() }
        }
        _ => unreachable!(),
    })
}

// ---------------------------------------------------------------- the program

fn used(e: &Expr, f: &mut dyn FnMut(&str)) {
    match e { Expr::And(v) | Expr::Or(v) => v.iter().for_each(|e| used(e, f)), Expr::Not(e) => used(e, f), Expr::Test { field, .. } => f(field), Expr::Null(x) => f(x), Expr::Fields(a, _, b) => { f(a); f(b) } _ => {} }
}
/// Fields that a command reads.
fn reads(c: &Cmd) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    match c {
        Cmd::Where(e) => used(e, &mut |f| v.push(f.into())),
        Cmd::Fields { remove, names } => if !remove { v.extend(names.iter().cloned()) },
        Cmd::Stats { aggs, by } => { v.extend(by.iter().cloned()); v.extend(aggs.iter().filter_map(|a| a.field.clone())) }
        Cmd::Timechart { agg, by, .. } => { v.push("_time".into()); v.extend(by.iter().cloned()); v.extend(agg.iter().filter_map(|a| a.field.clone())) }
        Cmd::Top { fields, by, .. } => v.extend(by.iter().chain(fields).cloned()),
        Cmd::Sort { keys, .. } => v.extend(keys.iter().map(|k| k.0.clone())),
        Cmd::Head(_) => {}
    }
    v
}
fn transforms(c: &Cmd) -> bool { matches!(c, Cmd::Stats { .. } | Cmd::Timechart { .. } | Cmd::Top { .. }) }

pub fn search(db: &Db, text: &str, o: &Options) -> Result<Answer, String> { execute(db, &parse(text, o.now, o.tz)?, o, o.timeout.map(|t| Instant::now() + t)) }

fn execute(db: &Db, prog: &Program, o: &Options, deadline: Option<Instant>) -> Result<Answer, String> {
    let mut ans = Answer { damaged: db.damaged(), ..Default::default() };
    // `where` directly behind the search is part of the filter: a row passes if every condition is true.
    let mut conds = vec![prog.filter.clone()];
    let mut rest: Vec<Cmd> = vec![];
    // Which fields are visible decides what `fields` leaves over for later commands.
    let (mut only, mut gone): (Option<Vec<String>>, Vec<String>) = (None, vec![]);
    let mut events = true;
    for c in &prog.cmds {
        if events {
            for f in reads(c) {
                if gone.contains(&f) || only.as_ref().is_some_and(|o| !o.contains(&f)) && !f.starts_with('_') { return Err(format!("`{f}` was removed by an earlier `fields` command")) }
            }
            match c {
                Cmd::Where(e) if rest.is_empty() => { conds.push(e.clone()); continue }
                Cmd::Fields { remove, names } => {
                    if names.iter().any(|n| n.contains('*')) { return Err("fields: * is only possible behind stats, timechart, top or rare".into()) }
                    if *remove { gone.extend(names.iter().cloned()); if let Some(o) = &mut only { o.retain(|x| !names.contains(x)) } } else { only = Some(names.clone()) }
                    continue;
                }
                _ => events = !transforms(c),
            }
        }
        rest.push(c.clone());
    }
    let filter = Expr::And(conds);
    let time = (prog.from.is_some() || prog.to.is_some() || matches!(rest.first(), Some(Cmd::Timechart { .. }))).then(|| (prog.from.unwrap_or(i64::MIN), prog.to.unwrap_or(i64::MAX)));
    let first_agg = rest.iter().position(transforms);

    // --- fields that rows have to carry
    let mut names = Names::default();
    let time_col = names.of("_time");
    let x = names.compile(&filter);
    let pushed = first_agg == Some(0);
    let shown: Vec<String> = if first_agg.is_some() { vec![] } else {
        let mut v: Vec<String> = ["_time", "_pos"].iter().map(|x| x.to_string()).collect();
        v.extend(only.iter().flatten().filter(|x| !x.starts_with('_')).cloned());
        v.push("_raw".into());
        v.retain(|x| !gone.contains(x));
        v
    };
    let mut carry: Vec<String> = vec![];
    if !pushed {
        let last = first_agg.map_or(rest.len(), |i| i + 1);
        for f in rest[..last].iter().flat_map(reads).chain(shown.iter().filter(|f| *f != "_raw" && *f != "_pos").cloned()) { if !carry.contains(&f) { carry.push(f) } }
    }
    let carried: Vec<usize> = carry.iter().map(|f| names.of(f)).collect();
    let time_field = o.defs.time.as_ref().map_or(0, |t| names.of(t));

    // --- units
    let own: Vec<Option<Arc<Core>>> = db.parts.iter().map(|p| p.as_ref().ok().map(|s| s.core())).collect();
    let mut job = Job { parts: own, tails: vec![], units: vec![], stop: AtomicBool::new(false), why: Mutex::new(None), held: AtomicUsize::new(0), bytes: AtomicU64::new(0), read: AtomicUsize::new(0), untimed: AtomicU64::new(0), deadline, o };
    let (p0, p1) = positions(&filter);
    let needs_pos = names.v.iter().any(|n| n == "_pos") || shown.iter().any(|n| n == "_pos");
    let builtin = o.defs.time.is_none();
    let mut start = db.man.start;
    for (i, part) in db.man.parts.iter().enumerate() {
        let (from, to) = (start, start + part.stream_len());
        start = to;
        let Ok(st) = &db.parts[i] else { continue };
        ans.cells += st.cell_count();
        if to as i64 <= p0 || from as i64 > p1 { continue }
        let cand = candidates(st, &filter);
        let mut at = Some(from);
        for ci in 0..st.cell_count() {
            let here = at;
            let size = st.cell_raw(ci).or_else(|| if needs_pos && at.is_some() { let mut b = vec![]; st.decode_cell(ci, &mut b).ok().map(|_| b.len() as u64) } else { None });
            at = at.zip(size).map(|(a, n)| a + n);
            if let (Some(a), Some(n)) = (here, size) { if (a + n) as i64 <= p0 || a as i64 > p1 { continue } }
            let t = st.cell_times(ci).filter(|_| builtin);
            if let (Some((a, b)), Some(t)) = (time, t) { job.untimed.fetch_add(t.untimed, Relaxed); if t.max < a || t.min >= b || t.min > t.max { continue } }
            if cand.as_ref().is_some_and(|c| c.binary_search(&ci).is_err()) { continue }
            let in_time = time.zip(t).is_some_and(|((a, b), t)| t.min >= a && t.max < b && t.untimed == 0);
            job.units.push(Unit { src: Where::Cell(i, ci), at: here, in_time, times: t.map(|t| (t.min, t.max)) });
        }
    }
    for (at, t) in db.unsealed() {
        let k = job.tails.len();
        job.tails.push(t);
        let mut a = 0;
        while a < t.len() {
            let b = if t.len() - a <= 1 << 20 { t.len() } else { memchr::memchr(b'\n', &t[a + (1 << 20)..]).map_or(t.len(), |x| a + (1 << 20) + x + 1) };
            let here = at.map(|x| x + a as u64);
            ans.cells += 1;
            if here.is_none_or(|h| (h + (b - a) as u64) as i64 > p0 && h as i64 <= p1) { job.units.push(Unit { src: Where::Text(k, a, b), at: here, in_time: false, times: None }) }
            a = b;
        }
    }

    // --- interval of a timechart that does not name one
    let mut span = None;
    if let Some(Cmd::Timechart { span: s, .. }) = rest.iter().find(|c| matches!(c, Cmd::Timechart { .. })) {
        span = *s;
        if span.is_none() {
            let known = job.units.iter().all(|u| u.times.is_some());
            let (mut a, mut b) = (prog.from, prog.to);
            if a.is_none() || b.is_none() {
                let (x, y) = if known { (job.units.iter().filter_map(|u| u.times).map(|t| t.0).min(), job.units.iter().filter_map(|u| u.times).map(|t| t.1).max()) } else {
                    let agg = |f, name: &str| Agg { f, field: Some("_time".into()), name: name.into() };
                    let r = execute(db, &Program { filter: filter.clone(), from: prog.from, to: prog.to, cmds: vec![Cmd::Stats { aggs: vec![agg(Func::Min, "a"), agg(Func::Max, "b")], by: vec![] }] }, o, deadline)?;
                    let t = |i: usize| if let Some(V::Time(t)) = r.rows.first().map(|r| &r[i]) { Some(*t) } else { None };
                    (t(0), t(1))
                };
                a = a.or(x);
                b = b.or(y);
            }
            let w = a.zip(b).map_or(0, |(a, b)| b - a);
            const M: i64 = 60_000;
            span = Some([1000, 5000, 10_000, 30_000, M, 5 * M, 10 * M, 30 * M, 60 * M, 1440 * M].into_iter().find(|s| w / s <= 100).unwrap_or(7 * 1440 * M));
        }
    }

    // --- scan
    let agg = if pushed { agg_plan(&rest[0], &mut names, o.tz, span) } else { None };
    // `sort` and `head` in front of everything else limit what has to be kept.
    let (mut sort, mut limit, mut done) = (vec![], usize::MAX, 0);
    if !pushed {
        if let Some(Cmd::Sort { n, keys }) = rest.first() { sort = keys.iter().map(|(f, d)| (carry.iter().position(|c| c == f).unwrap(), *d)).collect(); limit = *n; done = 1 }
        while let Some(Cmd::Head(n)) = rest.get(done) { limit = limit.min(*n); done += 1 }
        // One row more than may be shown tells whether there are more.
        if done == rest.len() { limit = limit.min(o.max_rows.saturating_add(1)) }
    }
    let plan = Plan { names: names.v, defs: o.defs.clone(), time_field, time_col, filter: x, time, agg, sort, limit };
    let all: Vec<usize> = (0..job.units.len()).collect();
    let mut table;
    if let Some(a) = &plan.agg {
        let (mut r, bad) = job.run(&all, usize::MAX, Groups::default, |w, out, u| {
            let mut acc = Accs::default();
            let unit = &w.job.units[u];
            let job = w.job;
            job.read.fetch_add(1, Relaxed);
            w.frames(&plan, u, &mut |f| if let Some(s) = job.select(&plan, unit, f) { f.aggregate(a, &s, unit.times, &mut acc) });
            // Nothing of a damaged cell has been counted up to here.
            acc.shared.into_iter().map(|x| x.1).chain(acc.own).for_each(|c| c.flush(&a.aggs, a.keep_null, out, &job.held));
            0
        });
        ans.damaged.extend(bad.into_iter().map(|b| b.1));
        job.check();
        // The smaller tables are merged into the largest.
        r.sort_by_key(|g| std::cmp::Reverse(g.len()));
        let mut r = r.into_iter();
        let mut g: Groups = r.next().unwrap_or_default();
        for o in r { for (k, s) in o { match g.get_mut(&k) { Some(t) => t.iter_mut().zip(s).for_each(|(a, b)| a.merge(b)), None => { g.insert(k, s); } } } }
        table = finish(&rest[0], g, span, o.tz, (prog.from, prog.to))?;
        done = 1;
    } else {
        let enough = if plan.sort.is_empty() { plan.limit } else { usize::MAX };
        let (r, bad) = job.run(&all, enough, Vec::<Row>::new, |w, out, u| {
            let job = w.job;
            job.read.fetch_add(1, Relaxed);
            let mut rows: Vec<Row> = vec![];
            w.frames(&plan, u, &mut |f| {
                let Some(s) = job.select(&plan, &job.units[u], f) else { return };
                let group = match f.src { Src::Group(g) => g as u32 + 1, _ => 0 };
                let mut idx: Vec<u32> = s.unwrap_or_else(|| (0..f.n as u32).collect());
                // Rows of a frame are in arrival order.
                if plan.sort.is_empty() { idx.truncate(plan.limit) }
                let cols: Vec<Rc<Col>> = carried.iter().map(|&c| f.col(c)).collect();
                let get: Vec<Get> = cols.iter().map(|c| f.get(c)).collect();
                rows.extend(idx.iter().map(|&r| Row { v: get.iter().map(|g| g.v(r as usize)).collect(), at: Some(At { unit: u as u32, group, row: match &f.src { Src::Text(l) => l.nos[r as usize], _ => r }, line: f.line(r as usize) }) }));
            });
            order(&mut rows, &plan);
            let n = rows.len();
            let before = out.len();
            out.append(&mut rows);
            if !plan.sort.is_empty() && plan.limit < usize::MAX && out.len() > plan.limit.saturating_mul(2) + 4096 { order(out, &plan) }
            if out.len() >= before { job.held.fetch_add(out.len() - before, Relaxed); } else { job.held.fetch_sub(before - out.len(), Relaxed); }
            n
        });
        ans.damaged.extend(bad.into_iter().map(|b| b.1));
        job.check();
        let mut rows: Vec<Row> = r.into_iter().flatten().collect();
        order(&mut rows, &plan);
        table = Table { names: carry, rows, open: false };
    }
    match job.why.lock().unwrap().take() { Some(Err(e)) => return Err(e), Some(Ok(w)) => ans.stopped = Some(w), None => {} }

    // --- the remaining commands work on the table
    for c in &rest[done..] {
        match c {
            Cmd::Where(e) => table.keep(e)?,
            Cmd::Head(n) => table.rows.truncate(*n),
            Cmd::Sort { n, keys } => table.sort(keys, *n)?,
            Cmd::Fields { remove, names } => {
                let hit = |c: &str| names.iter().any(|p| { let mut g = vec![]; for (i, x) in p.split('*').enumerate() { if i > 0 { g.push(G::Any) } if !x.is_empty() { g.push(G::Lit(x.into())) } } Glob(g).matches(c.as_bytes()) });
                let mut at: Vec<usize> = (0..table.names.len()).filter(|&i| if *remove { !hit(&table.names[i]) } else { hit(&table.names[i]) || table.names[i] == "_time" }).collect();
                if !remove {
                    for n in names.iter().filter(|n| !n.contains('*')) { table.find(n)?; }
                    at.sort_by_key(|&i| names.iter().position(|n| *n == table.names[i]).map_or((table.names[i] != "_time") as usize * names.len(), |p| p + 1));
                }
                table.names = at.iter().map(|&i| table.names[i].clone()).collect();
                table.rows.iter_mut().for_each(|r| r.v = at.iter().map(|&i| r.v[i].clone()).collect());
            }
            c => {
                let mut n = Names::default();
                let a = agg_plan(c, &mut n, o.tz, span).unwrap();
                let g = table.group(&a, &n.v)?;
                table = finish(c, g, span, o.tz, (prog.from, prog.to))?;
            }
        }
    }
    ans.truncated = table.rows.len() > o.max_rows;
    table.rows.truncate(o.max_rows);
    if first_agg.is_none() { ans.damaged.extend(present(&job, &mut table, shown)) }
    ans.columns = table.names;
    ans.rows = table.rows.into_iter().map(|r| r.v).collect();
    ans.untimed = if time.is_some() { job.untimed.load(Relaxed) } else { 0 };
    ans.cells_read = job.read.load(Relaxed);
    ans.bytes_read = job.bytes.load(Relaxed);
    Ok(ans)
}
fn order(rows: &mut Vec<Row>, p: &Plan) {
    let at = |r: &Row| r.at.map(|a| (a.unit, a.line));
    rows.sort_unstable_by_key(at);
    if !p.sort.is_empty() { sort_rows(rows, &p.sort) }
    rows.truncate(p.limit);
}
/// Add positions and complete lines to the rows that are shown, reading each cell once.
fn present(job: &Job, t: &mut Table, shown: Vec<String>) -> Vec<String> {
    let (pos, raw) = (shown.iter().any(|x| x == "_pos"), shown.iter().any(|x| x == "_raw"));
    let mut by: BTreeMap<usize, Vec<(usize, At)>> = BTreeMap::new();
    if pos || raw { for (i, r) in t.rows.iter().enumerate() { let a = r.at.unwrap(); by.entry(a.unit as usize).or_default().push((i, a)) } }
    let units: Vec<usize> = by.keys().copied().collect();
    // The rows were found already: finish them even if the time is up.
    let quiet = Job { parts: job.parts.clone(), tails: job.tails.clone(), units: vec![], stop: AtomicBool::new(false), why: Mutex::new(None), held: AtomicUsize::new(0), bytes: AtomicU64::new(0), read: AtomicUsize::new(0), untimed: AtomicU64::new(0), deadline: None, o: job.o };
    let (r, bad) = quiet.run(&units, usize::MAX, Vec::<(usize, V, V)>::new, |w, out, u| {
        let rows = &by[&u];
        let unit = &job.units[u];
        let mut buf = vec![];
        let text: &[u8] = match unit.src {
            Where::Text(t, a, b) => &job.tails[t][a..b],
            Where::Cell(i, ci) => {
                if w.open.as_ref().is_none_or(|x| x.0 != i) { w.close(); w.open = Some((i, Store::reader(job.parts[i].clone().unwrap()))) }
                let st = &w.open.as_ref().unwrap().1;
                if !pos {
                    // Without positions, only the wanted rows have to be rebuilt.
                    let v = st.view(ci);
                    let mut g: BTreeMap<u32, Vec<(usize, u32)>> = BTreeMap::new();
                    rows.iter().for_each(|(i, a)| g.entry(a.group).or_default().push((*i, a.row)));
                    for (k, mut x) in g {
                        x.sort_by_key(|x| x.1);
                        if k == 0 { let b = v.raw().unwrap(); let l: Vec<&[u8]> = b.split(|&c| c == b'\n').collect(); out.extend(x.iter().map(|&(i, r)| (i, V::Null, V::Str(l[r as usize].to_vec())))) }
                        else { let s = v.lines(k as usize - 1, Some(&x.iter().map(|x| x.1).collect::<Vec<_>>())); out.extend(x.iter().enumerate().map(|(j, &(i, _))| (i, V::Null, V::Str(s.get(j).to_vec())))) }
                    }
                    return 0;
                }
                st.decode_cell(ci, &mut buf).unwrap_or_else(|e| crate::disk::corrupt(e));
                &buf
            }
        };
        let starts: Vec<usize> = std::iter::once(0).chain(memchr::memchr_iter(b'\n', text).map(|i| i + 1)).collect();
        out.extend(rows.iter().map(|&(i, a)| { let l = a.line as usize; (i, unit.at.map_or(V::Null, |x| V::Num(Num::I((x + starts[l] as u64) as i64))), V::Str(text[starts[l]..starts.get(l + 1).map_or(text.len(), |e| e - 1)].to_vec())) }));
        0
    });
    job.bytes.fetch_add(quiet.bytes.load(Relaxed), Relaxed);
    let mut extra: Vec<(V, V)> = vec![(V::Null, V::Null); t.rows.len()];
    r.into_iter().flatten().for_each(|(i, p, l)| extra[i] = (p, l));
    let at: Vec<Option<usize>> = shown.iter().map(|n| t.names.iter().position(|x| x == n)).collect();
    for (r, (p, l)) in t.rows.iter_mut().zip(extra) {
        let old = std::mem::take(&mut r.v);
        r.v = shown.iter().zip(&at).map(|(n, a)| match &n[..] { "_pos" => p.clone(), "_raw" => l.clone(), _ => old[a.unwrap()].clone() }).collect();
    }
    t.names = shown;
    bad.into_iter().map(|b| b.1).collect()
}

// ---------------------------------------------------------------- output

fn json_str(o: &mut String, b: &[u8]) {
    use std::fmt::Write;
    o.push('"');
    for c in String::from_utf8_lossy(b).chars() {
        match c { '"' => o.push_str("\\\""), '\\' => o.push_str("\\\\"), '\n' => o.push_str("\\n"), '\t' => o.push_str("\\t"), '\r' => o.push_str("\\r"), c if (c as u32) < 32 => write!(o, "\\u{:04x}", c as u32).unwrap(), c => o.push(c) }
    }
    o.push('"');
}
impl Answer {
    /// "time", "number" or "string", by the values in the column.
    fn kind(&self, c: usize) -> &'static str {
        if matches!(&self.columns[c][..], "_time") { return "time" }
        let mut v = self.rows.iter().map(|r| &r[c]).filter(|v| !v.is_null()).peekable();
        if v.peek().is_some() && v.all(|v| matches!(v, V::Num(_))) || self.columns[c] == "_pos" { "number" } else { "string" }
    }
    /// One JSON object. Bytes that are not UTF-8 are replaced by U+FFFD.
    pub fn json(&self) -> String {
        let mut o = String::from("{\"columns\":[");
        for (i, c) in self.columns.iter().enumerate() { if i > 0 { o.push(',') } o.push_str("{\"name\":"); json_str(&mut o, c.as_bytes()); o.push_str(&format!(",\"type\":\"{}\"}}", self.kind(i))) }
        o.push_str("],\"rows\":[");
        for (i, r) in self.rows.iter().enumerate() {
            o.push_str(if i > 0 { ",\n[" } else { "\n[" });
            for (j, v) in r.iter().enumerate() {
                if j > 0 { o.push(',') }
                match v { V::Null => o.push_str("null"), V::Num(n) => o.push_str(&n.to_string()), v => json_str(&mut o, &v.text()) }
            }
            o.push(']');
        }
        o.push_str(&format!("],\n\"complete\":{},\"stopped\":", self.complete()));
        match self.stopped { None => o.push_str("null"), Some(s) => json_str(&mut o, s.as_bytes()) }
        o.push_str(",\"damaged\":[");
        for (i, d) in self.damaged.iter().enumerate() { if i > 0 { o.push(',') } json_str(&mut o, d.as_bytes()) }
        o.push_str(&format!("],\"truncated\":{},\"untimed\":{},\"cells\":{},\"cells_read\":{},\"bytes_read\":{}}}\n", self.truncated, self.untimed, self.cells, self.cells_read, self.bytes_read));
        o
    }
    /// Tab-separated, with a header line. Tabs, line breaks and backslashes in values are escaped.
    pub fn tsv(&self) -> Vec<u8> {
        let mut o = self.columns.join("\t").into_bytes();
        o.push(b'\n');
        for r in &self.rows {
            for (j, v) in r.iter().enumerate() {
                if j > 0 { o.push(b'\t') }
                for c in v.text() { match c { b'\t' => o.extend(b"\\t"), b'\n' => o.extend(b"\\n"), b'\r' => o.extend(b"\\r"), b'\\' => o.extend(b"\\\\"), c => o.push(c) } }
            }
            o.push(b'\n');
        }
        o
    }
}
