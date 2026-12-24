//! The search language: a subset of SPL with the same names and meaning. See `docs/search.md`.
use crate::{codec::parse_int, eval::{self, Net, Span, E, F}, fields::{parse_when, zone_offset}, lexer::{closes, is_edge, opens}, search::V, store::Query};
use std::cmp::Ordering;

// ---------------------------------------------------------------- values

/// A number, exact as long as it has at most nine decimals.
#[derive(Clone, Copy, Debug)]
pub enum Num { I(i64), /** billionths */ D(i128), F(f64) }
pub const NANO: i128 = 1_000_000_000;
impl Num {
    pub fn parse(v: &[u8]) -> Option<Num> {
        if let Some(n) = parse_int(v) { return Some(Num::I(n as i64)) }
        let (neg, u) = match v.first()? { b'-' => (true, &v[1..]), _ => (false, v) };
        if !u.first()?.is_ascii_digit() || !u.iter().all(|c| matches!(c, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')) { return None }
        let s = std::str::from_utf8(u).ok()?;
        let (i, f) = s.split_once('.').unwrap_or((s, ""));
        let digits = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
        if digits(i) && digits(f) && i.len() <= 18 && f.len() <= 9 && !s.ends_with('.') {
            let whole: i64 = i.parse().ok()?;
            let nano = if f.is_empty() { 0 } else { f.parse::<i128>().ok()? * 10i128.pow(9 - f.len() as u32) };
            let n = whole as i128 * NANO + nano;
            return Some(Num::exact(if neg { -n } else { n }));
        }
        // 1e3 is the same number as 1000.
        if let Some((m, e)) = s.split_once(['e', 'E']) {
            let (i, f) = m.split_once('.').unwrap_or((m, ""));
            if let (true, Ok(e)) = (digits(i) && digits(f) && !i.is_empty() && i.len() + f.len() <= 18 && !m.ends_with('.'), e.parse::<i32>()) {
                let shift = e.saturating_add(9 - f.len() as i32);
                if (0..=18).contains(&shift) { let n = format!("{i}{f}").parse::<i128>().ok()? * 10i128.pow(shift as u32); return Some(Num::exact(if neg { -n } else { n })) }
            }
        }
        let x: f64 = s.parse().ok()?;
        x.is_finite().then_some(Num::F(if neg { -x } else { x }))
    }
    pub fn exact(n: i128) -> Num { if n % NANO == 0 && i64::try_from(n / NANO).is_ok() { Num::I((n / NANO) as i64) } else { Num::D(n) } }
    pub fn nano(self) -> Option<i128> { match self { Num::I(i) => Some(i as i128 * NANO), Num::D(d) => Some(d), Num::F(_) => None } }
    pub fn f64(self) -> f64 { match self { Num::I(i) => i as f64, Num::D(d) => d as f64 / 1e9, Num::F(f) => f } }
    pub fn cmp(self, o: Num) -> Ordering {
        if let (Num::I(a), Num::I(b)) = (self, o) { return a.cmp(&b) }
        self.f64().partial_cmp(&o.f64()).unwrap_or(Ordering::Equal).then_with(|| {
            // Next to an exact number, a float counts as the nearest exact one.
            let n = |x: Num| match x { Num::F(f) if f.fract() == 0.0 => (f as i128).saturating_mul(NANO), Num::F(f) => (f * 1e9).round() as i128, x => x.nano().unwrap() };
            if let (Num::F(_), Num::F(_)) = (self, o) { Ordering::Equal } else { n(self).cmp(&n(o)) }
        })
    }
}
impl std::fmt::Display for Num {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Num::I(i) => write!(f, "{i}"),
            Num::D(d) => {
                let (a, s) = (d.unsigned_abs(), if *d < 0 { "-" } else { "" });
                write!(f, "{s}{}", a / NANO as u128)?;
                let r = format!("{:09}", a % NANO as u128);
                let r = r.trim_end_matches('0');
                if r.is_empty() { Ok(()) } else { write!(f, ".{r}") }
            }
            Num::F(x) => write!(f, "{x}"),
        }
    }
}

// ---------------------------------------------------------------- program

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Op { Eq, Ne, Lt, Le, Gt, Ge }
impl Op {
    pub fn holds(self, o: Ordering) -> bool {
        match self { Op::Eq => o.is_eq(), Op::Ne => o.is_ne(), Op::Lt => o.is_lt(), Op::Le => o.is_le(), Op::Gt => o.is_gt(), Op::Ge => o.is_ge() }
    }
}
/// A pattern for a whole value: literal text, any text, any one character.
#[derive(Clone, PartialEq, Debug)]
pub enum G { Lit(Vec<u8>), Any, One }
/// With `fold`, the literal texts are in lower case and ASCII letters match in either case.
#[derive(Clone, PartialEq, Debug)]
pub struct Glob { pub g: Vec<G>, pub fold: bool }
impl Glob {
    pub fn new(g: Vec<G>) -> Glob { Glob { g, fold: false } }
    fn folded(mut self) -> Glob { self.fold = true; self.g.iter_mut().for_each(|g| if let G::Lit(l) = g { l.make_ascii_lowercase() }); self }
    /// The text, if the pattern is just `*text*`.
    pub fn contains(&self) -> Option<&[u8]> { if let [G::Any, G::Lit(l), G::Any] = &self.g[..] { Some(l) } else { None } }
    pub fn matches(&self, v: &[u8]) -> bool { if self.fold { self.exact(&v.to_ascii_lowercase()) } else { self.exact(v) } }
    fn exact(&self, v: &[u8]) -> bool {
        if let Some(l) = self.contains() { return memchr::memmem::find(v, l).is_some() }
        let (p, mut i, mut k, mut back) = (&self.g, 0, 0, None);
        loop {
            let ok = match p.get(k) {
                Some(G::Any) => { if k + 1 == p.len() { return true } k += 1; back = Some((k, i)); true }
                Some(G::Lit(l)) if v[i..].starts_with(l) => { i += l.len(); k += 1; true }
                Some(G::One) if i < v.len() => { i += 1; while i < v.len() && v[i] & 0xC0 == 0x80 { i += 1 } k += 1; true }
                None if i == v.len() => return true,
                _ => false,
            };
            if !ok {
                // Let the last `*` take one byte more.
                let Some((bk, bi)) = back else { return false };
                if bi >= v.len() { return false }
                (k, i, back) = (bk, bi + 1, Some((bk, bi + 1)));
            }
        }
    }
}
/// A search word with `*`: it has to start and end between delimiters unless a `*` stands there.
#[derive(Clone, PartialEq, Debug)]
pub struct Word { parts: Vec<Vec<u8>>, open: bool, end: bool, fold: bool }
impl Word {
    /// This text between delimiters, in upper or lower case.
    pub fn folded(t: &[u8]) -> Word { Word { parts: vec![t.to_ascii_lowercase()], open: false, end: false, fold: true } }
    pub fn matches(&self, v: &[u8]) -> bool { if self.fold { self.exact(&v.to_ascii_lowercase(), v) } else { self.exact(v, v) } }
    /// `raw`: the same text as in the log, where `\N` is no escape.
    fn exact(&self, v: &[u8], raw: &[u8]) -> bool {
        let (first, last) = (&self.parts[0], self.parts.last().unwrap());
        let left = |i: usize| self.open || is_edge(first[0]) || opens(raw, i);
        let right = |e: usize| self.end || is_edge(last[last.len() - 1]) || closes(raw, e);
        if self.parts.len() == 1 { return memchr::memmem::find_iter(v, first).any(|i| left(i) && right(i + first.len())) || overlaps(v, first, &left, &right) }
        let Some(i) = (0..v.len()).find(|&i| v[i..].starts_with(first) && left(i)) else { return false };
        let mut at = i + first.len();
        for p in &self.parts[1..self.parts.len() - 1] { match memchr::memmem::find(&v[at..], p) { Some(x) => at += x + p.len(), None => return false } }
        (at..v.len()).any(|i| v[i..].starts_with(last) && right(i + last.len()))
    }
}
/// The words that every match contains.
impl Word {
    pub fn sure(&self) -> Vec<&[u8]> {
        let n = self.parts.len() - 1;
        self.parts.iter().enumerate().flat_map(|(i, p)| sure(p, i == 0 && !self.open, i == n && !self.end)).collect()
    }
}
impl Glob {
    /// The same for a field. Words that JSON may spell with an escape are left out.
    pub fn sure(&self) -> Vec<&[u8]> {
        let n = self.g.len() - 1;
        let plain = |w: &&[u8]| !w.iter().any(|c| !c.is_ascii() || c.is_ascii_control() || b"'+`".contains(c));
        self.g.iter().enumerate().flat_map(|(i, g)| match g { G::Lit(l) => sure(l, i == 0, i == n), _ => vec![] }).filter(plain).collect()
    }
}
/// Words of `t`, without those at its ends if the text may go on there.
fn sure(t: &[u8], left: bool, right: bool) -> Vec<&[u8]> {
    let (mut v, mut s) = (vec![], 0);
    for e in 0..=t.len() {
        if !closes(t, e) { continue }
        if e > s && (s > 0 || left) && (e < t.len() || right) { v.push(&t[s..e]) }
        s = e + 1;
    }
    v
}
/// `find_iter` skips overlapping occurrences, of which only a later one may be delimited.
fn overlaps(v: &[u8], t: &[u8], left: &dyn Fn(usize) -> bool, right: &dyn Fn(usize) -> bool) -> bool {
    let mut from = 0;
    while let Some(i) = memchr::memmem::find(&v[from..], t) { if left(from + i) && right(from + i + t.len()) { return true } from += i + 1 }
    false
}

/// A test of one field. `Search*` treats a missing field as "no", `where` treats it as unknown.
#[derive(Clone, Debug)]
pub enum Test {
    Any,
    Is(Vec<u8>),
    IsNot(Vec<u8>),
    Like(Glob),
    NotLike(Glob),
    /// Compared as numbers if the text is a number, otherwise as text.
    Order(Op, Option<Num>, Vec<u8>),
    /// `where field <op> number` and `where field <op> "text"`.
    Num(Op, Num),
    Text(Op, Vec<u8>),
}
#[derive(Clone, Debug)]
pub enum Expr {
    All,
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    /// `strict`: unknown if the field is missing.
    Test { field: String, test: Test, strict: bool },
    /// Two fields.
    Fields(String, Op, String),
    Null(String),
    Const(bool),
    Text(Vec<u8>),
    /// The same without regard to case: the most selective piece of the text, and the whole text if that is more.
    Fold(Word, Option<Word>),
    Word(Word),
    /// Everything that needs a calculation.
    Calc(E),
    /// `from <= _time < to`
    Time(i64, i64),
}
impl Expr {
    /// The same condition without regard to the case of ASCII letters.
    pub fn fold(self) -> Expr {
        let letters = |v: &[u8]| v.iter().any(|c| c.is_ascii_alphabetic());
        match self {
            Expr::And(v) => Expr::And(v.into_iter().map(Expr::fold).collect()),
            Expr::Or(v) => Expr::Or(v.into_iter().map(Expr::fold).collect()),
            Expr::Not(e) => Expr::Not(e.fold().into()),
            Expr::Test { field, test, strict } => {
                let lit = |v| Glob::new(vec![G::Lit(v)]).folded();
                let test = match test { Test::Is(v) if letters(&v) => Test::Like(lit(v)), Test::IsNot(v) if letters(&v) => Test::NotLike(lit(v)), Test::Like(g) => Test::Like(g.folded()), Test::NotLike(g) => Test::NotLike(g.folded()), t => t };
                Expr::Test { field, test, strict }
            }
            Expr::Text(t) if letters(&t) => { let q = Query::new(&t); let b = q.best(); Expr::Fold(Word::folded(b), (b.len() < t.len()).then(|| Word::folded(&t))) }
            Expr::Word(mut w) => { w.fold = true; w.parts.iter_mut().for_each(|p| p.make_ascii_lowercase()); Expr::Word(w) }
            e => e,
        }
    }
}
/// `Values` and `List` hold the largest number of values shown, 0 for all; `Perc` holds thousandths of a percent.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Func { Count, Sum, Avg, Min, Max, Dc, Values(u32), List(u32), First, Last, Earliest, Latest, Perc(u32), Range, Mode, /** everything about a field, with this many values */ Summary(u32), /** of a sample or of everything, and its root */ Var { all: bool, root: bool } }
impl Func {
    fn parse(f: &str) -> Option<Func> {
        Some(match f {
            "count" | "c" => Func::Count, "sum" => Func::Sum, "avg" | "mean" => Func::Avg, "min" => Func::Min, "max" => Func::Max, "dc" | "distinct_count" | "estdc" => Func::Dc,
            "values" => Func::Values(0), "list" => Func::List(100), "first" => Func::First, "last" => Func::Last, "earliest" => Func::Earliest, "latest" => Func::Latest,
            "median" => Func::Perc(50_000), "range" => Func::Range, "mode" => Func::Mode,
            "var" => Func::Var { all: false, root: false }, "varp" => Func::Var { all: true, root: false }, "stdev" => Func::Var { all: false, root: true }, "stdevp" => Func::Var { all: true, root: true },
            f => {
                let p: f64 = f.strip_prefix("perc").or(f.strip_prefix("exactperc")).or(f.strip_prefix('p')).filter(|p| p.starts_with(|c: char| c.is_ascii_digit()))?.parse().ok()?;
                if p > 100.0 { return None }
                Func::Perc((p * 1000.0).round() as u32)
            }
        })
    }
    pub fn timed(self) -> bool { matches!(self, Func::Earliest | Func::Latest) }
}
#[derive(Clone, Debug)]
pub struct Agg { pub f: Func, pub field: Option<String>, pub name: String }
/// Rows that `streamstats` looks back on. `each`: a window of its own for every group.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Window { All, Rows { n: usize, each: bool }, /** ms */ Time(i64) }
#[derive(Clone, Debug)]
pub enum Cmd {
    Where(Expr),
    /// Like the search in front.
    Search(Expr),
    /// `lenient`: a column that does not exist counts as missing. Names that start with a zero byte are not shown.
    Eval { set: Vec<(String, E)>, lenient: bool },
    Rename(Vec<(String, String)>),
    /// Exactly these columns.
    Table(Vec<String>),
    /// `fillnull` for all columns.
    Fill(V),
    /// Fields by the row of a table: columns to search and the fields with the values; columns to add and their names.
    /// `new`: only where the field has no value yet.
    Lookup { table: String, keys: Vec<(String, String)>, out: Option<Vec<(String, String)>>, new: bool },
    /// `join`: columns of the first row of another search that has the same values. `left`: keep rows without a match.
    Join { keys: Vec<String>, left: bool, sub: Box<Program> },
    Append(Box<Program>),
    /// The answer of the search behind `append`.
    Rows(std::sync::Arc<(Vec<String>, Vec<Vec<V>>)>),
    /// `eventstats`. `pre`: `eval(..)` in the arguments.
    Eventstats { pre: Vec<(String, E)>, aggs: Vec<Agg>, by: Vec<String> },
    Streamstats { pre: Vec<(String, E)>, aggs: Vec<Agg>, by: Vec<String>, window: Window, current: bool },
    /// One row about every field; None: all fields there are.
    Summary { n: u32, fields: Option<Vec<String>> },
    /// The names of all fields in the selected lines. Not part of the language.
    Names,
    /// Keep the first `n` rows of every combination of values; `empty`: also those without a value.
    Dedup { n: usize, fields: Vec<String>, empty: bool },
    Fields { remove: bool, names: Vec<String> },
    Stats { aggs: Vec<Agg>, by: Vec<String> },
    Timechart { span: Option<i64>, limit: usize, agg: Vec<Agg>, by: Option<String> },
    Top { n: usize, fields: Vec<String>, by: Vec<String>, rare: bool },
    /// Field, descending.
    Sort { n: usize, keys: Vec<(String, bool)> },
    Head(usize),
}
#[derive(Clone, Debug)]
pub struct Program { pub filter: Expr, pub from: Option<i64>, pub to: Option<i64>, pub cmds: Vec<Cmd> }

// ---------------------------------------------------------------- time

const DAY: i64 = 86_400_000;
fn unit(u: &str) -> Option<i64> {
    Some(match u { "s" | "sec" | "secs" | "second" | "seconds" => 1000, "m" | "min" | "mins" | "minute" | "minutes" => 60_000, "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000, "d" | "day" | "days" => DAY, "w" | "week" | "weeks" => 7 * DAY, _ => return None })
}
/// Where intervals of this length start: midnight in the given time zone, Sunday for whole weeks.
pub fn origin(span: i64, tz: i64) -> i64 { if span % (7 * DAY) == 0 { -4 * DAY - tz } else { -tz } }
/// `-7d`, `-1d@d`, `@h`, `now`, a Unix time, or an ISO date and time (in the given zone unless it has its own).
pub fn moment(s: &str, now: i64, tz: i64) -> Result<i64, String> {
    let bad = || format!("`{s}` is not a time: use for example -24h, -7d@d, now, 2026-01-31 or 2026-01-31T09:00:00");
    if s == "now" || s == "now()" { return Ok(now) }
    if s.starts_with(['-', '+', '@']) {
        let (rel, snap) = s.split_once('@').unwrap_or((s, ""));
        let mut t = now;
        if !rel.is_empty() {
            let d = rel[1..].find(|c: char| !c.is_ascii_digit()).map(|i| i + 1).ok_or_else(bad)?;
            let n: i64 = if d == 1 { 1 } else { rel[1..d].parse().map_err(|_| bad())? };
            let u = unit(&rel[d..]).ok_or_else(bad)?;
            t = n.checked_mul(u).and_then(|x| if rel.starts_with('-') { t.checked_sub(x) } else { t.checked_add(x) }).ok_or_else(bad)?;
        }
        if s.contains('@') { let u = unit(snap).ok_or_else(bad)?; t -= (t - origin(u, tz)).rem_euclid(u) }
        return Ok(t);
    }
    if s.bytes().all(|c| c.is_ascii_digit()) && s.len() < 10 && !s.is_empty() { return Ok(s.parse::<i64>().unwrap() * 1000) }
    let t = parse_when(s.as_bytes()).ok_or_else(bad)?;
    let zoned = !s.contains('-') || s.ends_with(['Z', 'z']) || s.len() > 10 && s[10..].find(['+', '-']).is_some_and(|i| zone_offset(&s[10 + i..]).is_some());
    Ok(if zoned { t } else { t - tz })
}

// ---------------------------------------------------------------- parser

type R<T> = Result<T, String>;
/// A token. Words and strings keep escaped `*` apart from wildcards: a wildcard is `None` in the pieces.
#[derive(Clone, Debug, PartialEq)]
enum K { Word(String), Str(String), Quoted(String), Op(Op), Open, Close, Comma, Sign(char) }

/// Split at `|` outside quotes, and outside the brackets of a search inside `join` or `append`.
fn stages(s: &str) -> R<Vec<&str>> {
    let (mut v, mut from, mut q, mut esc, mut depth) = (vec![], 0, None, false, 0usize);
    let nests = |s: &str| ["join", "append"].iter().any(|c| s.trim_start().get(..c.len()).is_some_and(|w| w.eq_ignore_ascii_case(c)) && !s.trim_start()[c.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'));
    for (i, c) in s.char_indices() {
        if esc { esc = false; continue }
        match (q, c) {
            (_, '\\') => esc = true,
            (Some(x), c) if x == c => q = None,
            (None, '"') => q = Some(c),
            (None, '[') if depth > 0 || !v.is_empty() && nests(&s[from..i]) => depth += 1,
            (None, ']') if depth > 0 => depth -= 1,
            (None, '|') if depth == 0 => { v.push(&s[from..i]); from = i + 1 }
            _ => {}
        }
    }
    if q.is_some() { return Err("a quote is not closed".into()) }
    if depth > 0 { return Err("a bracket `[` is not closed".into()) }
    v.push(&s[from..]);
    Ok(v)
}
pub(crate) fn quoted(s: &str, i: &mut usize, q: char) -> R<String> {
    // Escapes stay in: what they mean depends on where the text is used.
    let a = *i + 1;
    let mut esc = false;
    for (k, c) in s[a..].char_indices() {
        if esc { esc = false } else if c == '\\' { esc = true } else if c == q { *i = a + k + 1; return Ok(s[a..a + k].into()) }
    }
    Err("a quote is not closed".into())
}
pub(crate) fn plain_text(s: &str) -> String { String::from_utf8_lossy(&plain(s, false).0).into_owned() }
/// Resolve `\"`, `\\`, `\|`; with `wild`, split at unescaped `*`. Any other backslash stands for itself.
fn plain(s: &str, wild: bool) -> (Vec<u8>, Option<Glob>) {
    let (mut g, mut cur, mut it) = (vec![], vec![], s.chars().peekable());
    while let Some(c) = it.next() {
        if c == '\\' && it.peek().is_some_and(|n| matches!(n, '"' | '\\' | '|') || wild && *n == '*') { cur.extend_from_slice(it.next().unwrap().encode_utf8(&mut [0; 4]).as_bytes()) }
        else if c == '*' && wild { if !cur.is_empty() { g.push(G::Lit(std::mem::take(&mut cur))) } if g.last() != Some(&G::Any) { g.push(G::Any) } }
        else { cur.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()) }
    }
    if g.is_empty() { return (cur, None) }
    if !cur.is_empty() { g.push(G::Lit(cur)) }
    (vec![], Some(Glob::new(g)))
}

struct P<'a> { t: Vec<K>, i: usize, now: i64, tz: i64, from: Option<i64>, to: Option<i64>, name: &'a str }
impl P<'_> {
    fn peek(&self) -> Option<&K> { self.t.get(self.i) }
    fn next(&mut self) -> Option<K> { self.i += 1; self.t.get(self.i - 1).cloned() }
    fn eat(&mut self, k: &K) -> bool { let y = self.peek() == Some(k); self.i += y as usize; y }
    fn word(&self, w: &str) -> bool { matches!(self.peek(), Some(K::Word(x)) if x == w) }
    fn iword(&mut self, w: &str) -> bool { let y = matches!(self.peek(), Some(K::Word(x)) if x.eq_ignore_ascii_case(w)); self.i += y as usize; y }
    fn err<T>(&self, want: &str) -> R<T> {
        let got = match self.peek() { None => "the end".into(), Some(K::Word(w) | K::Str(w) | K::Quoted(w)) => format!("`{w}`"), Some(k) => match k { K::Open => "`(`".into(), K::Close => "`)`".into(), K::Comma => "`,`".into(), K::Sign(c) => format!("`{c}`"), k => format!("{k:?}") } };
        Err(format!("{}: expected {want}, found {got}", self.name))
    }
    fn field(&mut self) -> R<String> {
        match self.peek().cloned() {
            Some(K::Word(w)) => { self.i += 1; Ok(w) }
            Some(K::Str(w) | K::Quoted(w)) => { self.i += 1; Ok(String::from_utf8_lossy(&plain(&w, false).0).into_owned()) }
            _ => self.err("a field name"),
        }
    }
    /// Field names separated by blanks or commas, up to the end.
    fn list(&mut self) -> R<Vec<String>> {
        let mut v = vec![self.field()?];
        loop { let c = self.eat(&K::Comma); if self.peek().is_none() && !c { return Ok(v) } v.push(self.field()?) }
    }
    fn number(&mut self) -> R<usize> {
        match self.peek() { Some(K::Word(w)) if w.parse::<usize>().is_ok() => { let n = w.parse().unwrap(); self.i += 1; Ok(n) } _ => self.err("a number") }
    }
    /// `key=value` at this place?
    fn option(&mut self, key: &str) -> R<Option<String>> {
        if !(self.word(key) && self.t.get(self.i + 1) == Some(&K::Op(Op::Eq))) { return Ok(None) }
        self.i += 2;
        match self.next() { Some(K::Word(w) | K::Str(w)) => Ok(Some(w)), _ => { self.i -= 1; self.err("a value") } }
    }
    fn end(&self) -> R<()> { if self.peek().is_some() { self.err("the end of the command") } else { Ok(()) } }

    // --- search: OR binds more tightly than AND, as in SPL
    fn search(&mut self, depth: usize) -> R<Expr> {
        if depth > 100 { return Err("the expression is nested too deeply".into()) }
        let mut all = vec![];
        loop {
            let mut any = vec![self.search_not(depth)?];
            while self.word("OR") { self.i += 1; any.push(self.search_not(depth)?) }
            all.push(if any.len() == 1 { any.pop().unwrap() } else { Expr::Or(any) });
            if self.word("AND") { self.i += 1; continue }
            if self.peek().is_none() || self.peek() == Some(&K::Close) { break }
        }
        Ok(if all.len() == 1 { all.pop().unwrap() } else { Expr::And(all) })
    }
    fn search_not(&mut self, depth: usize) -> R<Expr> {
        let mut not = false;
        while self.word("NOT") { self.i += 1; not = !not }
        let e = self.search_leaf(depth, not)?;
        Ok(if not { Expr::Not(e.into()) } else { e })
    }
    fn search_leaf(&mut self, depth: usize, not: bool) -> R<Expr> {
        if self.eat(&K::Open) {
            let e = self.search(depth + 1)?;
            return if self.eat(&K::Close) { Ok(e) } else { self.err("`)`") };
        }
        let (is_word, w) = match self.peek().cloned() {
            Some(K::Word(w)) if !matches!(&w[..], "AND" | "OR") => (true, w),
            Some(K::Str(w)) => (false, w),
            _ => return self.err("a condition"),
        };
        self.i += 1;
        if let Some(K::Op(op)) = self.peek().cloned() {
            self.i += 1;
            let v = match self.next() { Some(K::Word(v) | K::Str(v)) => v, _ => { self.i -= 1; return self.err("a value") } };
            let field = String::from_utf8_lossy(&plain(&w, false).0).into_owned();
            if is_word && matches!(&w[..], "earliest" | "latest") && op == Op::Eq {
                if depth > 0 || not || self.word("OR") || self.i > 3 && self.t[self.i - 4] == K::Word("OR".into()) { return Err(format!("{w} applies to the whole search: it cannot stand inside parentheses, NOT or OR")) }
                let t = moment(&v, self.now, self.tz)?;
                if w == "earliest" { self.from = Some(self.from.map_or(t, |x| x.max(t))) } else { self.to = Some(self.to.map_or(t, |x| x.min(t))) }
                return Ok(Expr::All);
            }
            return self.compare(field, op, &v);
        }
        if is_word && self.word("IN") && self.t.get(self.i + 1) == Some(&K::Open) {
            self.i += 2;
            let mut v = vec![];
            loop {
                match self.next() { Some(K::Word(x) | K::Str(x)) => v.push(self.compare(w.clone(), Op::Eq, &x)?), _ => { self.i -= 1; return self.err("a value") } }
                if self.eat(&K::Close) { return Ok(Expr::Or(v)) }
                if !self.eat(&K::Comma) { return self.err("`,` or `)`") }
            }
        }
        match plain(&w, true) {
            (t, None) => if Query::new(&t).is_empty() { Err(format!("`{w}` has nothing to search for")) } else { Ok(Expr::Text(t)) },
            (_, Some(g)) => {
                let parts: Vec<Vec<u8>> = g.g.iter().filter_map(|x| if let G::Lit(l) = x { Some(l.clone()) } else { None }).collect();
                Ok(if parts.is_empty() { Expr::All } else { Expr::Word(Word { parts, open: g.g[0] == G::Any, end: g.g.last() == Some(&G::Any), fold: false }) })
            }
        }
    }
    fn compare(&self, field: String, op: Op, v: &str) -> R<Expr> {
        if field.contains('*') { return Err(format!("`{field}`: field names cannot contain * in a condition")) }
        let test = if field == "_time" {
            Test::Num(op, Num::I(moment(v, self.now, self.tz)?))
        } else {
            match (op, plain(v, true)) {
                (Op::Eq, (_, Some(g))) => if g.g == [G::Any] { Test::Any } else { Test::Like(g) },
                (Op::Ne, (_, Some(g))) => if g.g == [G::Any] { return Ok(Expr::Const(false)) } else { Test::NotLike(g) },
                (Op::Eq | Op::Ne, (t, _)) if t.contains(&b'/') && Net::parse(&t).is_some() => {
                    // A network, or this very text. A line without the field does not match.
                    let f = || E::Field(field.clone(), 0);
                    let e = E::Or(vec![E::Net(f().into(), vec![Net::parse(&t).unwrap()]), E::Cmp(Op::Eq, f().into(), E::Lit(V::Str(t)).into())]);
                    return Ok(Expr::Calc(E::And(vec![E::Call(F::IsNotNull, vec![f()], 0), if op == Op::Eq { e } else { E::Not(e.into()) }])));
                }
                (Op::Eq, (t, _)) => Test::Is(t),
                (Op::Ne, (t, _)) => Test::IsNot(t),
                (op, _) => { let t = plain(v, false).0; Test::Order(op, Num::parse(&t), t) }
            }
        };
        Ok(Expr::Test { field, test, strict: false })
    }

    // --- aggregation
    fn aggs(&mut self) -> R<Vec<Agg>> {
        let mut v: Vec<Agg> = vec![];
        loop {
            let Some(K::Word(f)) = self.peek().cloned() else { return if v.is_empty() { self.err("a function such as count or sum(field)") } else { Ok(v) } };
            if !v.is_empty() && f.eq_ignore_ascii_case("by") { return Ok(v) }
            self.i += 1;
            let Some(mut func) = Func::parse(&f.to_ascii_lowercase()) else {
                return Err(format!("{}: unknown function `{f}`; available: count, sum, avg, min, max, dc, values, list, first, last, earliest, latest, median, p95 (any percentile), range, mode, stdev, stdevp, var, varp", self.name));
            };
            let mut field = None;
            if self.eat(&K::Open) { if !self.eat(&K::Close) { field = Some(self.field()?); if let (Func::Values(n) | Func::List(n), true) = (&mut func, self.t.get(self.i) == Some(&K::Comma)) { self.i += 1; *n = self.number()? as u32 } if !self.eat(&K::Close) { return self.err("`)`") } } }
            if field.is_none() && func != Func::Count { return Err(format!("{}: {f} needs a field, as in {f}(bytes)", self.name)) }
            let mut name = field.as_ref().map_or(f.clone(), |x| format!("{f}({x})"));
            if self.iword("as") { name = self.field()? }
            if v.iter().any(|a| a.name == name) { return Err(format!("{}: `{name}` appears twice; name one of them with `as`", self.name)) }
            v.push(Agg { f: func, field, name });
            self.eat(&K::Comma);
        }
    }
}

/// `search`: values may contain almost anything, so a word only ends at a blank, a quote, `)` or `,`.
fn lex(s: &str, search: bool) -> R<Vec<K>> {
    let (b, mut i, mut t) = (s.as_bytes(), 0, vec![]);
    let mut list = false; // inside `IN ( .. )`
    while i < b.len() {
        let value = search && matches!(t.last(), Some(K::Op(_)));
        match b[i] {
            c if c.is_ascii_whitespace() => i += 1,
            b'"' => t.push(K::Str(quoted(s, &mut i, '"')?)),
            b'\'' if !search => t.push(K::Quoted(quoted(s, &mut i, '\'')?)),
            b'(' if !value => { list = search && t.last() == Some(&K::Word("IN".into())); t.push(K::Open); i += 1 }
            b')' => { list = false; t.push(K::Close); i += 1 }
            b',' if !search || list => { t.push(K::Comma); i += 1 }
            c @ (b'=' | b'!' | b'<' | b'>') if !value => {
                let two = b.get(i + 1) == Some(&b'=');
                t.push(K::Op(match (c, two) { (b'=', _) => Op::Eq, (b'!', true) => Op::Ne, (b'<', false) => Op::Lt, (b'<', true) => Op::Le, (b'>', false) => Op::Gt, (b'>', true) => Op::Ge, _ => return Err("a single `!` has no meaning; use != or NOT".into()) }));
                i += 1 + two as usize;
            }
            c @ (b'-' | b'+') if !search => { t.push(K::Sign(c as char)); i += 1 }
            _ => {
                let a = i;
                let mut esc = false;
                while i < b.len() {
                    let c = b[i];
                    if esc { esc = false; i += 1; continue }
                    let stop = c.is_ascii_whitespace() || c == b'"' || c == b')' || match search {
                        true => !value && matches!(c, b'=' | b'<' | b'>') || !value && c == b'!' && b.get(i + 1) == Some(&b'=') || list && c == b',' || !value && c == b'(',
                        false => matches!(c, b'=' | b'<' | b'>' | b'!' | b',' | b'(' | b'\''),
                    };
                    if stop { break }
                    esc = c == b'\\';
                    i += 1;
                }
                if a == i { return Err(format!("unexpected `{}`", s[i..].chars().next().unwrap())) }
                t.push(K::Word(s[a..i].into()));
            }
        }
    }
    Ok(t)
}

/// A condition of `where`, with the tests that are fast on compressed columns taken out of the general form.
fn lower(e: E) -> Expr {
    let test = |field: &str, op: Op, v: &V| -> Option<Expr> {
        let test = match v {
            // `_time` counts seconds, as in SPL; times are kept in milliseconds.
            V::Num(n) if field == "_time" => Test::Num(op, Num::exact(n.nano()? * 1000)),
            V::Time(t) if field == "_time" => Test::Num(op, Num::I(*t)),
            V::Num(n) => Test::Num(op, *n),
            V::Str(s) if field != "_time" => Test::Text(op, s.clone()),
            _ => return None,
        };
        Some(Expr::Test { field: field.into(), test, strict: true })
    };
    match e {
        E::Bool(b) => Expr::Const(b),
        E::And(v) => Expr::And(v.into_iter().map(lower).collect()),
        E::Or(v) => Expr::Or(v.into_iter().map(lower).collect()),
        E::Not(e) => Expr::Not(lower(*e).into()),
        E::Cmp(op, a, b) => {
            let flip = match op { Op::Lt => Op::Gt, Op::Le => Op::Ge, Op::Gt => Op::Lt, Op::Ge => Op::Le, o => o };
            match (&*a, &*b) { (E::Field(a, _), E::Field(b, _)) => Some(Expr::Fields(a.clone(), op, b.clone())), (E::Field(f, _), E::Lit(v)) => test(f, op, v), (E::Lit(v), E::Field(f, _)) => test(f, flip, v), _ => None }.unwrap_or(Expr::Calc(E::Cmp(op, a, b)))
        }
        E::Call(f, a, tz) => match (f, &a[..]) {
            (F::IsNull, [E::Field(n, _)]) => Expr::Null(n.clone()),
            (F::IsNotNull, [E::Field(n, _)]) => Expr::Not(Expr::Null(n.clone()).into()),
            (F::In, [E::Field(n, _), v @ ..]) => v.iter().map(|v| if let E::Lit(v) = v { test(n, Op::Eq, v) } else { None }).collect::<Option<Vec<_>>>().map(Expr::Or).unwrap_or_else(|| Expr::Calc(E::Call(f, a.clone(), tz))),
            _ => Expr::Calc(E::Call(f, a, tz)),
        },
        E::Glob(e, g) => if let E::Field(f, _) = &*e { Expr::Test { field: f.clone(), test: Test::Like(g), strict: true } } else { Expr::Calc(E::Glob(e, g)) },
        e => Expr::Calc(e),
    }
}
/// Take `eval(...)` out of the arguments of functions: the text with a short name in each place, and the expressions.
fn inner_evals(s: &str) -> R<(String, Vec<&str>)> {
    let (b, mut o, mut v, mut from, mut i) = (s.as_bytes(), String::new(), vec![], 0, 0);
    while i < b.len() {
        if matches!(b[i], b'"' | b'\'') { let q = b[i] as char; quoted(s, &mut i, q)?; continue }
        if s.get(i..i + 5).is_some_and(|w| w.eq_ignore_ascii_case("eval(")) && i > 0 && matches!(b[i - 1], b'(' | b' ') {
            let (a, mut depth) = (i, 0);
            i += 4;
            loop {
                match b.get(i) { None => return Err("eval( is not closed".into()), Some(b'(') => depth += 1, Some(b')') => depth -= 1, Some(b'"' | b'\'') => { let q = b[i] as char; quoted(s, &mut i, q)?; continue } _ => {} }
                i += 1;
                if depth == 0 { break }
            }
            o += &s[from..a];
            o += &format!("\0{}\0", v.len());
            v.push(&s[a..i]);
            from = i;
        } else { i += 1 }
    }
    Ok((o + &s[from..], v))
}
/// Names of new columns that would hide what a line consists of.
fn own(a: &[Agg], name: &str) -> R<()> { a.iter().find(|a| a.name.starts_with('_')).map_or(Ok(()), |a| Err(format!("{name}: the name `{}` is not possible", a.name))) }
fn span_of(v: &str, name: &str) -> R<Span> {
    let bad = || format!("{name}: `{v}` is not a span: use for example 5m, 1h or 1d");
    let d = v.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(v.len());
    if d == v.len() { return Num::parse(v.as_bytes()).and_then(|n| n.nano()).filter(|&n| n > 0 && n < 1 << 100).map(Span::Num).ok_or_else(bad) }
    let n: i64 = if d == 0 { 1 } else { v[..d].parse().map_err(|_| bad())? };
    unit(&v[d..]).and_then(|u| u.checked_mul(n)).filter(|&x| x > 0).map(|x| Span::Time(x, 0)).ok_or_else(bad)
}

/// `now` in ms; `tz`: offset of the time zone for dates and day boundaries, in ms.
pub fn parse(s: &str, now: i64, tz: i64) -> R<Program> { nested(s, now, tz, 0) }
fn nested(s: &str, now: i64, tz: i64, depth: usize) -> R<Program> {
    if depth > 5 { return Err("searches inside searches are nested too deeply".into()) }
    let st = stages(s)?;
    let first = st[0].trim();
    let first = first.strip_prefix("search").filter(|r| r.is_empty() || r.starts_with(char::is_whitespace)).unwrap_or(first);
    let p = |t: Vec<K>, name| P { t, i: 0, now, tz, from: None, to: None, name };
    let mut q = p(lex(first, true)?, "search");
    let filter = if q.t.is_empty() { Expr::All } else { q.search(0)? };
    q.end()?;
    let mut g = Program { filter, from: q.from, to: q.to, cmds: vec![] };
    for c in &st[1..] {
        let c = c.trim();
        let at = c.find(|x: char| !x.is_ascii_alphanumeric() && x != '_').unwrap_or(c.len());
        let (name, rest) = c.split_at(at);
        let low = name.to_ascii_lowercase();
        // Commands with expressions have a syntax of their own.
        match &low[..] {
            "where" => { g.cmds.push(Cmd::Where(lower(eval::expression(rest, now, tz, "where", true)?))); continue }
            "eval" => { g.cmds.push(Cmd::Eval { set: eval::assignments(rest, now, tz)?, lenient: false }); continue }
            "search" => {
                let mut q = p(lex(rest, true)?, "search");
                let e = q.search(0)?;
                q.end()?;
                if q.from.is_some() || q.to.is_some() { return Err("earliest and latest are only possible in the first search".into()) }
                g.cmds.push(Cmd::Search(e));
                continue;
            }
            "join" | "append" => {
                let (Some(a), true) = (rest.find('['), rest.trim_end().ends_with(']')) else { return Err(format!("{low}: a search in brackets is missing, as in {low} {}[search ...]", if low == "join" { "user " } else { "" })) };
                let sub = Box::new(nested(&rest[a + 1..rest.trim_end().len() - 1], now, tz, depth + 1)?);
                let mut q = p(lex(&rest[..a], false)?, name);
                if low == "append" { q.end()?; g.cmds.push(Cmd::Append(sub)); continue }
                let (mut left, mut keys) = (false, vec![]);
                while q.peek().is_some() {
                    if let Some(t) = q.option("type")? { left = match &t[..] { "inner" => false, "left" | "outer" => true, _ => return Err("join: type is inner, left or outer".into()) } }
                    else if let Some(m) = q.option("max")? { if m != "1" { return Err("join: only max=1 is available: the first row that fits".into()) } }
                    else { keys.push(q.field()?); q.eat(&K::Comma); }
                }
                if keys.is_empty() { return q.err("the fields that must be equal") }
                g.cmds.push(Cmd::Join { keys, left, sub });
                continue;
            }
            _ => {}
        }
        let adds = matches!(&low[..], "eventstats" | "streamstats");
        let (short, inner) = if adds || matches!(&low[..], "stats" | "timechart") { inner_evals(rest)? } else { (rest.into(), vec![]) };
        let mut pre = vec![];
        if !inner.is_empty() {
            let set = inner.iter().map(|t| Ok((t.to_string(), { let e = eval::expression(&t[4..], now, tz, name, false)?; if e.cond() { E::Call(F::If, vec![e, E::Lit(V::Num(Num::I(1))), E::Null], 0) } else { e } }))).collect::<R<Vec<_>>>()?;
            if adds { pre = set } else { g.cmds.push(Cmd::Eval { set, lenient: false }) }
        }
        let named = |mut v: Vec<Agg>| { for a in &mut v { for (i, t) in inner.iter().enumerate() { let k = format!("\0{i}\0"); a.name = a.name.replace(&k, t); if a.field.as_ref() == Some(&k) { a.field = Some(t.to_string()) } } } v };
        let mut q = p(lex(&short, false)?, name);
        let cmd = match &low[..] {
            "" => return Err("a command is missing after `|`".into()),
            "table" => Cmd::Table(q.list()?),
            "rename" => {
                let mut v = vec![];
                while q.peek().is_some() {
                    let a = q.field()?;
                    if !q.iword("as") { return q.err("`as`") }
                    let b = q.field()?;
                    if a.contains('*') || b.contains('*') { return Err("rename: * is not available".into()) }
                    if [&a, &b].iter().any(|n| *n == "_raw" || *n == "_pos") || b == "_time" { return Err("rename: _raw and _pos keep their names, and nothing can become _time; use eval".into()) }
                    v.push((a, b));
                    q.eat(&K::Comma);
                }
                if v.is_empty() { return q.err("a field name") }
                Cmd::Rename(v)
            }
            "fillnull" => {
                let v = q.option("value")?.map_or(V::Num(Num::I(0)), |v| eval::assign("", V::Str(eval::unquote(&v))));
                if q.peek().is_none() { Cmd::Fill(v) } else { Cmd::Eval { set: q.list()?.into_iter().map(|f| { let e = E::Call(F::Coalesce, vec![E::Field(f.clone(), 0), E::Lit(v.clone())], 0); (f, e) }).collect(), lenient: true } }
            }
            "bin" | "bucket" => {
                let (mut span, mut field, mut to) = (None, None, None);
                while q.peek().is_some() {
                    if let Some(v) = q.option("span")? { span = Some(v) } else if field.is_none() { field = Some(q.field()?) } else if q.iword("as") { to = Some(q.field()?) } else { return q.err("span= or `as`") }
                }
                let (Some(span), Some(f)) = (span, field) else { return Err(format!("{low}: write for example {low} _time span=1h or {low} bytes span=1000")) };
                let s = match span_of(&span, &low)? { Span::Time(s, _) => Span::Time(s, origin(s, tz)), _ if f == "_time" => return Err(format!("{low}: _time needs a unit, as in span=5m")), s => s };
                let to = to.unwrap_or(f.clone());
                if [&f, &to].iter().any(|n| *n == "_raw" || *n == "_pos") && to != "_time" && (to == "_raw" || to == "_pos") { return Err(format!("{low}: `{to}` cannot be changed")) }
                Cmd::Eval { set: vec![(to, E::Floor(E::Field(f, 0).into(), s))], lenient: false }
            }
            "rex" => {
                let (mut field, mut sed, mut pat) = ("_raw".to_string(), false, None);
                while q.peek().is_some() {
                    if let Some(v) = q.option("field")? { field = plain_text(&v) }
                    else if let Some(v) = q.option("mode")? { if v != "sed" { return Err("rex: the only mode is sed".into()) } sed = true }
                    else if let Some(v) = q.option("max_match")? { if v != "1" { return Err("rex: only the first match is taken; max_match is not available".into()) } }
                    else if let (Some(K::Str(p)), None) = (q.peek().cloned(), &pat) { q.i += 1; pat = Some(eval::unquote(&p)) } else { return q.err("field=, mode=sed or a regular expression in double quotes") }
                }
                let Some(pat) = pat.map(|p| String::from_utf8_lossy(&p).into_owned()) else { return q.err("a regular expression in double quotes") };
                let of = Box::new(E::Field(field.clone(), 0));
                if sed {
                    if field == "_raw" || field == "_pos" { return Err("rex: mode=sed needs field=, and cannot change _raw or _pos".into()) }
                    Cmd::Eval { set: vec![(field, eval::sed(of, &pat)?)], lenient: false }
                } else {
                    let re = eval::regex(&pat)?;
                    let names: Vec<(usize, String)> = re.capture_names().enumerate().filter_map(|(i, n)| Some((i, n?.to_string()))).collect();
                    if names.is_empty() { return Err("rex: the expression needs a named group, as in \"port=(?<port>\\d+)\"".into()) }
                    if names.iter().any(|n| n.1.starts_with('_')) { return Err("rex: names must not start with _".into()) }
                    let all = "\0rex".to_string();
                    Cmd::Eval { set: std::iter::once((all.clone(), E::Groups(of, re))).chain(names.into_iter().map(|(i, n)| (n.clone(), E::Group(i - 1, E::Field(all.clone(), 0).into(), E::Field(n, 0).into())))).collect(), lenient: true }
                }
            }
            "regex" => {
                let (field, op) = if q.t.len() == 1 { ("_raw".into(), Op::Eq) } else { let f = q.field()?; match q.next() { Some(K::Op(o @ (Op::Eq | Op::Ne))) => (f, o), _ => { q.i -= 1; return q.err("= or !=") } } };
                let Some(K::Str(p)) = q.next() else { q.i -= 1; return q.err("a regular expression in double quotes") };
                let e = E::Regex(E::Field(field, 0).into(), eval::regex(&String::from_utf8_lossy(&eval::unquote(&p)))?);
                Cmd::Where(Expr::Calc(if op == Op::Eq { e } else { E::Not(e.into()) }))
            }
            "lookup" => {
                let table = q.field()?;
                let pairs = |q: &mut P| -> R<Vec<(String, String)>> {
                    let mut v = vec![];
                    while q.peek().is_some() && !["output", "outputnew"].iter().any(|w| matches!(q.peek(), Some(K::Word(x)) if x.eq_ignore_ascii_case(w))) {
                        let a = q.field()?;
                        let b = if q.iword("as") { q.field()? } else { a.clone() };
                        v.push((a, b));
                        q.eat(&K::Comma);
                    }
                    if v.is_empty() { q.err("a column of the table") } else { Ok(v) }
                };
                let keys = pairs(&mut q)?;
                let new = q.iword("outputnew");
                let out = if new || q.iword("output") { Some(pairs(&mut q)?) } else { None };
                Cmd::Lookup { table, keys, out, new }
            }
            "fieldsummary" => {
                let mut n = 10;
                if let Some(v) = q.option("maxvals")? { n = v.parse().ok().filter(|&n| n <= 1000).ok_or("fieldsummary: maxvals needs a number up to 1000")? }
                Cmd::Summary { n, fields: if q.peek().is_some() { Some(q.list()?) } else { None } }
            }
            "dedup" => {
                let (mut n, mut fields, mut empty, mut keys) = (1, vec![], false, vec![]);
                if let Ok(x) = q.number() { n = x }
                if n == 0 { return Err("dedup: the number of rows to keep must be at least 1".into()) }
                while q.peek().is_some() {
                    if let Some(v) = q.option("keepempty")? { empty = matches!(&v.to_ascii_lowercase()[..], "true" | "t" | "1") }
                    else if ["keepevents", "consecutive"].iter().any(|o| q.word(o) && q.t.get(q.i + 1) == Some(&K::Op(Op::Eq))) { return q.err("a field or keepempty=true; other options are not available") }
                    else if !fields.is_empty() && q.iword("sortby") { while q.peek().is_some() { let d = q.eat(&K::Sign('-')); if !d { q.eat(&K::Sign('+')); } keys.push((q.field()?, d)); } }
                    else { fields.push(q.field()?); q.eat(&K::Comma); }
                }
                if fields.is_empty() { return q.err("a field name") }
                let d = Cmd::Dedup { n, fields, empty };
                if keys.is_empty() { d } else { g.cmds.push(d); Cmd::Sort { n: usize::MAX, keys } }
            }
            "fields" => { let remove = q.eat(&K::Sign('-')); if !remove { q.eat(&K::Sign('+')); } Cmd::Fields { remove, names: q.list()? } }
            "stats" => { let aggs = named(q.aggs()?); let by = if q.iword("by") { q.list()? } else { vec![] }; Cmd::Stats { aggs, by } }
            "eventstats" => { let aggs = named(q.aggs()?); let by = if q.iword("by") { q.list()? } else { vec![] }; own(&aggs, name)?; Cmd::Eventstats { pre, aggs, by } }
            "streamstats" => {
                let (mut n, mut each, mut time, mut current) = (0, false, None, true);
                let yes = |v: &str| match &v.to_ascii_lowercase()[..] { "true" | "t" | "1" => Ok(true), "false" | "f" | "0" => Ok(false), _ => Err(format!("streamstats: `{v}` is neither true nor false")) };
                loop {
                    if let Some(v) = q.option("window")? { n = v.parse().ok().filter(|&n| n <= 10_000).ok_or("streamstats: window needs a number up to 10000")? }
                    else if let Some(v) = q.option("current")? { current = yes(&v)? }
                    else if let Some(v) = q.option("global")? { each = !yes(&v)? }
                    else if let Some(v) = q.option("time_window")? { time = Some(match span_of(&v, "streamstats")? { Span::Time(s, _) => s, _ => return Err(format!("streamstats: `{v}` needs a unit, as in time_window=5m")) }) }
                    else { break }
                    q.eat(&K::Comma);
                }
                let aggs = named(q.aggs()?);
                let by = if q.iword("by") { q.list()? } else { vec![] };
                own(&aggs, name)?;
                let window = match (time, n) { (Some(_), 1..) => return Err("streamstats: use either window or time_window".into()), (Some(t), 0) => Window::Time(t), (None, 0) => Window::All, (None, n) => Window::Rows { n, each } };
                if window == Window::All { if let Some(a) = aggs.iter().find(|a| matches!(a.f, Func::Values(_) | Func::List(_) | Func::Perc(_) | Func::Mode)) { return Err(format!("streamstats: {} needs window= or time_window=", a.name)) } }
                Cmd::Streamstats { pre, aggs, by, window, current }
            }
            "timechart" => {
                let (mut span, mut limit) = (None, 10);
                loop {
                    if let Some(v) = q.option("span")? {
                        span = Some(match span_of(&v, "timechart")? { Span::Time(s, _) => s, _ => return Err(format!("timechart: `{v}` needs a unit, as in span=5m")) });
                    } else if let Some(v) = q.option("limit")? { limit = v.parse().map_err(|_| "timechart: limit needs a number")? } else { break }
                }
                let agg = named(q.aggs()?);
                let by = if q.iword("by") { Some(q.field()?) } else { None };
                Cmd::Timechart { span, limit, agg, by }
            }
            "top" | "rare" => {
                let mut n = 10;
                if let Some(v) = q.option("limit")? { n = v.parse().map_err(|_| format!("{low}: limit needs a number"))? } else if q.number().is_ok_and(|x| { n = x; true }) {}
                let (mut fields, mut by) = (vec![], vec![]);
                while q.peek().is_some() {
                    if !fields.is_empty() && q.iword("by") { by = q.list()?; break }
                    fields.push(q.field()?);
                    q.eat(&K::Comma);
                }
                if fields.is_empty() { return q.err("a field name") }
                Cmd::Top { n: if n == 0 { usize::MAX } else { n }, fields, by, rare: low == "rare" }
            }
            "sort" => {
                let n = if let Some(v) = q.option("limit")? { v.parse().map_err(|_| "sort: limit needs a number")? } else { q.number().unwrap_or(0) };
                let mut keys = vec![];
                while q.peek().is_some() {
                    let d = q.eat(&K::Sign('-'));
                    if !d { q.eat(&K::Sign('+')); }
                    keys.push((q.field()?, d));
                    q.eat(&K::Comma);
                }
                if keys.is_empty() { return q.err("a field name") }
                Cmd::Sort { n: if n == 0 { usize::MAX } else { n }, keys }
            }
            "head" => { let n = if let Some(v) = q.option("limit")? { v.parse().map_err(|_| "head: limit needs a number")? } else if q.peek().is_none() { 10 } else { q.number()? }; Cmd::Head(n) }
            _ => return Err(format!("unknown command `{name}`; available: search, where, eval, rex, regex, bin, dedup, rename, fields, table, fillnull, lookup, join, append, fieldsummary, stats, eventstats, streamstats, timechart, top, rare, sort, head")),
        };
        g.cmds.push(cmd);
        q.end()?;
    }
    Ok(g)
}
