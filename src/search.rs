//! Runs a search program over a store.
//!
//! Work is ordered so that as little as possible is read: whole cells are skipped by time range and by the map,
//! conditions are tested once per dictionary entry, rows are grouped by dictionary code, and lines are
//! rebuilt only for rows that are shown. Cells are independent, so every thread takes the next one.
use crate::{codec::*, db::Db, disk::guard, eval::{self, E}, fields::{self, Defs, Json, Piece, Spec}, lexer::*, spl::*, store::{Core, Data, Query, Store, View}, table};
use rustc_hash::{FxHashMap, FxHashSet};
use std::{cell::{OnceCell, RefCell}, cmp::Ordering, collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque}, path::PathBuf, rc::Rc, sync::{atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed}, Arc, Mutex}, time::{Duration, Instant}};
use xxhash_rust::xxh3::xxh3_128;
mod spill;
use spill::{Space, Spill};

#[derive(Clone)]
pub struct Options {
    /// Milliseconds since 1970: what relative times refer to.
    pub now: i64,
    /// Offset of the time zone for day boundaries and for times without a zone, in milliseconds.
    pub tz: i64,
    pub threads: usize,
    /// Rows in the answer; `Answer::truncated` says whether there were more.
    pub max_rows: usize,
    /// Groups, distinct values and sorted rows kept in memory. From a fifth of it, groups of `stats` go to temporary files.
    /// Anything else beyond that is an error, never a partial answer.
    pub max_held: usize,
    /// Directory for temporary files; None: that of the system.
    pub temp: Option<PathBuf>,
    /// Bytes that must stay free where the temporary files are; a search that needs them ends with an error.
    pub temp_keep_free: u64,
    /// Bytes that the temporary files of one search may take.
    pub temp_max: u64,
    pub timeout: Option<Duration>,
    pub cancel: Option<Arc<AtomicBool>>,
    pub defs: Defs,
    /// The search in front and `search` ignore the case of ASCII letters. `where` never does.
    pub ignore_case: bool,
    /// Directory with the CSV files for `lookup`; None: `lookups` in the store.
    pub lookups: Option<PathBuf>,
    /// Called from any thread while the store is read: cells done and cells in all.
    pub progress: Option<Arc<dyn Fn(usize, usize) + Send + Sync>>,
}
impl Default for Options {
    fn default() -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        Options { now, tz: 0, threads: std::thread::available_parallelism().map_or(1, |n| n.get()), max_rows: 10_000, max_held: 5_000_000, temp: None, temp_keep_free: 512 << 20, temp_max: u64::MAX, timeout: None, cancel: None, defs: Defs::default(), ignore_case: false, lookups: None, progress: None }
    }
}
/// Values taken from the log are texts; results of functions are numbers, and `List` comes from `values`, `list` and `split`.
#[derive(Clone, Debug)]
pub enum V { Null, Time(i64), Num(Num), Str(Vec<u8>), List(Vec<Vec<u8>>) }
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
        match self { V::Null => vec![], V::Time(t) => { let mut o = vec![]; write_time(*t, &mut o); o } V::Num(n) => n.to_string().into_bytes(), V::Str(s) => s.clone(), V::List(l) => l.join(&b'\n') }
    }
    pub fn num(&self) -> Option<Num> { match self { V::Num(n) => Some(*n), V::Str(s) => Num::parse(s), V::Time(t) => Some(Num::exact(*t as i128 * (NANO / 1000))), V::List(l) => if let [x] = &l[..] { Num::parse(x) } else { None }, V::Null => None } }
    pub fn is_null(&self) -> bool { matches!(self, V::Null) }
    /// Numbers by value, then texts by their bytes, then missing values.
    pub fn cmp(&self, o: &V) -> Ordering {
        match (self, o) { (V::Num(a), V::Num(b)) => return a.cmp(*b), (V::Str(a), V::Str(b)) if a == b => return Ordering::Equal, _ => {} }
        self.cmp_as(self.num(), o, o.num())
    }
    /// The same for values whose numbers are known.
    fn cmp_as(&self, a: Option<Num>, o: &V, b: Option<Num>) -> Ordering {
        let rank = |v: &V, n: &Option<Num>| if v.is_null() { 2 } else { n.is_none() as u8 };
        // "1" and "1.0" are equal as numbers: the text decides, so that the order is always the same.
        rank(self, &a).cmp(&rank(o, &b)).then_with(|| if let (Some(a), Some(b)) = (a, b) { a.cmp(b) } else { Ordering::Equal }).then_with(|| match (self, o) { (V::Str(a), V::Str(b)) => a.cmp(b), (V::List(_), _) | (_, V::List(_)) | (V::Str(_), V::Num(_)) | (V::Num(_), V::Str(_)) => self.text().cmp(&o.text()), _ => Ordering::Equal })
    }
    fn key(&self, o: &mut Vec<u8>) {
        match self {
            V::Null => o.push(0),
            V::Time(t) => { o.push(1); o.extend_from_slice(&t.to_le_bytes()) }
            V::Num(n) => { o.push(2); put_bytes(o, n.to_string().as_bytes()) }
            V::Str(s) => { o.push(3); put_bytes(o, s) }
            V::List(l) => { o.push(4); put_var(o, l.len() as u64); l.iter().for_each(|x| put_bytes(o, x)) }
        }
    }
    fn from_key(b: &[u8], p: &mut usize) -> V {
        *p += 1;
        match b[*p - 1] {
            0 => V::Null,
            1 => { *p += 8; V::Time(i64::from_le_bytes(b[*p - 8..*p].try_into().unwrap())) }
            2 => V::Num(Num::parse(get_bytes(b, p)).unwrap_or(Num::I(0))),
            3 => V::Str(get_bytes(b, p).to_vec()),
            _ => { let n = get_var(b, p); V::List((0..n).map(|_| get_bytes(b, p).to_vec()).collect()) }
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
        (V::List(l), t) => l.iter().any(|x| test_text(t, x)),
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
enum X { Const(u8), And(Vec<X>), Or(Vec<X>), Not(Box<X>), Test(usize, Test, u8, usize), Fields(usize, Op, usize), Null(usize), Text(Query, usize), Fold(Word, Option<Word>, usize), Word(Word, usize), Time(i64, i64), Calc(E, usize) }
/// Columns: fields of the log, or calculated from other columns.
#[derive(Default)]
struct Names { v: Vec<String>, calc: Vec<Option<E>>, /** names that a command has given a new meaning */ set: Vec<(String, usize)>, tests: usize }
impl Names {
    fn of(&mut self, n: &str) -> usize { if let Some(x) = self.set.iter().find(|x| x.0 == n) { return x.1 } self.source(n) }
    fn source(&mut self, n: &str) -> usize { (0..self.v.len()).find(|&i| self.v[i] == n && self.calc[i].is_none()).unwrap_or_else(|| { self.v.push(n.into()); self.calc.push(None); self.v.len() - 1 }) }
    fn add(&mut self, n: &str, e: E) -> usize { self.v.push(n.into()); self.calc.push(Some(e)); self.v.len() - 1 }
    fn assign(&mut self, n: &str, id: usize) { self.set.retain(|x| x.0 != n); self.set.push((n.into(), id)) }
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
            Expr::Fold(w, all) => X::Fold(w.clone(), all.clone(), id),
            Expr::Calc(e) => X::Calc(e.bind(&mut |n| self.of(n)), id),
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
            X::Calc(e, _) => e.test(get),
            X::Text(..) | X::Fold(..) | X::Word(..) | X::Time(..) => unreachable!("only on lines"),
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
struct Dict { id: usize, n: usize, d: Data, /** calculated values */ typed: Option<Vec<V>>, text: OnceCell<Strs>, miss: Option<Vec<bool>>, ints: OnceCell<Option<(Vec<i64>, i64)>>, nums: OnceCell<Vec<Option<Num>>> }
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
        self.nums.get_or_init(|| if let Some(t) = &self.typed { t.iter().map(|v| v.num()).collect() } else { match &self.d { Data::Int(v) => v.iter().map(|&x| Some(Num::I(x))).collect(), Data::Str(s) => (0..self.n).map(|i| if self.missing(i) { None } else { Num::parse(s.get(i)) }).collect(), _ => vec![None; self.n] } })
    }
    /// The values and their largest magnitude, if all are integers.
    fn ints(&self) -> Option<(&[i64], i64)> {
        let i = self.ints.get_or_init(|| { let v = if let Data::Int(v) = &self.d { v.clone() } else { self.nums().iter().map(|n| if let Some(Num::I(i)) = n { Some(*i) } else { None }).collect::<Option<Vec<_>>>()? }; let m = largest(&v); Some((v, m)) });
        i.as_ref().map(|x| (&x.0[..], x.1))
    }
    fn v(&self, i: usize) -> V { if let Some(t) = &self.typed { t[i].clone() } else if self.missing(i) { V::Null } else { V::Str(self.s().get(i).to_vec()) } }
}
fn largest(v: &[i64]) -> i64 { v.iter().fold(0, |a, x| a.max(x.saturating_abs())) }
enum D { Missing, Const(Vec<u8>), Dict(usize, Rc<Dict>), Int(Vec<i64>), /** a time as the text of a field */ Time(Vec<i64>), /** `_time` */ Ms(Vec<i64>), /** `_pos` */ Pos(Vec<i64>), Str(Strs), /** calculated: for all rows, or by row */ Val(V), Vals(Vec<V>) }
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
    /// Calculated dictionaries by calculation and input.
    calc: RefCell<FxHashMap<(usize, Vec<u8>), Rc<Dict>>>,
    ids: std::cell::Cell<usize>,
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
    fn id(&self) -> usize { self.ids.set(self.ids.get() + 1); self.ids.get() }
    /// Dictionary `k` as read by variant `kind`; `make` turns an entry into the field's value.
    fn dict(&self, k: u16, kind: usize, make: impl FnOnce(Data) -> (Data, Option<Vec<bool>>)) -> Rc<Dict> {
        if let Some(d) = self.dicts.borrow().iter().find(|d| d.0 == (k, kind)) { return d.1.clone() }
        let (d, miss) = make(self.view.as_ref().unwrap().class(k));
        let n = match &d { Data::Str(s) => s.len(), Data::Int(v) | Data::Time(v) => v.len(), _ => unreachable!() };
        let d = Rc::new(Dict { id: self.id(), n, d, typed: None, text: OnceCell::new(), miss, ints: OnceCell::new(), nums: OnceCell::new() });
        self.dicts.borrow_mut().push(((k, kind), d.clone()));
        d
    }
}
enum Src { Group(usize), Text(Lines) }
struct Frame<'c, 'a> { c: &'c Cell<'a>, p: &'c Plan, n: usize, r: Rc<Resolved>, src: Src, cols: RefCell<Vec<Option<Rc<Col>>>>, /** rows that still matter; others may hold anything in new columns */ want: RefCell<Sel> }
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
                    D::Time(v) => V::Str(V::Time(v[r]).text()), D::Ms(v) => V::Time(v[r]), D::Pos(v) => V::Num(Num::I(v[r])), D::Val(v) => v.clone(), D::Vals(v) => v[r].clone(), D::Dict(..) => unreachable!(),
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
            n if self.p.calc[f].is_some() => self.calc(self.p.calc[f].as_ref().unwrap(), 2 * f, n),
            "_time" => self.time(),
            "_raw" => match &*self.want.borrow() {
                None => D::Str(self.lines(None)),
                Some(w) => {
                    let (l, mut s, mut i) = (self.lines(Some(w)), Strs::new(), 0);
                    for r in 0..self.n { if w.get(i) == Some(&(r as u32)) { s.buf.extend_from_slice(l.get(i)); i += 1 } s.end() }
                    D::Str(s)
                }
            }.into(),
            "_pos" => match self.c.at { None => D::Missing.into(), Some(at) => { let s = self.c.starts(); D::Pos((0..self.n).map(|r| (at + s[self.line(r) as usize] as u64) as i64).collect()).into() } },
            _ => match &self.r.fields[f] { None => D::Missing.into(), Some(s) => self.spec(s, f) },
        });
        self.cols.borrow_mut()[f] = Some(c.clone());
        c
    }
    /// Values of an expression: once for each entry if only one dictionary is involved, otherwise for each row.
    fn calc(&self, e: &E, id: usize, name: &str) -> Col {
        let mut ids = vec![];
        e.fields(&mut |_, i| if !ids.contains(&i) { ids.push(i) });
        let cols: Vec<Rc<Col>> = ids.iter().map(|&i| self.col(i)).collect();
        let at = |i: usize| ids.iter().position(|&x| x == i).unwrap();
        let fix = |v: V| if name.starts_with('\0') { v } else { eval::assign(name, v) };
        let time = name == "_time";
        let ms = |v: Vec<V>| -> Col { let null = v.iter().any(|x| x.is_null()).then(|| v.iter().map(|x| x.is_null()).collect()); Col { d: D::Ms(v.into_iter().map(|x| if let V::Time(t) = x { t } else { 0 }).collect()), null } };
        // Hole and size of the dictionary, if there is just one.
        let (mut hole, mut one, mut sig) = (None, true, vec![]);
        for c in &cols {
            match &c.d {
                D::Dict(h, d) => { one &= hole.is_none_or(|x: (usize, usize)| x.0 == *h); hole = Some((*h, d.n)); sig.push(1); put_var(&mut sig, d.id as u64) }
                D::Missing | D::Const(_) | D::Val(_) => { sig.push(0); Get::Col(c).v(0).key(&mut sig) }
                _ => one = false,
            }
        }
        if one && hole.is_none() {
            return match fix(e.val(&|i| Get::Col(&cols[at(i)]).v(0))) { V::Null => D::Missing, V::Time(t) if time => D::Ms(vec![t; self.n]), v => D::Val(v) }.into();
        }
        let want = self.want.borrow();
        if let (true, Some((h, n))) = (one, hole) {
            let have = self.c.calc.borrow().get(&(id, sig.clone())).cloned();
            if have.is_some() || n <= 4 * want.as_ref().map_or(self.n, |w| w.len()) + 64 {
                let d = have.unwrap_or_else(|| {
                    let t: Vec<V> = (0..n).map(|k| fix(e.val(&|i| match &cols[at(i)].d { D::Dict(_, d) => d.v(k), _ => Get::Col(&cols[at(i)]).v(0) }))).collect();
                    let mut s = Strs::new();
                    t.iter().for_each(|v| { s.buf.extend(v.text()); s.end() });
                    let miss = t.iter().any(|v| v.is_null()).then(|| t.iter().map(|v| v.is_null()).collect());
                    let d = Rc::new(Dict { id: self.c.id(), n, d: Data::Str(s), typed: Some(t), text: OnceCell::new(), miss, ints: OnceCell::new(), nums: OnceCell::new() });
                    self.c.calc.borrow_mut().insert((id, sig), d.clone());
                    d
                });
                return if time { ms(self.codes(h).iter().map(|&k| d.v(k as usize)).collect()) } else { D::Dict(h, d).into() };
            }
        }
        let get: Vec<Get> = cols.iter().map(|c| self.get(c)).collect();
        let one = |r: usize| fix(e.val(&|i| get[at(i)].v(r)));
        let v: Vec<V> = match &*want { None => (0..self.n).map(one).collect(), Some(w) => { let mut v = vec![V::Null; self.n]; w.iter().for_each(|&r| v[r as usize] = one(r as usize)); v } };
        if time { return ms(v) }
        let null = v.iter().any(|x| x.is_null()).then(|| v.iter().map(|x| x.is_null()).collect());
        Col { d: D::Vals(v), null }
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

    fn holes(&self) -> usize { match &self.src { Src::Group(g) => memchr::memchr_iter(HOLE, self.view().skel(*g)).count(), Src::Text(l) => l.nc } }

    // --- conditions
    fn eval(&self, x: &X) -> M {
        match x {
            X::Const(c) => M::All(*c),
            X::And(v) => { let mut m = M::All(1); for x in v { if matches!(m, M::All(0)) { break } m = m.zip(self.eval(x), and) } m }
            X::Or(v) => { let mut m = M::All(0); for x in v { if matches!(m, M::All(1)) { break } m = m.zip(self.eval(x), or) } m }
            X::Not(x) => match self.eval(x) { M::All(a) => M::All(not(a)), M::Rows(mut v) => { v.iter_mut().for_each(|x| *x = not(*x)); M::Rows(v) } },
            X::Calc(e, id) => {
                let bit = |v: &V| match v { V::Num(Num::I(x)) => *x as u8, _ => 2 };
                // The name keeps the result as it is.
                let c = self.calc(e, 2 * id + 1, "\0");
                match &c.d {
                    D::Missing => M::All(2),
                    D::Val(v) => M::All(bit(v)),
                    D::Dict(h, d) => { let b: Vec<u8> = d.typed.as_ref().unwrap().iter().map(bit).collect(); M::Rows(self.codes(*h).iter().map(|&k| b[k as usize]).collect()) }
                    D::Vals(v) => M::Rows(v.iter().map(bit).collect()),
                    _ => unreachable!(),
                }
            }
            X::Fold(w, all, id) => {
                let mut m = M::All(0);
                for h in 0..self.holes() { if matches!(m, M::All(1)) { break } m = m.zip(self.each(&self.hole(h, Json::No), &|v| w.matches(v), 0, *id), or) }
                let Some(all) = all else { return m };
                let rows: Vec<u32> = match &m { M::All(1) => (0..self.n as u32).collect(), M::All(_) => return m, M::Rows(v) => (0..self.n as u32).filter(|&r| v[r as usize] == 1).collect() };
                let (l, mut m) = (self.lines(Some(&rows)), vec![0; self.n]);
                rows.iter().enumerate().for_each(|(i, &r)| m[r as usize] = all.matches(l.get(i)) as u8);
                M::Rows(m)
            }
            X::Test(f, t, miss, id) => {
                if let Some(Spec::Pieces(p, _)) = &self.r.fields[*f] {
                    match (&p[..], t, &self.src) {
                        // Addresses and ids are compared as stored.
                        ([Piece::Hole(h)], Test::Is(v), Src::Group(g)) => if let Some(hit) = self.view().equal(*g, *h, &Needle::new(v)) {
                            if hit.is_empty() && !matches!(self.view().col(*g, *h), Data::Str(_)) { return M::All(0) }
                            if !hit.is_empty() { let mut m = vec![0; self.n]; hit.iter().for_each(|&r| m[r as usize] = 1); return M::Rows(m) }
                        },
                        // A text without delimiters cannot reach across the fixed text between two values.
                        ([_, _, ..], Test::Like(g), _) if self.p.calc[*f].is_none() && g.contains().is_some_and(|l| !l.iter().any(|&c| is_delim(c))) && p.windows(2).all(|w| !matches!(w, [Piece::Hole(_), Piece::Hole(_)])) => {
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
                let mut m = M::All(0);
                for h in 0..self.holes() { if matches!(m, M::All(1)) { break } m = m.zip(self.each(&self.hole(h, Json::No), &|v| w.matches(v), 0, *id), or) }
                m
            }
            X::Time(a, b) => {
                let c = self.col(self.p.time_col);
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
            D::Val(v) => return M::All(f(&v.text()) as u8),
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
            (D::Val(v), _) => return M::All(test_value(t, v) as u8),
            (D::Vals(v), _) => v.iter().map(|v| (!v.is_null() && test_value(t, v)) as u8).collect(),
            (D::Dict(_, d), _) if d.typed.is_some() => return self.entries(c, &|_| false, &|d| d.typed.as_ref().unwrap().iter().map(|v| (!v.is_null() && test_value(t, v)) as u8).collect(), miss, id),
            (D::Int(v) | D::Pos(v) | D::Ms(v), Test::Num(op, Num::I(n)) | Test::Order(op, Some(Num::I(n)), _)) => ints(v, *op, *n),
            (D::Int(v) | D::Pos(v), Test::Is(x)) => match parse_int(x) { Some(n) => ints(v, Op::Eq, n as i64), None => return M::All(0) },
            (D::Ms(_) | D::Pos(_), _) => { let g = Get::Col(c); (0..self.n).map(|r| match g.v(r) { V::Null => miss, v => test_value(t, &v) as u8 }).collect() }
            (D::Int(_), Test::Like(g)) if g.contains().is_some_and(|l| !l.iter().all(|c| c.is_ascii_digit())) => return M::All(0),
            (D::Str(s), Test::Like(g)) if g.contains().is_some() => find_all(s, g),
            (D::Dict(..), Test::Like(g)) if g.contains().is_some() => {
                let l = g.contains().unwrap();
                let all = |d: &Dict| if matches!(d.d, Data::Int(_)) && !l.iter().all(|c| c.is_ascii_digit()) { vec![0; d.n] } else { find_all(d.s(), g) };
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
fn find_all(s: &Strs, g: &Glob) -> Vec<u8> {
    let l = g.contains().unwrap();
    let low = if g.fold { s.buf.to_ascii_lowercase() } else { vec![] };
    let buf = if g.fold { &low } else { &s.buf };
    let (mut m, mut r, mut from) = (vec![0u8; s.len()], 0, 0);
    let f = memchr::memmem::Finder::new(l);
    while let Some(i) = f.find(&buf[from..]).map(|i| i + from) {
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
    fn times(&mut self, x: Num, k: u64) { self.n += k; match x { Num::I(i) => self.int += i as i128 * k as i128, Num::D(d) => self.nano += d * k as i128, Num::F(f) => self.f += f * k as f64 } }
    fn merge(&mut self, o: &Total) { self.int += o.int; self.nano += o.nano; self.f += o.f; self.n += o.n }
    fn exact(&self) -> i128 { self.int * NANO + self.nano }
}
/// Count, sum and sum of squares: exact for whole numbers of ordinary size, the rest as mean and sum of squared differences.
#[derive(Clone, Default, Debug)]
struct Moments { n: i128, s: i128, q: i128, fn_: f64, mean: f64, m2: f64 }
impl Moments {
    fn add(&mut self, x: Num, k: u64) {
        match x { Num::I(i) if i.unsigned_abs() < 1 << 40 => { let (i, k) = (i as i128, k as i128); self.n += k; self.s += i * k; self.q += i * i * k } x => self.join(k as f64, x.f64(), 0.0) }
    }
    fn join(&mut self, n: f64, mean: f64, m2: f64) {
        if n == 0.0 { return }
        let (t, d) = (self.fn_ + n, mean - self.mean);
        self.m2 += m2 + d * d * self.fn_ * n / t;
        self.mean += d * n / t;
        self.fn_ = t;
    }
    fn merge(&mut self, o: &Moments) { self.n += o.n; self.s += o.s; self.q += o.q; self.join(o.fn_, o.mean, o.m2) }
    /// Number of values and sum of squared differences from their mean.
    fn parts(&self) -> (f64, f64) {
        if self.n == 0 { return (self.fn_, self.m2) }
        let n = self.n as f64;
        let m2 = match (self.n.checked_mul(self.q), self.s.checked_mul(self.s)) { (Some(a), Some(b)) => (a - b) as f64 / n, _ => self.q as f64 - self.s as f64 / n * self.s as f64 };
        let mut t = self.clone();
        t.join(n, self.s as f64 / n, m2);
        (t.fn_, t.m2)
    }
}
/// What `fieldsummary` knows about a field. Memory is bounded: with very many different values, rare ones are forgotten.
#[derive(Clone, Default, Debug)]
struct Tally { n: u64, num: u64, sum: Total, /** with their numbers, if they are any */ min: Option<(V, Option<Num>)>, max: Option<(V, Option<Num>)>, values: FxHashMap<Vec<u8>, u64>, /** the smallest hashes, once values were forgotten: their density tells how many there are */ hashes: Option<BTreeSet<u64>> }
const KEPT: usize = 5000;
const HASHES: usize = 4096;
fn hash(v: &[u8]) -> u64 { xxh3_128(v) as u64 }
fn note(h: &mut BTreeSet<u64>, x: u64) { if h.len() < HASHES { h.insert(x); } else if *h.last().unwrap() > x && h.insert(x) { h.pop_last(); } }
impl Tally {
    fn edge(&mut self, v: &V, x: Option<Num>) {
        if self.min.as_ref().is_none_or(|m| v.cmp_as(x, &m.0, m.1).is_lt()) { self.min = Some((v.clone(), x)) }
        if self.max.as_ref().is_none_or(|m| v.cmp_as(x, &m.0, m.1).is_gt()) { self.max = Some((v.clone(), x)) }
    }
    fn add(&mut self, v: &V, k: u64) {
        self.n += k;
        let x = v.num();
        self.edge(v, x);
        if let Some(x) = x { self.num += k; self.sum.times(x, k) }
        let t = v.text();
        if let Some(h) = &mut self.hashes { note(h, hash(&t)) }
        *self.values.entry(t).or_default() += k;
        self.trim();
    }
    fn hashed(&mut self) -> &mut BTreeSet<u64> { let v = &self.values; self.hashes.get_or_insert_with(|| { let mut h = BTreeSet::new(); v.keys().for_each(|k| note(&mut h, hash(k))); h }) }
    fn trim(&mut self) {
        if self.values.len() <= 2 * KEPT { return }
        self.hashed();
        let mut v: Vec<(Vec<u8>, u64)> = self.values.drain().collect();
        v.select_nth_unstable_by(KEPT, |a, b| b.1.cmp(&a.1));
        v.truncate(KEPT);
        self.values.extend(v);
    }
    fn merge(&mut self, mut o: Tally) {
        if self.hashes.is_some() || o.hashes.is_some() { let h = std::mem::take(o.hashed()); let m = self.hashed(); h.into_iter().for_each(|x| note(m, x)) }
        self.n += o.n;
        self.num += o.num;
        self.sum.merge(&o.sum);
        [&o.min, &o.max].into_iter().flatten().for_each(|v| self.edge(&v.0, v.1));
        o.values.into_iter().for_each(|(v, k)| *self.values.entry(v).or_default() += k);
        self.trim();
    }
    fn distinct(&self) -> i64 { match &self.hashes { Some(h) if h.len() == HASHES => ((HASHES - 1) as f64 / (*h.last().unwrap() as f64 / u64::MAX as f64)).round().min(self.n as f64) as i64, Some(h) => h.len() as i64, None => self.values.len() as i64 } }
    /// Count, distinct count, whether that is exact, largest, mean, smallest, number of numbers, frequent values as JSON.
    fn row(&self, n: usize) -> Vec<V> {
        let int = |n: i64| V::Num(Num::I(n));
        let end = |v: &Option<(V, Option<Num>)>| match v { None => V::Null, Some((V::Str(s), _)) => settled(s), Some((v, _)) => v.clone() };
        let mut v: Vec<(&Vec<u8>, u64)> = self.values.iter().map(|(v, k)| (v, *k)).collect();
        v.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let mut j = String::from("[");
        for (i, (v, k)) in v.into_iter().take(n).enumerate() { if i > 0 { j.push(',') } j.push_str("{\"value\":"); json_str(&mut j, v); j.push_str(&format!(",\"count\":{k}}}")) }
        let mean = if self.num == 0 { V::Null } else { eval::num((self.sum.exact() as f64 / 1e9 + self.sum.f) / self.num as f64) };
        vec![int(self.n as i64), int(self.distinct()), int(self.hashes.is_none() as i64), end(&self.max), mean, end(&self.min), int(self.num as i64), V::Str((j + "]").into_bytes())]
    }
}
#[derive(Clone, Debug)]
enum St {
    Field(Box<Tally>),
    Count(u64), Sum(Total), Avg(Total), Min(Option<V>), Max(Option<V>), Dc(FxHashSet<u128>),
    Values(u32, FxHashSet<Vec<u8>>),
    /// Value and place in the log.
    List(u32, Vec<(u64, Vec<u8>)>),
    /// The value with the smallest or largest time and place; the time is 0 for first and last.
    Edge(bool, Option<(i64, u64)>, V),
    /// How often every number occurs.
    Perc(u32, FxHashMap<(u8, u128), u64>),
    Mode(FxHashMap<Vec<u8>, u64>),
    Range(Option<(Num, Num)>),
    Var(bool, bool, Moments),
}
fn bits(x: Num) -> (u8, u128) { match x { Num::I(i) => (0, i as i128 as u128), Num::D(d) => (1, d as u128), Num::F(f) => (2, f.to_bits() as u128) } }
fn unbits((k, b): (u8, u128)) -> Num { match k { 0 => Num::I(b as i64), 1 => Num::D(b as i128), _ => Num::F(f64::from_bits(b as u64)) } }
/// The value that a text from the log stands for in a result.
fn settled(s: &[u8]) -> V { Num::parse(s).map_or_else(|| V::Str(s.to_vec()), V::Num) }
impl St {
    fn new(f: Func) -> St {
        match f {
            Func::Count => St::Count(0), Func::Sum => St::Sum(Total::default()), Func::Avg => St::Avg(Total::default()), Func::Min => St::Min(None), Func::Max => St::Max(None), Func::Dc => St::Dc(Default::default()),
            Func::Values(n) => St::Values(n, Default::default()), Func::List(n) => St::List(n, vec![]), Func::First | Func::Earliest => St::Edge(false, None, V::Null), Func::Last | Func::Latest => St::Edge(true, None, V::Null),
            Func::Perc(p) => St::Perc(p, Default::default()), Func::Mode => St::Mode(Default::default()), Func::Summary(_) => St::Field(Default::default()), Func::Range => St::Range(None), Func::Var { all, root } => St::Var(all, root, Moments::default()),
        }
    }
    /// Entries that take memory.
    fn size(&self) -> usize { match self { St::Dc(s) => s.len(), St::Values(_, s) => s.len(), St::List(_, l) => l.len(), St::Perc(_, m) => m.len(), St::Mode(m) => m.len(), _ => 0 } }
    fn better(&mut self, v: V) {
        let (o, want) = match self { St::Min(o) => (o, Ordering::Less), St::Max(o) => (o, Ordering::Greater), _ => unreachable!() };
        if o.as_ref().is_none_or(|x| v.cmp(x) == want) { *o = Some(v) }
    }
    fn add(&mut self, v: &V, k: u64) {
        if v.is_null() { return }
        match self {
            St::Count(n) => *n += k,
            St::Sum(t) | St::Avg(t) => if let Some(x) = v.num() { (0..k).for_each(|_| t.add(x)) },
            St::Dc(s) => { s.insert(xxh3_128(&v.text())); }
            St::Values(_, s) => { if let V::List(l) = v { s.extend(l.iter().cloned()) } else { s.insert(v.text()); } self.trim() }
            St::Mode(m) => *m.entry(v.text()).or_default() += k,
            St::Min(_) | St::Max(_) => self.better(v.clone()),
            St::Perc(..) | St::Range(_) | St::Var(..) => if let Some(x) = v.num() { self.number(x, k) },
            St::Field(t) => t.add(v, k),
            St::List(..) | St::Edge(..) => unreachable!("needs a place"),
        }
    }
    /// Undo `add` for count, sum and avg.
    fn take(&mut self, v: &V) {
        match self {
            St::Count(n) => *n -= !v.is_null() as u64,
            St::Sum(t) | St::Avg(t) => if let Some(x) = v.num() { t.n -= 1; match x { Num::I(i) => t.int -= i as i128, Num::D(d) => t.nano -= d, Num::F(f) => t.f -= f } },
            _ => unreachable!(),
        }
    }
    fn number(&mut self, x: Num, k: u64) {
        match self {
            St::Perc(_, m) => *m.entry(bits(x)).or_default() += k,
            St::Range(r) => *r = Some(r.map_or((x, x), |(a, b)| (if x.cmp(a).is_lt() { x } else { a }, if x.cmp(b).is_gt() { x } else { b }))),
            St::Var(_, _, m) => m.add(x, k),
            _ => unreachable!(),
        }
    }
    /// `at`: time and place of the value.
    fn place(&mut self, at: (i64, u64), v: impl FnOnce() -> V) {
        match self {
            St::Edge(last, best, x) => if best.is_none_or(|b| if *last { at >= b } else { at < b }) { *best = Some(at); *x = v() },
            St::List(..) => { let St::List(_, l) = self else { unreachable!() }; match v() { V::List(v) => l.extend(v.into_iter().map(|v| (at.1, v))), v => l.push((at.1, v.text())) } self.trim() }
            _ => unreachable!(),
        }
    }
    /// Drop what a limited list cannot show any more.
    fn trim(&mut self) {
        match self {
            St::Values(n @ 1.., s) if s.len() > 2 * *n as usize + 64 => { let mut v: Vec<Vec<u8>> = s.drain().collect(); by_value(&mut v); v.truncate(*n as usize); s.extend(v) }
            St::List(n @ 1.., l) if l.len() > 2 * *n as usize + 64 => { l.sort_by_key(|x| x.0); l.truncate(*n as usize) }
            _ => {}
        }
    }
    fn merge(&mut self, o: St) {
        match (&mut *self, o) {
            (St::Count(a), St::Count(b)) => *a += b,
            (St::Sum(a), St::Sum(b)) | (St::Avg(a), St::Avg(b)) => a.merge(&b),
            (St::Dc(a), St::Dc(mut b)) => { if b.len() > a.len() { std::mem::swap(a, &mut b) } a.extend(b) }
            (St::Min(_), St::Min(Some(v))) | (St::Max(_), St::Max(Some(v))) => self.better(v),
            (St::Values(_, a), St::Values(_, mut b)) => { if b.len() > a.len() { std::mem::swap(a, &mut b) } a.extend(b); self.trim() }
            (St::List(_, a), St::List(_, b)) => { a.extend(b); self.trim() }
            (St::Edge(..), St::Edge(_, Some(at), v)) => self.place(at, || v),
            (St::Perc(_, a), St::Perc(_, mut b)) => { if b.len() > a.len() { std::mem::swap(a, &mut b) } b.into_iter().for_each(|(k, n)| *a.entry(k).or_default() += n) }
            (St::Field(a), St::Field(b)) => a.merge(*b),
            (St::Mode(a), St::Mode(mut b)) => { if b.len() > a.len() { std::mem::swap(a, &mut b) } b.into_iter().for_each(|(k, n)| *a.entry(k).or_default() += n) }
            (St::Range(_), St::Range(Some((a, b)))) => { self.number(a, 1); self.number(b, 1) }
            (St::Var(_, _, a), St::Var(_, _, b)) => a.merge(&b),
            _ => {}
        }
    }
    fn result(&self) -> V {
        let list = |v: Vec<Vec<u8>>| if v.is_empty() { V::Null } else { V::List(v) };
        match self {
            St::Count(n) => V::Num(Num::I(*n as i64)),
            St::Sum(t) if t.n == 0 => V::Null,
            St::Sum(t) => V::Num(if t.f == 0.0 { Num::exact(t.exact()) } else { Num::F(t.exact() as f64 / 1e9 + t.f) }),
            St::Avg(t) if t.n == 0 => V::Null,
            St::Avg(t) => V::Num(Num::F((t.exact() as f64 / 1e9 + t.f) / t.n as f64)),
            St::Min(v) | St::Max(v) => match v { None => V::Null, Some(V::Str(s)) => settled(s), Some(v) => v.clone() },
            St::Dc(s) => V::Num(Num::I(s.len() as i64)),
            St::Values(n, s) => { let mut v: Vec<Vec<u8>> = s.iter().cloned().collect(); by_value(&mut v); if *n > 0 { v.truncate(*n as usize) } list(v) }
            St::List(n, l) => { let mut l = l.clone(); l.sort_by_key(|x| x.0); if *n > 0 { l.truncate(*n as usize) } list(l.into_iter().map(|x| x.1).collect()) }
            St::Edge(_, _, v) => if let V::Str(s) = v { settled(s) } else { v.clone() },
            St::Perc(p, m) => {
                // The value at place p*n, counted from 0: for the median of an even number the larger one, as in SPL.
                let mut v: Vec<(Num, u64)> = m.iter().map(|(&k, &n)| (unbits(k), n)).collect();
                v.sort_by(|a, b| a.0.cmp(b.0));
                let n: u64 = v.iter().map(|x| x.1).sum();
                if n == 0 { return V::Null }
                let mut at = ((n as u128 * *p as u128 / 100_000) as u64).min(n - 1);
                V::Num(v.into_iter().find(|x| if at < x.1 { true } else { at -= x.1; false }).unwrap().0)
            }
            St::Mode(m) => m.iter().map(|(k, n)| (n, V::Str(k.clone()))).min_by(|a, b| b.0.cmp(a.0).then_with(|| a.1.cmp(&b.1))).map_or(V::Null, |x| settled(&x.1.text())),
            St::Field(_) => unreachable!("a row of its own"),
            St::Range(r) => r.map_or(V::Null, |(a, b)| eval::arith('-', b, a)),
            St::Var(all, root, m) => {
                let (n, m2) = m.parts();
                if n == 0.0 { return V::Null }
                // One value has no spread.
                let v = if n == 1.0 { 0.0 } else { (m2 / if *all { n } else { n - 1.0 }).max(0.0) };
                eval::num(if *root { v.sqrt() } else { v })
            }
        }
    }
}
/// Numbers by value, then texts.
fn by_value(v: &mut [Vec<u8>]) { v.sort_by_cached_key(|x| Sorted(V::Str(x.clone()))) }
struct Sorted(V);
impl PartialEq for Sorted { fn eq(&self, o: &Sorted) -> bool { self.0.cmp(&o.0).is_eq() } }
impl Eq for Sorted {}
impl PartialOrd for Sorted { fn partial_cmp(&self, o: &Sorted) -> Option<Ordering> { Some(self.cmp(o)) } }
impl Ord for Sorted { fn cmp(&self, o: &Sorted) -> Ordering { self.0.cmp(&o.0) } }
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
    Any(Vec<St>),
}
impl Acc {
    fn new(keys: Vec<KeyVals>, cards: Vec<usize>, rep: Option<Vec<Vec<u32>>>, n: usize, aggs: &[(Func, Option<usize>)]) -> Acc {
        let arrs = aggs.iter().map(|&(f, c)| match f {
            Func::Count => if c.is_none() { Arr::Rows } else { Arr::Count(vec![0; n]) },
            Func::Sum | Func::Avg => Arr::Sum { v: vec![(0, 0); n], bound: 0, rest: None },
            Func::Min => Arr::Best { max: false, int: vec![i64::MAX; n], any: None },
            Func::Max => Arr::Best { max: true, int: vec![i64::MIN; n], any: None },
            Func::Dc => Arr::Dc { codes: vec![], hashes: vec![] },
            f => Arr::Any(vec![St::new(f); n]),
        }).collect();
        Acc { keys, cards, rep, rows: vec![0; n], arrs }
    }
    fn flush(mut self, aggs: &[(Func, Option<usize>)], keep_null: bool, out: &mut Groups) -> usize {
        let mut key = vec![];
        let mut slot: FxHashMap<u32, Vec<u8>> = Default::default();
        let dc = self.arrs.iter().any(|a| matches!(a, Arr::Dc { .. }));
        let before = out.len();
        let mut codes = vec![0; self.keys.len()];
        let mut more = 0;
        for g in 0..self.rows.len() {
            if self.rows[g] == 0 { continue }
            key.clear();
            let mut x = g;
            if let (None, [_]) = (&self.rep, &self.keys[..]) { codes[0] = g } else { for k in (0..self.keys.len()).rev() { match &self.rep { Some(r) => codes[k] = r[k][g] as usize, None => { codes[k] = x % self.cards[k]; x /= self.cards[k] } } } }
            let mut null = false;
            for (k, &c) in self.keys.iter().zip(&codes) {
                // The common case without a copy of the text.
                if let KeyVals::Dict(d) = k { if d.typed.is_none() && !d.missing(c) { key.push(3); put_bytes(&mut key, d.s().get(c)); continue } }
                let v = k.v(c);
                null |= v.is_null();
                v.key(&mut key);
            }
            if null && !keep_null { continue }
            if dc { slot.insert(g as u32, key.clone()); }
            let group = match out.get_mut(&key) { Some(g) => g, None => out.entry(key.clone()).or_insert_with(|| aggs.iter().map(|a| St::new(a.0)).collect()) };
            for (st, a) in group.iter_mut().zip(&mut self.arrs) {
                match (st, a) {
                    (st, Arr::Any(v)) => { let n = st.size(); st.merge(std::mem::replace(&mut v[g], St::Count(0))); more += st.size().saturating_sub(n) }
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
        let mut new = out.len() - before + more;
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
        new
    }
}

fn add(g: &mut Groups, o: Groups) { for (k, s) in o { match g.get_mut(&k) { Some(t) => t.iter_mut().zip(s).for_each(|(a, b)| a.merge(b)), None => { g.insert(k, s); } } } }

/// The aggregation that runs inside the cells.
struct AggPlan { keys: Vec<usize>, span: Option<(i64, i64)>, /** column of `_time`, if it is needed */ time: usize, aggs: Vec<(Func, Option<usize>)>, keep_null: bool }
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
    fn aggregate(&self, a: &AggPlan, unit: usize, sel: &Sel, times: Option<(i64, i64)>, out: &mut Accs) {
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
            let c = self.col(a.time);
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
                D::Const(_) | D::Missing | D::Val(_) => { let v = Get::Col(c).v(0); put_var(&mut sig, 1); v.key(&mut sig); cards.push(1); codes.push(None); keys.push(KeyVals::One(v)) }
                _ => {
                    share = false;
                    let g = self.get(c);
                    let mut l = Intern::default();
                    let mut k = vec![0; n];
                    // Neighbouring rows often have the same time.
                    let mut last = None;
                    if let (D::Ms(t), None) = (&c.d, &c.null) {
                        let mut at: FxHashMap<i64, u32> = Default::default();
                        let mut code = |t: i64| match last { Some((x, k)) if x == t => k, _ => { let k = *at.entry(t).or_insert_with(|| { l.v.push(V::Time(t)); l.v.len() as u32 - 1 }); last = Some((t, k)); k } };
                        match sel { None => (0..n).for_each(|r| k[r] = code(t[r])), Some(s) => s.iter().for_each(|&r| k[r as usize] = code(t[r as usize])) }
                    } else { match sel { None => (0..n).for_each(|r| k[r] = l.code(g.v(r))), Some(s) => s.iter().for_each(|&r| k[r as usize] = l.code(g.v(r as usize))) } }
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
                        for x in p { any[(x >> 32) as usize].add(&d.v(x as u32 as usize), 1) }
                    } else { let get = self.get(&c); rows!(n, sel, gid, |r, g| any[g].add(&get.v(r), 1)) }
                }
                Arr::Any(v) if matches!(f, Func::List(_) | Func::First | Func::Last | Func::Earliest | Func::Latest) => {
                    let (get, time) = (self.get(&c), f.timed().then(|| self.col(a.time)));
                    let mut p: Vec<(u32, u32)> = Vec::with_capacity(m);
                    rows!(n, sel, gid, |r, g| p.push((r as u32, g as u32)));
                    // From the end, so that the first value seen is mostly the one that stays.
                    if matches!(f, Func::Last | Func::Latest) { p.reverse() }
                    let gaps = if let D::Dict(h, d) = &c.d { d.miss.as_ref().map(|m| (self.codes(*h), m)) } else { None };
                    let missing = |r: usize| null(r) || gaps.as_ref().is_some_and(|(k, m)| m[k[r] as usize]);
                    for (r, g) in p {
                        let r = r as usize;
                        if missing(r) { continue }
                        let t = match &time { None => 0, Some(t) => match (&t.d, &t.null) { (D::Ms(_), Some(n)) if n[r] => continue, (D::Ms(t), _) => t[r], _ => break } };
                        v[g as usize].place((t, (unit as u64) << 32 | self.line(r) as u64), || get.v(r));
                    }
                }
                Arr::Any(v) => match &c.d {
                    D::Const(_) | D::Val(_) if gid.is_none() => v[0].add(&Get::Col(&c).v(0), m as u64),
                    D::Dict(h, d) => {
                        // Each combination of group and value once, with its number.
                        let k = self.codes(*h);
                        let mut p = Vec::with_capacity(m);
                        rows!(n, sel, gid, |r, g| p.push((g as u64) << 32 | k[r] as u64));
                        p.sort_unstable();
                        for x in p.chunk_by(|a, b| a == b) { v[(x[0] >> 32) as usize].add(&d.v(x[0] as u32 as usize), x.len() as u64) }
                    }
                    D::Int(x) if !matches!(f, Func::Values(_) | Func::Mode | Func::Summary(_)) => rows!(n, sel, gid, |r, g| if !null(r) { v[g].number(Num::I(x[r]), 1) }),
                    _ => { let get = self.get(&c); rows!(n, sel, gid, |r, g| v[g].add(&get.v(r), 1)) }
                },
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
struct Plan { names: Vec<String>, calc: Vec<Option<E>>, defs: Defs, time_field: usize, time_col: usize, /** tested one after the other */ filter: Vec<X>, time: Option<(i64, i64)>, agg: Option<AggPlan>, sort: Vec<(usize, bool)>, limit: usize, dedup: Option<Dedup> }
/// Places of the fields in a row.
struct Dedup { n: usize, at: Vec<usize>, empty: bool }
/// Where a row of the answer came from: unit, frame (0: text), row in it, line number.
#[derive(Clone, Copy)]
struct At { unit: u32, group: u32, row: u32, line: u32 }
struct Row { v: Vec<V>, at: Option<At> }
struct Job<'a> { parts: Vec<Option<Arc<Core>>>, tails: Vec<&'a [u8]>, units: Vec<Unit>, stop: AtomicBool, why: Mutex<Option<Result<&'static str, String>>>, held: AtomicUsize, bytes: AtomicU64, read: AtomicUsize, untimed: AtomicU64, deadline: Option<Instant>, progress: Option<(Arc<dyn Fn(usize, usize) + Send + Sync>, AtomicUsize)>, o: &'a Options }
struct Worker<'a> { job: &'a Job<'a>, open: Option<(usize, Store)>, skels: FxHashMap<Vec<u8>, Rc<Resolved>> }
impl Drop for Worker<'_> { fn drop(&mut self) { self.close() } }
impl<'a> Worker<'a> {
    fn close(&mut self) { if let Some((_, s)) = self.open.take() { self.job.bytes.fetch_add(s.bytes.get(), Relaxed); } }
    fn resolve(&mut self, p: &Plan, skel: &[u8]) -> Rc<Resolved> {
        if let Some(r) = self.skels.get(skel) { return r.clone() }
        let mut all = p.defs.resolve(skel);
        let r = Rc::new(Resolved { fields: p.names.iter().zip(&p.calc).map(|(n, c)| if c.is_some() { None } else { all.iter().position(|x| x.0 == *n) }.map(|i| all.swap_remove(i).1)).collect(), time: if p.defs.time.is_some() { None } else { fields::time_hole(skel) } });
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
            let c = Cell { st, view, text: raw.unwrap_or_default(), at: unit.at, dicts: Default::default(), memo: Default::default(), hits: Default::default(), calc: Default::default(), ids: Default::default(), order: OnceCell::new(), starts: OnceCell::new() };
            let c = &c;
            let mut go = |n: usize, r: Rc<Resolved>, src: Src| f(&Frame { c, p, n, r, src, cols: RefCell::new(vec![None; p.names.len()]), want: RefCell::new(None) });
            for g in 0..c.view.as_ref().map_or(0, |v| v.groups()) { let v = c.view.as_ref().unwrap(); let r = self.resolve(p, v.skel(g)); go(v.rows(g), r, Src::Group(g)) }
            if !c.text.is_empty() { for l in split_lines(&c.text) { let r = self.resolve(p, &l.skel); go(l.nos.len(), r, Src::Text(l)) } }
        });
        if store.is_some() { self.open = store }
        if let Err(e) = r { crate::disk::corrupt(match unit.src { Where::Cell(_, ci) => format!("cell {ci} of {e}"), _ => e }) }
    }
}
/// The rows of `sel` for which `m` is yes. None: there is none.
fn narrow(sel: Sel, n: usize, m: M) -> Option<Sel> {
    let v = match m { M::All(1) => return Some(sel), M::All(_) => return None, M::Rows(v) => v };
    let s: Vec<u32> = match sel {
        Some(s) => s.into_iter().filter(|&r| v[r as usize] == 1).collect(),
        None => {
            let k = v.iter().filter(|&&x| x == 1).count();
            if k == n { return Some(None) }
            let mut s = Vec::with_capacity(k);
            v.iter().enumerate().for_each(|(i, &x)| if x == 1 { s.push(i as u32) });
            s
        }
    };
    (!s.is_empty()).then_some(Some(s))
}
impl Job<'_> {
    /// The rows of a frame that pass the filter. None: no row does.
    fn select(&self, p: &Plan, u: &Unit, f: &Frame) -> Option<Sel> {
        let mut m = f.eval(&p.filter[0]);
        if let (Some((a, b)), false) = (p.time, u.in_time) {
            if !matches!(m, M::All(0 | 2)) { m = m.zip(f.eval(&X::Time(a, b)), and) }
            if u.times.is_none() {
                let c = f.col(p.time_col);
                self.untimed.fetch_add(match (&c.d, &c.null) { (D::Missing, _) => f.n as u64, (_, Some(n)) => n.iter().filter(|&&x| x).count() as u64, _ => 0 }, Relaxed);
            }
        }
        let mut sel = narrow(None, f.n, m)?;
        for x in &p.filter[1..] {
            *f.want.borrow_mut() = sel.clone();
            sel = narrow(sel, f.n, f.eval(x))?;
        }
        *f.want.borrow_mut() = sel.clone();
        Some(sel)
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
                if let Some((f, done)) = &self.progress { f(done.fetch_add(1, Relaxed) + 1, units.len()) }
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
fn look(st: &Store, words: &[&[u8]], old: &[&[u8]]) -> Option<Vec<usize>> { (!words.is_empty() || !old.is_empty()).then(|| st.candidates(words, old)) }
/// Cells of a part that can hold a match, judged by the map alone. None: no statement.
fn candidates(st: &Store, e: &Expr) -> Option<Vec<usize>> {
    match e {
        Expr::And(v) => v.iter().filter_map(|e| candidates(st, e)).reduce(|a, b| a.into_iter().filter(|x| b.binary_search(x).is_ok()).collect()),
        Expr::Or(v) => { let mut a: Vec<usize> = v.iter().map(|e| candidates(st, e)).collect::<Option<Vec<_>>>()?.concat(); a.sort_unstable(); a.dedup(); Some(a) }
        Expr::Test { field, test: Test::Is(v) | Test::Text(Op::Eq, v), .. } if !field.starts_with('_') => {
            // Times are one value although they contain delimiters.
            if parse_time(v).is_some() || v.contains(&HOLE) { return None }
            let g = Glob::new(vec![G::Lit(v.clone())]);
            let mut old = vec![];
            // JSON may spell these with an escape, and then filters of earlier builds know them by another name.
            if !v.iter().any(|c| !c.is_ascii() || c.is_ascii_control() || br#"<>&'"\+=`"#.contains(c)) {
                let mut from = 0;
                for i in 0..=v.len() { if i == v.len() || is_delim(v[i]) { if i > from && v.get(i) != Some(&b'/') { old.push(&v[from..i]) } from = i + 1 } }
            }
            look(st, &g.sure(), &old)
        }
        Expr::Test { field, test: Test::Like(g), .. } if !field.starts_with('_') && !g.g.is_empty() => {
            if g.g.iter().any(|g| matches!(g, G::Lit(l) if l.contains(&HOLE))) { return None }
            look(st, &g.sure(), &[])
        }
        // Filters of earlier builds do not know words next to a backslash. Nothing may be missing here, so those cells are read.
        Expr::Text(t) => look(st, &Query::new(t).parts(), &[]),
        Expr::Fold(w, all) => look(st, &all.as_ref().unwrap_or(w).sure(), &[]),
        Expr::Word(w) => look(st, &w.sure(), &[]),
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
    /// Place of a column; it is added if it does not exist.
    fn place(&mut self, n: &str) -> usize {
        self.names.iter().position(|x| x == n).unwrap_or_else(|| { self.names.push(n.into()); self.rows.iter_mut().for_each(|r| r.v.push(V::Null)); self.names.len() - 1 })
    }
    fn calc(&mut self, set: &[(String, E)], lenient: bool) -> Result<(), String> {
        for (n, e) in set {
            let mut names = Names::default();
            let e = e.bind(&mut |n| names.of(n));
            let at = names.v.iter().map(|f| if lenient && !n.starts_with('\0') { Ok(self.names.iter().position(|x| x == f)) } else { self.find(f) }).collect::<Result<Vec<_>, _>>()?;
            let i = self.place(n);
            for r in &mut self.rows {
                let v = e.val(&|f| at[f].map_or(V::Null, |i| r.v[i].clone()));
                r.v[i] = if n.starts_with('\0') { v } else { eval::assign(n, v) };
            }
        }
        // Names of steps in between.
        let keep: Vec<usize> = (0..self.names.len()).filter(|&i| !self.names[i].starts_with('\0')).collect();
        if keep.len() < self.names.len() { self.pick(&keep) }
        Ok(())
    }
    fn pick(&mut self, at: &[usize]) {
        self.names = at.iter().map(|&i| self.names[i].clone()).collect();
        self.rows.iter_mut().for_each(|r| r.v = at.iter().map(|&i| r.v[i].clone()).collect());
    }
    fn rename(&mut self, l: &[(String, String)]) -> Result<(), String> {
        for (a, b) in l {
            let Some(i) = self.find(a)? else { continue };
            if a == b { continue }
            let keep: Vec<usize> = (0..self.names.len()).filter(|&k| k == i || self.names[k] != *b).collect();
            self.names[i] = b.clone();
            if keep.len() < self.names.len() { self.pick(&keep) }
        }
        Ok(())
    }
    /// Rows of another answer behind these. Columns are matched by name.
    fn append(&mut self, t: &(Vec<String>, Vec<Vec<V>>)) {
        let at: Vec<usize> = t.0.iter().map(|n| self.place(n)).collect();
        for r in &t.1 {
            let mut v = vec![V::Null; self.names.len()];
            at.iter().zip(r).for_each(|(&i, x)| v[i] = x.clone());
            self.rows.push(Row { v, at: None });
        }
    }
    /// `streamstats`. `late` says why to stop; the rows from there on are dropped.
    fn stream(&mut self, pre: &[(String, E)], aggs: &[Agg], by: &[String], window: Window, current: bool, late: &dyn Fn() -> Option<&'static str>) -> Result<Option<&'static str>, String> {
        // Values that the functions read: calculated ones, or columns.
        let mut names = Names::default();
        let pre: Vec<(&str, E)> = pre.iter().map(|(n, e)| (&n[..], e.bind(&mut |f| names.of(f)))).collect();
        enum From { Row, Col(Option<usize>), Calc(usize) }
        let from = aggs.iter().map(|a| Ok(match &a.field { None => From::Row, Some(f) => match pre.iter().position(|p| p.0 == f) { Some(i) => From::Calc(i), None => From::Col(self.find(f)?) } })).collect::<Result<Vec<_>, String>>()?;
        let at = names.v.iter().map(|n| self.find(n)).collect::<Result<Vec<_>, _>>()?;
        let keys = by.iter().map(|n| self.find(n)).collect::<Result<Vec<_>, _>>()?;
        let time = if matches!(window, Window::Time(_)) || aggs.iter().any(|a| a.f.timed()) { self.find("_time")? } else { None };
        struct Seen { group: usize, t: Option<i64>, no: u64, v: Vec<V> }
        let feed = |st: &mut [St], x: &Seen| for (s, (v, a)) in st.iter_mut().zip(x.v.iter().zip(aggs)) {
            match s {
                St::List(..) | St::Edge(..) => { let t = if a.f.timed() { match x.t { Some(t) => t, None => continue } } else { 0 }; if !v.is_null() { s.place((t, x.no), || v.clone()) } }
                s => s.add(v, 1),
            }
        };
        let fresh = || aggs.iter().map(|a| St::new(a.f)).collect::<Vec<_>>();
        // What leaves a window can be taken out of these again; the others are calculated anew from the window.
        let mut slides = window != Window::All && aggs.iter().all(|a| matches!(a.f, Func::Count | Func::Sum | Func::Avg));
        let (mut ids, mut state): (FxHashMap<Vec<u8>, usize>, Vec<Vec<St>>) = (Default::default(), vec![]);
        // One window, or one for every group.
        let mut windows: Vec<VecDeque<Seen>> = vec![VecDeque::new()];
        let each = matches!(window, Window::Rows { each: true, .. });
        let mut out: Vec<Vec<V>> = Vec::with_capacity(self.rows.len());
        let (mut stopped, mut last, mut way, mut work) = (None, None, 0i8, 0usize);
        for (no, r) in self.rows.iter().enumerate() {
            if work >= 1 << 16 || no % 4096 == 0 { work = 0; stopped = late(); if stopped.is_some() { break } }
            let t = time.and_then(|i| if let V::Time(t) = r.v[i] { Some(t) } else { None });
            let mut k = vec![];
            let mut null = false;
            for i in &keys { match i.map(|i| &r.v[i]) { None | Some(V::Null) => null = true, Some(v) => put_bytes(&mut k, &v.text()) } }
            // Rows without a group, or without a time where time counts, get no values.
            if null || matches!(window, Window::Time(_)) && t.is_none() { out.push(vec![V::Null; aggs.len()]); continue }
            let group = *ids.entry(k).or_insert_with(|| { state.push(fresh()); if each { windows.push(VecDeque::new()) } state.len() - 1 });
            let v = from.iter().map(|f| match f { From::Row => V::Num(Num::I(1)), From::Col(i) => i.map_or(V::Null, |i| r.v[i].clone()), From::Calc(i) => pre[*i].1.val(&|f| at[f].map_or(V::Null, |i| r.v[i].clone())) }).collect();
            let x = Seen { group, t, no: no as u64, v };
            // Taking a float out of a sum does not give the exact sum of the rest.
            slides &= !x.v.iter().any(|v| matches!(v.num(), Some(Num::F(_))));
            let w = &mut windows[if each { group } else { 0 }];
            let result = |w: &VecDeque<Seen>, state: &[Vec<St>], work: &mut usize| -> Vec<V> {
                if window == Window::All || slides { return state[group].iter().map(|s| s.result()).collect() }
                let mut st = fresh();
                *work += w.len();
                w.iter().filter(|x| x.group == group).for_each(|x| feed(&mut st, x));
                st.iter().map(|s| s.result()).collect()
            };
            if window == Window::All {
                if !current { out.push(result(w, &state, &mut work)) }
                feed(&mut state[group], &x);
                if current { out.push(result(w, &state, &mut work)) }
                continue;
            }
            // Without the current row, the window holds that many rows before it.
            let mut x = Some(x);
            if current { let x = x.take().unwrap(); if slides { feed(&mut state[group], &x) } w.push_back(x) }
            if let (Window::Time(_), Some(t)) = (window, t) {
                // Either direction of time will do, but only one.
                let d = last.map_or(0, |l: i64| (t > l) as i8 - (t < l) as i8);
                if d as i32 * way as i32 == -1 { return Err("streamstats: time_window needs rows in the order of time; write `sort _time` in front".into()) }
                if d != 0 { way = d }
                last = Some(t);
            }
            loop {
                let old = match window {
                    Window::Rows { n, .. } => w.len() > n,
                    Window::Time(s) => w.front().is_some_and(|x| x.t.unwrap().abs_diff(t.unwrap()) >= s as u64),
                    Window::All => unreachable!(),
                };
                if !old { break }
                let x = w.pop_front().unwrap();
                if slides { state[x.group].iter_mut().zip(&x.v).for_each(|(s, v)| s.take(v)) }
            }
            out.push(result(w, &state, &mut work));
            if let Some(x) = x { if slides { feed(&mut state[group], &x) } w.push_back(x) }
        }
        self.rows.truncate(out.len());
        for (j, a) in aggs.iter().enumerate() { let i = self.place(&a.name); self.rows.iter_mut().zip(&mut out).for_each(|(r, v)| r.v[i] = std::mem::replace(&mut v[j], V::Null)) }
        Ok(stopped)
    }
    fn dedup(&mut self, n: usize, fields: &[String], empty: bool) -> Result<(), String> {
        let at = fields.iter().map(|f| self.find(f)).collect::<Result<Vec<_>, _>>()?;
        if at.iter().any(|i| i.is_none()) { if !empty { self.rows.clear() } return Ok(()) }
        dedup(&mut self.rows, &Dedup { n, at: at.into_iter().flatten().collect(), empty });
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
        let time = if a.span.is_some() { at[a.time] } else { None };
        let mut out = Groups::default();
        for (i, r) in self.rows.iter().enumerate() {
            let mut key = vec![];
            if let Some((span, off)) = a.span { let Some(V::Time(t)) = time.map(|i| &r.v[i]) else { continue }; V::Time((t - off).div_euclid(span) * span + off).key(&mut key) }
            let k: Vec<V> = a.keys.iter().map(|&f| get(r, f)).collect();
            if !a.keep_null && k.iter().any(|v| v.is_null()) { continue }
            k.iter().for_each(|v| v.key(&mut key));
            let st = out.entry(key).or_insert_with(|| a.aggs.iter().map(|a| St::new(a.0)).collect());
            for (s, (func, f)) in st.iter_mut().zip(&a.aggs) {
                match (s, f) {
                    (St::Count(n), None) => *n += 1,
                    (s @ (St::List(..) | St::Edge(..)), Some(f)) => {
                        let v = get(r, *f);
                        let t = if func.timed() { match get(r, a.time) { V::Time(t) => t, _ => continue } } else { 0 };
                        if !v.is_null() { s.place((t, i as u64), || v) }
                    }
                    (s, Some(f)) => s.add(&get(r, *f), 1),
                    _ => unreachable!(),
                }
            }
        }
        Ok(out)
    }
}
/// Keep the first rows of every combination of values.
fn dedup(rows: &mut Vec<Row>, d: &Dedup) {
    let mut seen: FxHashMap<Vec<u8>, usize> = Default::default();
    let mut k = vec![];
    rows.retain(|r| {
        // Rows without a value are not compared.
        if d.at.iter().any(|&i| r.v[i].is_null()) { return d.empty }
        k.clear();
        d.at.iter().for_each(|&i| put_bytes(&mut k, &r.v[i].text()));
        match seen.get_mut(&k) { Some(n) => { *n += 1; *n <= d.n } None => { seen.insert(k.clone(), 1); true } }
    });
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
        Cmd::Stats { aggs, by } => { let aggs = list(aggs); AggPlan { keys: by.iter().map(|f| names.of(f)).collect(), span: None, time: if aggs.iter().any(|a| a.0.timed()) { names.of("_time") } else { 0 }, aggs, keep_null: false } }
        Cmd::Timechart { agg, by, .. } => { let aggs = list(agg); let s = span.unwrap(); AggPlan { keys: by.iter().map(|f| names.of(f)).collect(), span: Some((s, origin(s, tz))), time: names.of("_time"), aggs, keep_null: true } }
        Cmd::Top { fields, by, .. } => AggPlan { keys: by.iter().chain(fields).map(|f| names.of(f)).collect(), span: None, time: 0, aggs: vec![(Func::Count, None)], keep_null: false },
        Cmd::Summary { n, fields } => AggPlan { keys: vec![], span: None, time: 0, aggs: fields.iter().flatten().map(|f| (Func::Summary(*n), Some(names.of(f)))).collect(), keep_null: false },
        _ => return None,
    })
}
/// Turn groups into the table that the command shows.
fn finish(c: &Cmd, g: Groups, span: Option<i64>, tz: i64, range: (Option<i64>, Option<i64>)) -> Result<Table, String> {
    let nk = match c { Cmd::Stats { by, .. } => by.len(), Cmd::Timechart { by, .. } => 1 + by.is_some() as usize, Cmd::Top { fields, by, .. } => fields.len() + by.len(), Cmd::Summary { .. } => 0, _ => unreachable!() };
    let v: Vec<(Vec<V>, Vec<St>)> = g.into_iter().map(|(k, s)| { let p = &mut 0; ((0..nk).map(|_| V::from_key(&k, p)).collect(), s) }).collect();
    let all: Vec<(usize, bool)> = (0..nk).map(|i| (i, false)).collect();
    // Parse every key once, not in every comparison.
    let mut keyed: Vec<(u64, Vec<Option<Num>>, (Vec<V>, Vec<St>))> = v.into_iter().map(|x| (0, x.0.iter().map(|v| v.num()).collect(), x)).collect();
    // If all first keys are plain texts, the eight bytes after what they have in common decide most comparisons.
    if nk > 0 && keyed.iter().all(|x| x.1[0].is_none() && matches!(x.2.0[0], V::Str(_))) {
        let mut same = usize::MAX;
        for i in 1..keyed.len() { if let (V::Str(a), V::Str(b)) = (&keyed[0].2.0[0], &keyed[i].2.0[0]) { same = same.min(a.iter().zip(b).take(same).take_while(|(a, b)| a == b).count()) } }
        for x in &mut keyed { if let V::Str(s) = &x.2.0[0] { let mut h = [0; 8]; h.iter_mut().zip(s.iter().skip(same)).for_each(|(h, s)| *h = *s); x.0 = u64::from_be_bytes(h) } }
    }
    keyed.sort_by(|(ha, na, a), (hb, nb, b)| ha.cmp(hb).then_with(|| (0..nk).map(|i| a.0[i].cmp_as(na[i], &b.0[i], nb[i])).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)));
    let mut v: Vec<(Vec<V>, Vec<St>)> = keyed.into_iter().map(|x| x.2).collect();
    let row = |v: Vec<V>| Row { v, at: None };
    Ok(match c {
        Cmd::Stats { aggs, by } => {
            // Without `by` there is always an answer, also for no rows at all.
            if by.is_empty() && v.is_empty() { v.push((vec![], aggs.iter().map(|a| St::new(a.f)).collect())) }
            Table { names: by.iter().cloned().chain(aggs.iter().map(|a| a.name.clone())).collect(), rows: v.into_iter().map(|(k, s)| row(k.into_iter().chain(s.iter().map(|s| s.result())).collect())).collect(), open: false }
        }
        Cmd::Summary { n, fields } => {
            let mut rows: Vec<Row> = v.pop().map_or(vec![], |x| x.1).into_iter().zip(fields.iter().flatten()).filter_map(|(s, f)| match s { St::Field(t) if t.n > 0 => Some(row(std::iter::once(V::Str(f.clone().into_bytes())).chain(t.row(*n as usize)).collect())), _ => None }).collect();
            rows.sort_by(|a, b| a.v[0].text().cmp(&b.v[0].text()));
            Table { names: ["field", "count", "distinct_count", "is_exact", "max", "mean", "min", "numeric_count", "values"].map(String::from).to_vec(), rows, open: false }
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
    match e { Expr::And(v) | Expr::Or(v) => v.iter().for_each(|e| used(e, f)), Expr::Not(e) => used(e, f), Expr::Test { field, .. } => f(field), Expr::Null(x) => f(x), Expr::Fields(a, _, b) => { f(a); f(b) } Expr::Calc(e) => e.fields(&mut |n, _| f(n)), _ => {} }
}
/// Does it look for text anywhere in the line?
fn words(e: &Expr) -> bool { match e { Expr::And(v) | Expr::Or(v) => v.iter().any(words), Expr::Not(e) => words(e), Expr::Text(_) | Expr::Word(_) | Expr::Fold(..) => true, _ => false } }
/// Fields that a command reads.
fn reads(c: &Cmd) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    match c {
        Cmd::Where(e) | Cmd::Search(e) => used(e, &mut |f| v.push(f.into())),
        // What one assignment defines, the next ones read.
        Cmd::Eval { set, .. } => { let mut new: Vec<&str> = vec![]; for (n, e) in set { e.fields(&mut |f, _| if !new.contains(&f) { v.push(f.into()) }); new.push(n) } }
        Cmd::Rename(l) => { let mut new: Vec<&str> = vec![]; for (a, b) in l { if !new.contains(&&a[..]) { v.push(a.clone()) } new.push(b) } }
        Cmd::Table(names) | Cmd::Dedup { fields: names, .. } => v.extend(names.iter().cloned()),
        Cmd::Fill(_) | Cmd::Names | Cmd::Rows(_) => {}
        Cmd::Lookup { .. } | Cmd::Join { .. } | Cmd::Append(_) | Cmd::Eventstats { .. } => unreachable!("replaced before"),
        Cmd::Streamstats { pre, aggs, by, window, .. } => {
            pre.iter().for_each(|x| x.1.fields(&mut |f, _| v.push(f.into())));
            v.extend(by.iter().cloned());
            v.extend(aggs.iter().filter_map(|a| a.field.clone()).filter(|f| !pre.iter().any(|p| p.0 == *f)));
            if matches!(window, Window::Time(_)) || aggs.iter().any(|a| a.f.timed()) { v.push("_time".into()) }
        }
        Cmd::Summary { fields, .. } => v.extend(fields.iter().flatten().cloned()),
        Cmd::Fields { remove, names } => if !remove { v.extend(names.iter().cloned()) },
        Cmd::Stats { aggs, by } => { if aggs.iter().any(|a| a.f.timed()) { v.push("_time".into()) } v.extend(by.iter().cloned()); v.extend(aggs.iter().filter_map(|a| a.field.clone())) }
        Cmd::Timechart { agg, by, .. } => { v.push("_time".into()); v.extend(by.iter().cloned()); v.extend(agg.iter().filter_map(|a| a.field.clone())) }
        Cmd::Top { fields, by, .. } => v.extend(by.iter().chain(fields).cloned()),
        Cmd::Sort { keys, .. } => v.extend(keys.iter().map(|k| k.0.clone())),
        Cmd::Head(_) => {}
    }
    v
}
fn transforms(c: &Cmd) -> bool { matches!(c, Cmd::Stats { .. } | Cmd::Timechart { .. } | Cmd::Top { .. } | Cmd::Summary { .. } | Cmd::Names) }

pub fn search(db: &Db, text: &str, o: &Options) -> Result<Answer, String> {
    let mut seen = vec![];
    let mut a = run(db, parse(text, o.now, o.tz)?, o, o.timeout.map(|t| Instant::now() + t), false, &mut seen)?;
    // An answer is as complete as the answers it is made of.
    for (damaged, stopped) in seen { damaged.into_iter().for_each(|d| if !a.damaged.contains(&d) { a.damaged.push(d) }); a.stopped = a.stopped.or(stopped) }
    Ok(a)
}
type Seen = Vec<(Vec<String>, Option<&'static str>)>;
/// Prepare a program step by step, running the searches that it depends on, and execute it.
fn run(db: &Db, mut p: Program, o: &Options, deadline: Option<Instant>, inner: bool, seen: &mut Seen) -> Result<Answer, String> {
    if o.ignore_case { p.filter = p.filter.fold() }
    let dir = o.lookups.clone().unwrap_or_else(|| db.dir.join("lookups"));
    // All rows of a search that is part of another one.
    let all = Options { max_rows: o.max_held, progress: None, ..o.clone() };
    let part = |a: Answer, seen: &mut Seen| -> Result<Answer, String> {
        if a.truncated { return Err(format!("a search inside the search has more than {} rows; narrow it down or aggregate it", o.max_held)) }
        seen.push((a.damaged.clone(), a.stopped));
        Ok(a)
    };
    let mut done: Vec<Cmd> = vec![];
    for c in p.cmds {
        let sub = |mut s: Program, seen: &mut Seen| { if s.from.is_none() && s.to.is_none() { (s.from, s.to) = (p.from, p.to) } let a = run(db, s, &all, deadline, true, seen)?; part(a, seen) };
        match c {
            Cmd::Search(e) if o.ignore_case => done.push(Cmd::Search(e.fold())),
            Cmd::Lookup { table, keys, out, new } => done.push(joined(&dir, &table, &keys, out.as_deref(), new, o.ignore_case)?),
            Cmd::Append(s) => { let a = sub(*s, seen)?; done.push(Cmd::Rows(Arc::new((a.columns, a.rows)))) }
            Cmd::Join { keys, left, sub: s } => {
                let lines = !s.cmds.iter().any(|c| transforms(c) || matches!(c, Cmd::Fields { .. } | Cmd::Table(_)));
                let a = sub(*s, seen)?;
                if let (true, Some(k)) = (lines, keys.iter().find(|k| !a.columns.contains(k))) { return Err(format!("join: the search in brackets gives whole lines; name the fields that it should add, as in `| fields {k} ...`, or aggregate `by {k}`")) }
                let t = Arc::new(table::Table::new(a.columns, a.rows.into_iter().flatten().collect(), &keys, o.ignore_case, false).map_err(|e| format!("join: in the search in brackets {e}"))?);
                let find = E::Find(t.clone(), keys.iter().map(|k| E::Field(k.clone(), 0)).collect());
                if !left { done.push(Cmd::Where(Expr::Calc(E::Call(eval::F::IsNotNull, vec![find.clone()], 0)))) }
                done.push(added(&t, find, |c| !keys.contains(c) && !c.starts_with('_')));
            }
            Cmd::Eventstats { pre, aggs, by } => {
                // First the groups, then a second pass that adds them to the rows.
                let mut cmds = done.clone();
                if !pre.is_empty() { cmds.push(Cmd::Eval { set: pre, lenient: false }) }
                cmds.push(Cmd::Stats { aggs, by: by.clone() });
                let a = part(execute(db, &Program { filter: p.filter.clone(), from: p.from, to: p.to, cmds }, &all, deadline, true)?, seen)?;
                let t = Arc::new(table::Table::new(a.columns, a.rows.into_iter().flatten().collect(), &by, false, false)?);
                let find = if by.is_empty() { E::Lit(V::Num(Num::I(0))) } else { E::Find(t.clone(), by.iter().map(|k| E::Field(k.clone(), 0)).collect()) };
                done.push(added(&t, find, |c| !by.contains(c)));
            }
            Cmd::Summary { n, fields: None } if !done.iter().any(transforms) => {
                // First find out which fields the lines have.
                let k = done.iter().position(|c| !streams(c)).unwrap_or(done.len());
                let a = part(execute(db, &Program { filter: p.filter.clone(), from: p.from, to: p.to, cmds: done[..k].iter().cloned().chain([Cmd::Names]).collect() }, &all, deadline, true)?, seen)?;
                let mut s = Scope::default();
                for c in &done { s.step(c)? }
                let mut v: Vec<String> = a.rows.iter().map(|r| String::from_utf8_lossy(&r[0].text()).into_owned()).chain(s.new.iter().cloned()).filter(|f| !f.starts_with(['_', '\0']) && s.sees(f)).collect();
                v.sort();
                v.dedup();
                done.push(Cmd::Summary { n, fields: Some(v) });
            }
            c => done.push(c),
        }
    }
    execute(db, &Program { filter: p.filter, from: p.from, to: p.to, cmds: done }, o, deadline, inner)
}
/// Columns of the row that `find` gives. Without such a row, fields keep their values.
fn added(t: &Arc<table::Table>, find: E, want: impl Fn(&String) -> bool) -> Cmd {
    let field = |f: &str| E::Field(f.into(), 0);
    let mut set = vec![("\0row".to_string(), find)];
    for (i, c) in t.columns.iter().enumerate().filter(|x| want(x.1)) {
        set.push((c.clone(), E::Call(eval::F::If, vec![E::Call(eval::F::IsNull, vec![field("\0row")], 0), field(c), E::Cell(t.clone(), i, field("\0row").into())], 0)));
    }
    Cmd::Eval { set, lenient: true }
}
/// `lookup` as calculations: the row first, then a value for every column.
fn joined(dir: &std::path::Path, name: &str, keys: &[(String, String)], out: Option<&[(String, String)]>, new: bool, fold: bool) -> Result<Cmd, String> {
    let cols: Vec<String> = keys.iter().map(|k| k.0.clone()).collect();
    let t = Arc::new(table::Table::load(dir, name, &cols, fold)?);
    let out = out.map_or_else(|| t.columns.iter().filter(|c| !cols.contains(c)).map(|c| (c.clone(), c.clone())).collect(), |o| o.to_vec());
    let field = |f: &str| E::Field(f.into(), 0);
    let mut set = vec![("\0row".to_string(), E::Find(t.clone(), keys.iter().map(|k| field(&k.1)).collect()))];
    for (c, f) in out {
        if f.starts_with('_') || f.is_empty() { return Err(format!("lookup: the name `{f}` is not possible; use `as`")) }
        let cell = E::Cell(t.clone(), t.column(&c).map_err(|e| format!("lookup: {name}: {e}"))?, field("\0row").into());
        set.push((f.clone(), if new { E::Call(eval::F::Coalesce, vec![field(&f), cell], 0) } else { cell }));
    }
    Ok(Cmd::Eval { set, lenient: true })
}
/// Commands that look at one line at a time.
fn streams(c: &Cmd) -> bool { matches!(c, Cmd::Where(_) | Cmd::Search(_) | Cmd::Eval { .. } | Cmd::Rename(_) | Cmd::Fields { .. } | Cmd::Table(_) | Cmd::Fill(_)) }

/// Which fields a command sees, as long as rows are lines.
#[derive(Default)]
struct Scope { /** given a value by a command, in order */ new: Vec<String>, gone: Vec<String>, only: Option<Vec<String>>, /** by `table`: `_time` and the like are gone too */ exact: bool }
impl Scope {
    fn sees(&self, f: &str) -> bool { !self.gone.iter().any(|x| x == f) && (self.new.iter().any(|x| x == f) || self.only.as_ref().is_none_or(|o| o.iter().any(|x| x == f) || !self.exact && f.starts_with('_'))) }
    fn define(&mut self, f: &str) {
        self.gone.retain(|x| x != f);
        if !self.new.iter().any(|x| x == f) { self.new.push(f.into()) }
        if let Some(o) = &mut self.only { if !f.starts_with(['_', '\0']) && !o.iter().any(|x| x == f) { o.push(f.into()) } }
    }
    fn hide(&mut self, f: &str) { self.new.retain(|x| x != f); if let Some(o) = &mut self.only { o.retain(|x| x != f) } self.gone.push(f.into()) }
    /// Check what a command reads and note what it changes.
    fn step(&mut self, c: &Cmd) -> Result<(), String> {
        let lenient = matches!(c, Cmd::Eval { lenient: true, .. });
        if let Some(f) = reads(c).iter().find(|f| !lenient && !self.sees(f)) { return Err(format!("`{f}` was removed by an earlier command")) }
        match c {
            Cmd::Eval { set, .. } => set.iter().for_each(|x| self.define(&x.0)),
            Cmd::Streamstats { aggs, .. } => aggs.iter().for_each(|a| self.define(&a.name)),
            // The lines may have fields of the same names: show those too.
            Cmd::Rows(t) => if !self.exact { t.0.iter().filter(|c| !c.starts_with('_') && !self.gone.contains(c)).cloned().collect::<Vec<_>>().iter().for_each(|c| self.define(c)) },
            Cmd::Rename(l) => for (a, b) in l { if a != b { self.define(b); self.hide(a) } },
            Cmd::Fields { names, .. } | Cmd::Table(names) if names.iter().any(|n| n.contains('*')) => return Err("* in field names is only possible behind stats, timechart, top or rare".into()),
            Cmd::Fields { remove: true, names } => names.iter().for_each(|n| self.hide(n)),
            Cmd::Fields { names, .. } => { self.only = Some(names.clone()); self.new.retain(|x| x.starts_with('_') || names.contains(x)) }
            Cmd::Table(names) => { let mut v: Vec<String> = vec![]; names.iter().for_each(|n| if !v.contains(n) { v.push(n.clone()) }); self.new.retain(|x| v.contains(x)); self.only = Some(v); self.exact = true }
            Cmd::Fill(_) => return Err("fillnull: name the fields to fill, as in fillnull value=0 bytes".into()),
            _ => {}
        }
        Ok(())
    }
    /// Columns of an answer made of lines.
    fn shown(&self) -> Vec<String> {
        if self.exact { return self.only.clone().unwrap() }
        let own = |v: &[String]| v.iter().filter(|x| !x.starts_with(['_', '\0'])).cloned().collect::<Vec<_>>();
        let mut v: Vec<String> = vec!["_time".into(), "_pos".into()];
        v.extend(match &self.only { Some(o) => own(o), None => own(&self.new) });
        v.push("_raw".into());
        v.retain(|x| self.sees(x));
        v
    }
}
/// What all commands behind the scan need to know.
struct Cx<'a> { o: &'a Options, deadline: Option<Instant>, span: Option<i64>, range: (Option<i64>, Option<i64>) }
/// One command on the table. `raw`: rows are still lines, whose columns are chosen when they are shown.
fn step(table: &mut Table, c: &Cmd, raw: &mut bool, cx: &Cx) -> Result<Option<&'static str>, String> {
    let Cx { o, deadline, span, range } = *cx;
    match c {
        Cmd::Where(e) | Cmd::Search(e) => {
            if words(e) { return Err("search: behind this point only conditions on fields are possible, as in user=x".into()) }
            table.keep(e)?
        }
        Cmd::Eval { set, lenient } => table.calc(set, *lenient)?,
        Cmd::Rename(l) => table.rename(l)?,
        Cmd::Rows(t) => {
            if table.rows.len() + t.1.len() > o.max_held { return Err(format!("append: more than {} rows; narrow the searches down or aggregate first", o.max_held)) }
            table.append(t)
        }
        Cmd::Streamstats { pre, aggs, by, window, current } => {
            let late = || if o.cancel.as_ref().is_some_and(|c| c.load(Relaxed)) { Some("cancelled") } else if deadline.is_some_and(|d| Instant::now() >= d) { Some("timeout") } else { None };
            if let Some(w) = table.stream(pre, aggs, by, *window, *current, &late)? { return Ok(Some(w)) }
        }
        Cmd::Dedup { n, fields, empty } => table.dedup(*n, fields, *empty)?,
        Cmd::Fill(v) => for r in &mut table.rows { for x in &mut r.v { if x.is_null() { *x = v.clone() } } },
        Cmd::Fields { .. } | Cmd::Table(_) if *raw => {}
        Cmd::Head(n) => table.rows.truncate(*n),
        Cmd::Sort { n, keys } => table.sort(keys, *n)?,
        Cmd::Fields { .. } | Cmd::Table(_) => {
            let (remove, names, exact) = match c { Cmd::Fields { remove, names } => (remove, names, false), Cmd::Table(names) => (&false, names, true), _ => unreachable!() };
            let hit = |c: &str| names.iter().any(|p| { let mut g = vec![]; for (i, x) in p.split('*').enumerate() { if i > 0 { g.push(G::Any) } if !x.is_empty() { g.push(G::Lit(x.into())) } } Glob::new(g).matches(c.as_bytes()) });
            let mut at: Vec<usize> = (0..table.names.len()).filter(|&i| if *remove { !hit(&table.names[i]) } else { hit(&table.names[i]) || !exact && table.names[i] == "_time" }).collect();
            if !remove {
                for n in names.iter().filter(|n| !n.contains('*')) { table.find(n)?; }
                at.sort_by_key(|&i| names.iter().position(|n| *n == table.names[i]).map_or((exact || table.names[i] != "_time") as usize * names.len(), |p| p + 1));
            }
            table.pick(&at);
        }
        c => {
            let all;
            let c = if let Cmd::Summary { n, fields: None } = c { all = Cmd::Summary { n: *n, fields: Some(table.names.iter().filter(|f| !f.starts_with('_')).cloned().collect()) }; &all } else { c };
            let mut n = Names::default();
            let a = agg_plan(c, &mut n, o.tz, span).unwrap();
            let g = table.group(&a, &n.v)?;
            *table = finish(c, g, span, o.tz, range)?;
            *raw = false;
        }
    }
    Ok(None)
}

/// `inner`: this is a step of another search.
fn execute(db: &Db, prog: &Program, o: &Options, deadline: Option<Instant>, inner: bool) -> Result<Answer, String> {
    let mut ans = Answer { damaged: db.damaged(), ..Default::default() };
    // --- commands that look at one line at a time run inside the cells
    let (mut names, mut scope) = (Names::default(), Scope::default());
    let time_col = names.of("_time");
    let mut filters = vec![names.compile(&prog.filter)];
    // What the lines must fulfil as they are stored: decides which cells are read.
    let mut stored = vec![prog.filter.clone()];
    let mut split = 0;
    for c in &prog.cmds {
        if !streams(c) { break }
        let seen = |n: &str, s: &Scope| s.sees(n);
        match c {
            Cmd::Where(e) | Cmd::Search(e) => {
                filters.push(names.compile(e));
                let mut same = true;
                used(e, &mut |f| same &= !names.set.iter().any(|x| x.0 == f));
                if same { stored.push(e.clone()) }
            }
            Cmd::Eval { set, .. } => {
                let mut new: Vec<&str> = vec![];
                for (n, e) in set {
                    let e = e.bind(&mut |f| if seen(f, &scope) || new.contains(&f) { names.of(f) } else { names.add("", E::Null) });
                    let id = names.add(n, e);
                    names.assign(n, id);
                    new.push(n);
                }
            }
            Cmd::Rename(l) => for (a, b) in l { let id = names.of(a); names.assign(b, id) },
            _ => {}
        }
        scope.step(c)?;
        split += 1;
    }
    let rest = &prog.cmds[split..];
    let filter = Expr::And(stored);
    let first_agg = rest.iter().position(transforms);
    let pushed = first_agg == Some(0);
    let timed = names.of("_time") != time_col;
    let time = (prog.from.is_some() || prog.to.is_some() || matches!(rest.first(), Some(Cmd::Timechart { .. })) && !timed).then(|| (prog.from.unwrap_or(i64::MIN), prog.to.unwrap_or(i64::MAX)));

    // --- fields that rows have to carry to the commands behind
    let (mut carry, mut later): (Vec<String>, Vec<String>) = (vec![], vec![]);
    let mut shown = vec![];
    let mut need = |f: &str, s: &Scope, later: &[String]| if s.sees(f) && !later.iter().any(|x| x == f) && !carry.iter().any(|x| x == f) { carry.push(f.into()) };
    for c in &rest[..first_agg.map_or(rest.len(), |i| i + 1)] {
        reads(c).iter().for_each(|f| need(f, &scope, &later));
        scope.step(c)?;
        match c { Cmd::Eval { set, .. } => later.extend(set.iter().map(|x| x.0.clone())), Cmd::Rename(l) => later.extend(l.iter().map(|x| x.1.clone())), Cmd::Streamstats { aggs, .. } => later.extend(aggs.iter().map(|a| a.name.clone())), _ => {} }
    }
    if first_agg.is_none() {
        shown = scope.shown();
        shown.iter().filter(|f| *f != "_raw" && *f != "_pos").for_each(|f| need(f, &scope, &later));
    }
    if pushed { carry.clear() }
    let carried: Vec<usize> = carry.iter().map(|f| names.of(f)).collect();
    let time_field = o.defs.time.as_ref().map_or(0, |t| names.source(t));

    // --- units
    let own: Vec<Option<Arc<Core>>> = db.parts.iter().map(|p| p.as_ref().ok().map(|s| s.core())).collect();
    let mut job = Job { parts: own, tails: vec![], units: vec![], stop: AtomicBool::new(false), why: Mutex::new(None), held: AtomicUsize::new(0), bytes: AtomicU64::new(0), read: AtomicUsize::new(0), untimed: AtomicU64::new(0), deadline, progress: None, o };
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
    for &(at, ref t) in db.unsealed()? {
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
    if let Some(i) = prog.cmds.iter().position(|c| matches!(c, Cmd::Timechart { .. })) {
        let Cmd::Timechart { span: s, .. } = &prog.cmds[i] else { unreachable!() };
        span = *s;
        if span.is_none() {
            let known = !timed && job.units.iter().all(|u| u.times.is_some());
            let (mut a, mut b) = if timed { (None, None) } else { (prog.from, prog.to) };
            if a.is_none() || b.is_none() {
                let (x, y) = if known { (job.units.iter().filter_map(|u| u.times).map(|t| t.0).min(), job.units.iter().filter_map(|u| u.times).map(|t| t.1).max()) } else {
                    let agg = |f, name: &str| Agg { f, field: Some("_time".into()), name: name.into() };
                    let r = execute(db, &Program { filter: prog.filter.clone(), from: prog.from, to: prog.to, cmds: prog.cmds[..i].iter().cloned().chain([Cmd::Stats { aggs: vec![agg(Func::Min, "a"), agg(Func::Max, "b")], by: vec![] }]).collect() }, o, deadline, true)?;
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
    let (mut sort, mut limit, mut done, mut dedup) = (vec![], usize::MAX, 0, None);
    let place = |f: &String| carry.iter().position(|c| c == f).unwrap();
    let range = if timed { (None, None) } else { (prog.from, prog.to) };
    if !pushed {
        if let Some(Cmd::Sort { n, keys }) = rest.first() { sort = keys.iter().map(|(f, d)| (place(f), *d)).collect(); limit = *n; done = 1 }
        // Which rows go is only known at the end, so nothing behind can end the scan early.
        if let Some(Cmd::Dedup { n, fields, empty }) = rest.first() { dedup = Some(Dedup { n: *n, at: fields.iter().map(place).collect(), empty: *empty }); done = 1 } else {
        while let Some(Cmd::Head(n)) = rest.get(done) { limit = limit.min(*n); done += 1 }
        // One row more than may be shown tells whether there are more.
        if rest[done..].iter().all(|c| matches!(c, Cmd::Rows(_))) { limit = limit.min(o.max_rows.saturating_add(1)) }
        }
    }
    let plan = Plan { names: names.v, calc: names.calc, defs: o.defs.clone(), time_field, time_col, filter: filters, time, agg, sort, limit, dedup };
    let all: Vec<usize> = (0..job.units.len()).collect();
    if matches!(rest.first(), Some(Cmd::Names)) {
        let (r, bad) = job.run(&all, usize::MAX, || (FxHashSet::<Vec<u8>>::default(), BTreeSet::<String>::new()), |w, (seen, out), u| {
            let job = w.job;
            w.frames(&plan, u, &mut |f| {
                let skel = match &f.src { Src::Group(g) => f.view().skel(*g), Src::Text(l) => &l.skel };
                if !seen.contains(skel) && job.select(&plan, &job.units[u], f).is_some() { seen.insert(skel.to_vec()); out.extend(plan.defs.resolve(skel).into_iter().map(|x| x.0)) }
            });
            0
        });
        job.check();
        if let Some(Err(e)) = job.why.lock().unwrap().take() { return Err(e) }
        ans.damaged.extend(bad.into_iter().map(|b| b.1));
        ans.rows = r.into_iter().flat_map(|x| x.1).map(|n| vec![V::Str(n.into_bytes())]).collect();
        return Ok(ans);
    }
    if let (Some(f), false) = (&o.progress, inner) { job.progress = Some((f.clone(), AtomicUsize::new(0))) }
    let cx = Cx { o, deadline, span, range };
    let mut table;
    if let Some(a) = &plan.agg {
        // Only with `by` can the groups be divided.
        let spills = matches!(&rest[0], Cmd::Stats { by, .. } if !by.is_empty());
        // Merging the divisions of files is no slower than one large table: do not wait until memory is used up.
        let (most, share) = (o.max_held / o.threads.max(1), o.max_held / 5 / o.threads.max(1));
        let temp = Space::new(o);
        let (r, bad) = job.run(&all, usize::MAX, || (Groups::default(), 0, None::<Spill>), |w, (out, held, file), u| {
            let mut acc = Accs::default();
            let unit = &w.job.units[u];
            let job = w.job;
            job.read.fetch_add(1, Relaxed);
            w.frames(&plan, u, &mut |f| {
                let Some(mut s) = job.select(&plan, unit, f) else { return };
                let own = a.span.is_some() && a.time != plan.time_col;
                if own {
                    // Lines that a command has left without a time have no interval.
                    let c = f.col(a.time);
                    let m = match (&c.d, &c.null) { (D::Ms(_), None) => M::All(1), (D::Ms(_), Some(n)) => M::Rows(n.iter().map(|&n| !n as u8).collect()), _ => M::All(0) };
                    match narrow(s, f.n, m) { Some(x) => s = x, None => return }
                }
                f.aggregate(a, u, &s, unit.times.filter(|_| !own), &mut acc)
            });
            // Nothing of a damaged cell has been counted up to here.
            acc.shared.into_iter().map(|x| x.1).chain(acc.own).for_each(|c| {
                let new = c.flush(&a.aggs, a.keep_null, out);
                if !spills { job.held.fetch_add(new, Relaxed); return }
                *held += new;
                if *held > share {
                    if file.is_none() { match Spill::new(&temp) { Ok(f) => *file = Some(f), Err(e) => { if *held > most { job.abort(Err(e)) } return } } }
                    *held = 0;
                    if let Err(e) = file.as_mut().unwrap().put(std::mem::take(out)) { job.abort(Err(e)) }
                }
            });
            0
        });
        ans.damaged.extend(bad.into_iter().map(|b| b.1));
        job.check();
        if r.iter().any(|x| x.2.is_some()) {
            if let Some(Err(e)) = &*job.why.lock().unwrap() { return Err(e.clone()) }
            let mut files = vec![];
            for (g, _, f) in r { let mut f = match f { Some(f) => f, None => Spill::new(&temp)? }; f.put(g)?; files.push(f) }
            (table, done) = spill::merge(&files, a, rest, &cx, &job)?;
        } else {
            // The smaller tables are merged into the largest.
            let mut r: Vec<Groups> = r.into_iter().map(|x| x.0).collect();
            r.sort_by_key(|g| std::cmp::Reverse(g.len()));
            let mut r = r.into_iter();
            let mut g: Groups = r.next().unwrap_or_default();
            r.for_each(|o| add(&mut g, o));
            table = finish(&rest[0], g, span, o.tz, range)?;
            done = 1;
        }
    } else {
        let enough = if plan.sort.is_empty() && plan.dedup.is_none() { plan.limit } else { usize::MAX };
        // Sorted by time with a limit: read the cells with the best times first, and skip those that cannot have better ones.
        let by_time = match plan.sort.first() { Some(&(i, desc)) if plan.limit < usize::MAX && !timed && builtin && carry[i] == "_time" => Some((i, desc)), _ => None };
        // As if later were always better.
        let turn = |desc: bool, t: i64| if desc { t } else { t.saturating_neg() };
        let best = |u: usize, desc: bool| job.units[u].times.map_or(i64::MAX, |(a, b)| if a > b { i64::MIN } else { turn(desc, if desc { b } else { a }) });
        let mut all = all;
        if let Some((_, desc)) = by_time { all.sort_by_key(|&u| std::cmp::Reverse(best(u, desc))) }
        // The best times so far, the worst of them on top.
        let top: Mutex<BinaryHeap<std::cmp::Reverse<i64>>> = Mutex::new(BinaryHeap::new());
        let (r, bad) = job.run(&all, enough, || (Vec::<Row>::new(), 0), |w, (out, last), u| {
            let job = w.job;
            // Equal times may still be decided by another field or by the order of arrival.
            if let Some((_, desc)) = by_time { let t = top.lock().unwrap(); if t.len() >= plan.limit && t.peek().is_none_or(|x| best(u, desc) < x.0) { return 0 } }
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
                if let Some(d) = &plan.dedup {
                    // Most rows repeat a combination that this frame has shown already.
                    let (mut seen, mut k): (FxHashMap<Vec<u8>, usize>, _) = (Default::default(), vec![]);
                    idx.retain(|&r| {
                        k.clear();
                        for &i in &d.at { match &get[i] { Get::Coded(_, c) => k.extend(c[r as usize].to_le_bytes()), g => g.v(r as usize).key(&mut k) } }
                        match seen.get_mut(&k) { Some(n) => { *n += 1; *n <= d.n || d.empty && d.at.iter().any(|&i| get[i].v(r as usize).is_null()) } None => { seen.insert(k.clone(), 1); true } }
                    });
                }
                rows.extend(idx.iter().map(|&r| Row { v: get.iter().map(|g| g.v(r as usize)).collect(), at: Some(At { unit: u as u32, group, row: match &f.src { Src::Text(l) => l.nos[r as usize], _ => r }, line: f.line(r as usize) }) }));
            });
            order(&mut rows, &plan);
            if let Some((i, desc)) = by_time {
                let mut t = top.lock().unwrap();
                for r in &rows { if let V::Time(x) = r.v[i] { t.push(std::cmp::Reverse(turn(desc, x))); if t.len() > plan.limit { t.pop(); } } }
            }
            let n = rows.len();
            let before = out.len();
            out.append(&mut rows);
            if plan.dedup.is_some() && out.len() > *last * 2 + 4096 { order(out, &plan); *last = out.len() }
            if !plan.sort.is_empty() && plan.limit < usize::MAX && out.len() > plan.limit.saturating_mul(2) + 4096 { order(out, &plan) }
            if out.len() >= before { job.held.fetch_add(out.len() - before, Relaxed); } else { job.held.fetch_sub(before - out.len(), Relaxed); }
            n
        });
        ans.damaged.extend(bad.into_iter().map(|b| b.1));
        job.check();
        let mut rows: Vec<Row> = r.into_iter().flat_map(|x| x.0).collect();
        order(&mut rows, &plan);
        table = Table { names: carry, rows, open: false };
    }
    match job.why.lock().unwrap().take() { Some(Err(e)) => return Err(e), Some(Ok(w)) => ans.stopped = Some(w), None => {} }

    // --- the remaining commands work on the table
    let mut raw = !pushed;
    for c in &rest[done..] { if let Some(w) = step(&mut table, c, &mut raw, &cx)? { ans.stopped = Some(w) } }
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
    if let Some(d) = &p.dedup { dedup(rows, d) }
    if !p.sort.is_empty() { sort_rows(rows, &p.sort) }
    rows.truncate(p.limit);
}
/// Add positions and complete lines to the rows that are shown, reading each cell once.
fn present(job: &Job, t: &mut Table, shown: Vec<String>) -> Vec<String> {
    let (pos, raw) = (shown.iter().any(|x| x == "_pos"), shown.iter().any(|x| x == "_raw"));
    let mut by: BTreeMap<usize, Vec<(usize, At)>> = BTreeMap::new();
    if pos || raw { for (i, r) in t.rows.iter().enumerate() { if let Some(a) = r.at { by.entry(a.unit as usize).or_default().push((i, a)) } } }
    let units: Vec<usize> = by.keys().copied().collect();
    // The rows were found already: finish them even if the time is up.
    let quiet = Job { parts: job.parts.clone(), tails: job.tails.clone(), units: vec![], stop: AtomicBool::new(false), why: Mutex::new(None), held: AtomicUsize::new(0), bytes: AtomicU64::new(0), read: AtomicUsize::new(0), untimed: AtomicU64::new(0), deadline: None, progress: None, o: job.o };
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
        r.v = shown.iter().zip(&at).map(|(n, a)| match &n[..] { "_pos" if r.at.is_some() => p.clone(), "_raw" if r.at.is_some() => l.clone(), _ => a.map_or(V::Null, |a| old[a].clone()) }).collect();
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
    /// "time", "number", "list" or "string", by the values in the column.
    fn kind(&self, c: usize) -> &'static str {
        if matches!(&self.columns[c][..], "_time") { return "time" }
        let mut v = self.rows.iter().map(|r| &r[c]).filter(|v| !v.is_null()).peekable();
        if v.peek().is_some() && v.clone().all(|v| matches!(v, V::List(_))) { return "list" }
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
                match v { V::Null => o.push_str("null"), V::Num(n) => o.push_str(&n.to_string()), V::List(l) => { o.push('['); for (k, x) in l.iter().enumerate() { if k > 0 { o.push(',') } json_str(&mut o, x) } o.push(']') } v => json_str(&mut o, &v.text()) }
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
