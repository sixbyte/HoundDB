//! The search language: a subset of SPL with the same names and meaning. See `docs/search.md`.
use crate::{codec::parse_int, fields::{parse_when, zone_offset}, lexer::is_delim, store::Query};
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
        let x: f64 = s.parse().ok()?;
        x.is_finite().then_some(Num::F(if neg { -x } else { x }))
    }
    pub fn exact(n: i128) -> Num { if n % NANO == 0 && i64::try_from(n / NANO).is_ok() { Num::I((n / NANO) as i64) } else { Num::D(n) } }
    pub fn nano(self) -> Option<i128> { match self { Num::I(i) => Some(i as i128 * NANO), Num::D(d) => Some(d), Num::F(_) => None } }
    pub fn f64(self) -> f64 { match self { Num::I(i) => i as f64, Num::D(d) => d as f64 / 1e9, Num::F(f) => f } }
    pub fn cmp(self, o: Num) -> Ordering {
        if let (Num::I(a), Num::I(b)) = (self, o) { return a.cmp(&b) }
        self.f64().partial_cmp(&o.f64()).unwrap_or(Ordering::Equal).then_with(|| match (self.nano(), o.nano()) { (Some(a), Some(b)) => a.cmp(&b), (a, b) => a.is_none().cmp(&b.is_none()) })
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
#[derive(Clone, PartialEq, Debug)]
pub struct Glob(pub Vec<G>);
impl Glob {
    /// The text, if the pattern is just `*text*`.
    pub fn contains(&self) -> Option<&[u8]> { if let [G::Any, G::Lit(l), G::Any] = &self.0[..] { Some(l) } else { None } }
    pub fn matches(&self, v: &[u8]) -> bool {
        if let Some(l) = self.contains() { return memchr::memmem::find(v, l).is_some() }
        let (p, mut i, mut k, mut back) = (&self.0, 0, 0, None);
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
pub struct Word { parts: Vec<Vec<u8>>, open: bool, end: bool }
impl Word {
    pub fn matches(&self, v: &[u8]) -> bool {
        let (first, last) = (&self.parts[0], self.parts.last().unwrap());
        let left = |i: usize| self.open || i == 0 || is_delim(v[i - 1]) || is_delim(first[0]);
        let right = |e: usize| self.end || e == v.len() || is_delim(v[e]) || is_delim(last[last.len() - 1]);
        if self.parts.len() == 1 { return memchr::memmem::find_iter(v, first).any(|i| left(i) && right(i + first.len())) || overlaps(v, first, &left, &right) }
        let Some(i) = (0..v.len()).find(|&i| v[i..].starts_with(first) && left(i)) else { return false };
        let mut at = i + first.len();
        for p in &self.parts[1..self.parts.len() - 1] { match memchr::memmem::find(&v[at..], p) { Some(x) => at += x + p.len(), None => return false } }
        (at..v.len()).any(|i| v[i..].starts_with(last) && right(i + last.len()))
    }
}
/// `find_iter` skips overlapping occurrences, of which only a later one may be delimited.
fn overlaps(v: &[u8], t: &[u8], left: &dyn Fn(usize) -> bool, right: &dyn Fn(usize) -> bool) -> bool {
    let mut from = 0;
    while let Some(i) = memchr::memmem::find(&v[from..], t) { if left(from + i) && right(from + i + t.len()) { return true } from += i + 1 }
    false
}

#[derive(Clone, Debug)]
pub enum Operand { Field(String), Num(Num), Str(Vec<u8>) }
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
    Word(Word),
    /// `from <= _time < to`
    Time(i64, i64),
}
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Func { Count, Sum, Avg, Min, Max, Dc }
#[derive(Clone, Debug)]
pub struct Agg { pub f: Func, pub field: Option<String>, pub name: String }
#[derive(Clone, Debug)]
pub enum Cmd {
    Where(Expr),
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

/// Split at `|` outside quotes.
fn stages(s: &str) -> R<Vec<&str>> {
    let (mut v, mut from, mut q, mut esc) = (vec![], 0, None, false);
    for (i, c) in s.char_indices() {
        if esc { esc = false; continue }
        match (q, c) {
            (_, '\\') => esc = true,
            (Some(x), c) if x == c => q = None,
            (None, '"') => q = Some(c),
            (None, '|') => { v.push(&s[from..i]); from = i + 1 }
            _ => {}
        }
    }
    if q.is_some() { return Err("a quote is not closed".into()) }
    v.push(&s[from..]);
    Ok(v)
}
fn quoted(s: &str, i: &mut usize, q: char) -> R<String> {
    // Escapes stay in: what they mean depends on where the text is used.
    let a = *i + 1;
    let mut esc = false;
    for (k, c) in s[a..].char_indices() {
        if esc { esc = false } else if c == '\\' { esc = true } else if c == q { *i = a + k + 1; return Ok(s[a..a + k].into()) }
    }
    Err("a quote is not closed".into())
}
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
    (vec![], Some(Glob(g)))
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
                let parts: Vec<Vec<u8>> = g.0.iter().filter_map(|x| if let G::Lit(l) = x { Some(l.clone()) } else { None }).collect();
                Ok(if parts.is_empty() { Expr::All } else { Expr::Word(Word { parts, open: g.0[0] == G::Any, end: g.0.last() == Some(&G::Any) }) })
            }
        }
    }
    fn compare(&self, field: String, op: Op, v: &str) -> R<Expr> {
        if field.contains('*') { return Err(format!("`{field}`: field names cannot contain * in a condition")) }
        let test = if field == "_time" {
            Test::Num(op, Num::I(moment(v, self.now, self.tz)?))
        } else {
            match (op, plain(v, true)) {
                (Op::Eq, (_, Some(g))) => if g.0 == [G::Any] { Test::Any } else { Test::Like(g) },
                (Op::Ne, (_, Some(g))) => if g.0 == [G::Any] { return Ok(Expr::Const(false)) } else { Test::NotLike(g) },
                (Op::Eq, (t, _)) => Test::Is(t),
                (Op::Ne, (t, _)) => Test::IsNot(t),
                (op, _) => { let t = plain(v, false).0; Test::Order(op, Num::parse(&t), t) }
            }
        };
        Ok(Expr::Test { field, test, strict: false })
    }

    // --- where: AND binds more tightly than OR
    fn cond(&mut self, depth: usize) -> R<Expr> {
        if depth > 100 { return Err("the expression is nested too deeply".into()) }
        let mut any = vec![];
        loop {
            let mut all = vec![self.cond_not(depth)?];
            while self.iword("AND") { all.push(self.cond_not(depth)?) }
            any.push(if all.len() == 1 { all.pop().unwrap() } else { Expr::And(all) });
            if !self.iword("OR") { break }
        }
        Ok(if any.len() == 1 { any.pop().unwrap() } else { Expr::Or(any) })
    }
    fn cond_not(&mut self, depth: usize) -> R<Expr> {
        if depth > 100 { return Err("the expression is nested too deeply".into()) }
        if self.iword("NOT") { return Ok(Expr::Not(self.cond_not(depth + 1)?.into())) }
        if self.eat(&K::Open) {
            let e = self.cond(depth + 1)?;
            return if self.eat(&K::Close) { Ok(e) } else { self.err("`)`") };
        }
        if let (Some(K::Word(f)), Some(K::Open)) = (self.peek().cloned(), self.t.get(self.i + 1)) {
            self.i += 2;
            let e = match &f.to_ascii_lowercase()[..] {
                n @ ("isnull" | "isnotnull") => { let e = Expr::Null(self.field()?); if n == "isnull" { e } else { Expr::Not(e.into()) } }
                "like" => {
                    let field = self.field()?;
                    if !self.eat(&K::Comma) { return self.err("`,`") }
                    let Some(K::Str(p)) = self.next() else { self.i -= 1; return self.err("a pattern in double quotes") };
                    let (mut g, mut cur) = (vec![], vec![]);
                    for &c in &plain(&p, false).0 {
                        if matches!(c, b'%' | b'_') { if !cur.is_empty() { g.push(G::Lit(std::mem::take(&mut cur))) } g.push(if c == b'%' { G::Any } else { G::One }) } else { cur.push(c) }
                    }
                    if !cur.is_empty() { g.push(G::Lit(cur)) }
                    g.dedup_by(|a, b| *a == G::Any && *b == G::Any);
                    Expr::Test { field, test: Test::Like(Glob(g)), strict: true }
                }
                _ => return Err(format!("where: unknown function `{f}`; available: isnull, isnotnull, like")),
            };
            return if self.eat(&K::Close) { Ok(e) } else { self.err("`)`") };
        }
        let a = self.operand()?;
        let Some(K::Op(op)) = self.peek().cloned() else { return self.err("a comparison") };
        self.i += 1;
        let b = self.operand()?;
        let flip = match op { Op::Lt => Op::Gt, Op::Le => Op::Ge, Op::Gt => Op::Lt, Op::Ge => Op::Le, o => o };
        Ok(match (a, b) {
            (Operand::Field(a), Operand::Field(b)) => Expr::Fields(a, op, b),
            (Operand::Field(f), v) => self.cond_test(f, op, v)?,
            (v, Operand::Field(f)) => self.cond_test(f, flip, v)?,
            (Operand::Num(a), Operand::Num(b)) => Expr::Const(op.holds(a.cmp(b))),
            (Operand::Str(a), Operand::Str(b)) => Expr::Const(op.holds(a.cmp(&b))),
            _ => return Err("where: cannot compare a number with a text".into()),
        })
    }
    fn cond_test(&self, field: String, op: Op, v: Operand) -> R<Expr> {
        let test = match v {
            // `_time` counts seconds, as in SPL; times are kept in milliseconds.
            Operand::Num(n) if field == "_time" => Test::Num(op, Num::exact(n.nano().ok_or("where: not a time")? * 1000)),
            Operand::Str(s) if field == "_time" => Test::Num(op, Num::I(moment(&String::from_utf8_lossy(&s), self.now, self.tz)?)),
            Operand::Num(n) => Test::Num(op, n),
            Operand::Str(s) => Test::Text(op, s),
            Operand::Field(_) => unreachable!(),
        };
        Ok(Expr::Test { field, test, strict: true })
    }
    fn operand(&mut self) -> R<Operand> {
        let neg = self.eat(&K::Sign('-'));
        match self.next() {
            Some(K::Word(w)) => match Num::parse(format!("{}{w}", if neg { "-" } else { "" }).as_bytes()) {
                Some(n) => Ok(Operand::Num(n)),
                None if !neg => Ok(Operand::Field(w)),
                None => Err("where: arithmetic is not available yet".into()),
            },
            Some(K::Quoted(f)) if !neg => Ok(Operand::Field(f)),
            Some(K::Str(s)) if !neg => Ok(Operand::Str(plain(&s, false).0)),
            _ => { self.i -= 1; self.err("a field, a number or a text in double quotes") }
        }
    }

    // --- aggregation
    fn aggs(&mut self) -> R<Vec<Agg>> {
        let mut v: Vec<Agg> = vec![];
        loop {
            let Some(K::Word(f)) = self.peek().cloned() else { return if v.is_empty() { self.err("a function such as count or sum(field)") } else { Ok(v) } };
            if !v.is_empty() && f.eq_ignore_ascii_case("by") { return Ok(v) }
            self.i += 1;
            let func = match &f.to_ascii_lowercase()[..] {
                "count" | "c" => Func::Count, "sum" => Func::Sum, "avg" | "mean" => Func::Avg, "min" => Func::Min, "max" => Func::Max, "dc" | "distinct_count" => Func::Dc,
                _ => return Err(format!("{}: unknown function `{f}`; available: count, sum, avg, min, max, dc", self.name)),
            };
            let mut field = None;
            if self.eat(&K::Open) { if !self.eat(&K::Close) { field = Some(self.field()?); if !self.eat(&K::Close) { return self.err("`)`") } } }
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

/// `now` in ms; `tz`: offset of the time zone for dates and day boundaries, in ms.
pub fn parse(s: &str, now: i64, tz: i64) -> R<Program> {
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
        let mut q = p(lex(rest, false)?, name);
        g.cmds.push(match &low[..] {
            "" => return Err("a command is missing after `|`".into()),
            "where" => { let e = q.cond(0)?; Cmd::Where(e) }
            "fields" => { let remove = q.eat(&K::Sign('-')); if !remove { q.eat(&K::Sign('+')); } Cmd::Fields { remove, names: q.list()? } }
            "stats" => { let aggs = q.aggs()?; let by = if q.iword("by") { q.list()? } else { vec![] }; Cmd::Stats { aggs, by } }
            "timechart" => {
                let (mut span, mut limit) = (None, 10);
                loop {
                    if let Some(v) = q.option("span")? {
                        let d = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
                        let n: i64 = if d == 0 { 1 } else { v[..d].parse().map_err(|_| "timechart: bad span")? };
                        span = Some(unit(&v[d..]).and_then(|u| u.checked_mul(n)).filter(|&x| x > 0).ok_or(format!("timechart: `{v}` is not a span: use for example 5m, 1h or 1d"))?);
                    } else if let Some(v) = q.option("limit")? { limit = v.parse().map_err(|_| "timechart: limit needs a number")? } else { break }
                }
                let agg = q.aggs()?;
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
            "eval" | "rex" | "bin" | "bucket" | "dedup" | "lookup" | "eventstats" | "streamstats" | "join" | "append" => return Err(format!("the command `{low}` is planned but not available yet")),
            _ => return Err(format!("unknown command `{name}`; available: where, fields, stats, timechart, top, rare, sort, head")),
        });
        q.end()?;
    }
    Ok(g)
}
