//! Expressions of `eval` and `where`: parsed once, then calculated per value, per dictionary entry or per row.
//!
//! A condition is yes, no or unknown (1, 0, 2); it is unknown if a field that it needs is missing.
//! Any other expression is a value. The parser keeps the two apart, as SPL does.
use crate::{codec::parse_int, fields::{parse_when, zone_offset}, search::V, spl::*, table::Table};
use regex::bytes::Regex;
use std::{cmp::Ordering, sync::Arc};

type R<T> = Result<T, String>;
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum F {
    // conditions
    IsNull, IsNotNull, IsNum, IsInt, IsStr, Cidr, Match, Like, In,
    // values
    If, Case, Coalesce, NullIf, Lower, Upper, Len, Substr, Replace, Trim, LTrim, RTrim, UrlDecode, ToString, ToNumber, Sha256,
    Abs, Ceil, Floor, Round, Sqrt, Pow, Exp, Ln, Log, Min, Max, Strftime, Strptime, Relative, Split, MvCount, MvIndex, MvJoin,
}
/// Name, function, least and most arguments.
const FUNCS: [(&str, F, usize, usize); 49] = [
    ("isnull", F::IsNull, 1, 1), ("isnotnull", F::IsNotNull, 1, 1), ("isnum", F::IsNum, 1, 1), ("isint", F::IsInt, 1, 1), ("isstr", F::IsStr, 1, 1),
    ("cidrmatch", F::Cidr, 2, 2), ("match", F::Match, 2, 2), ("like", F::Like, 2, 2), ("in", F::In, 2, 1000),
    ("if", F::If, 3, 3), ("case", F::Case, 2, 1000), ("coalesce", F::Coalesce, 1, 1000), ("nullif", F::NullIf, 2, 2),
    ("lower", F::Lower, 1, 1), ("upper", F::Upper, 1, 1), ("len", F::Len, 1, 1), ("substr", F::Substr, 2, 3), ("replace", F::Replace, 3, 3),
    ("trim", F::Trim, 1, 2), ("ltrim", F::LTrim, 1, 2), ("rtrim", F::RTrim, 1, 2), ("urldecode", F::UrlDecode, 1, 1),
    ("tostring", F::ToString, 1, 2), ("tonumber", F::ToNumber, 1, 2), ("sha256", F::Sha256, 1, 1),
    ("abs", F::Abs, 1, 1), ("ceil", F::Ceil, 1, 1), ("ceiling", F::Ceil, 1, 1), ("floor", F::Floor, 1, 1), ("round", F::Round, 1, 2), ("sqrt", F::Sqrt, 1, 1),
    ("pow", F::Pow, 2, 2), ("exp", F::Exp, 1, 1), ("ln", F::Ln, 1, 1), ("log", F::Log, 1, 2), ("min", F::Min, 1, 1000), ("max", F::Max, 1, 1000),
    ("strftime", F::Strftime, 2, 2), ("strptime", F::Strptime, 2, 2), ("relative_time", F::Relative, 2, 2),
    ("split", F::Split, 2, 2), ("mvcount", F::MvCount, 1, 1), ("mvindex", F::MvIndex, 2, 3), ("mvjoin", F::MvJoin, 2, 2),
    // Without arguments: replaced while parsing.
    ("null", F::Coalesce, 0, 0), ("true", F::Coalesce, 0, 0), ("false", F::Coalesce, 0, 0), ("now", F::Coalesce, 0, 0), ("time", F::Coalesce, 0, 0),
];
#[derive(Clone, Debug)]
pub enum E {
    Null,
    Bool(bool),
    Lit(V),
    /// A field, and the number of its column once `bind` has been called.
    Field(String, usize),
    And(Vec<E>),
    Or(Vec<E>),
    Not(Box<E>),
    Cmp(Op, Box<E>, Box<E>),
    /// `+ - * / %`, and `.` to join texts
    Bin(char, Box<E>, Box<E>),
    Neg(Box<E>),
    /// The first argument is matched against a constant pattern.
    Glob(Box<E>, Glob),
    Regex(Box<E>, Arc<Regex>),
    Net(Box<E>, Vec<Net>),
    Subst(Box<E>, Arc<Regex>, Vec<u8>, bool),
    Call(F, Vec<E>, /** time zone, ms */ i64),
    /// All groups of a regular expression packed into one text, and one group of it, else the second value.
    Groups(Box<E>, Arc<Regex>),
    Group(usize, Box<E>, Box<E>),
    /// Row of a table that has these values, and a column of the row whose number the expression gives.
    Find(Arc<Table>, Vec<E>),
    Cell(Arc<Table>, usize, Box<E>),
    /// Start of the interval that holds a number or a time: length and origin, in billionths or in milliseconds.
    Floor(Box<E>, Span),
}
#[derive(Clone, Copy, Debug)]
pub enum Span { Num(i128), Time(i64, i64) }
#[derive(Clone, Copy, Debug)]
pub struct Net { v6: bool, addr: u128, mask: u128 }
fn address(v: &[u8]) -> Option<(bool, u128)> {
    match std::str::from_utf8(v).ok()?.parse::<std::net::IpAddr>().ok()? {
        std::net::IpAddr::V4(a) => Some((false, u32::from(a) as u128)),
        std::net::IpAddr::V6(a) => Some(a.to_ipv4_mapped().map_or((true, u128::from(a)), |a| (false, u32::from(a) as u128))),
    }
}
impl Net {
    pub fn addr(&self) -> u128 { self.addr }
    pub fn bits(&self) -> u32 { self.mask.count_ones() }
    /// Same family and length?
    pub fn like(&self, o: &Net) -> bool { self.v6 == o.v6 && self.mask == o.mask }
    /// Start of the network of this length that holds the address.
    pub fn cut(&self, a: &Net) -> Option<u128> { (self.v6 == a.v6).then_some(a.addr & self.mask) }
    pub fn parse(s: &[u8]) -> Option<Net> {
        let i = s.iter().position(|&c| c == b'/').unwrap_or(s.len());
        let (v6, addr) = address(&s[..i])?;
        let bits = if v6 { 128 } else { 32 };
        let n: u32 = if i == s.len() { bits } else { std::str::from_utf8(&s[i + 1..]).ok()?.parse().ok().filter(|&n| n <= bits)? };
        let mask = if n == 0 { 0 } else { u128::MAX << (bits - n) };
        Some(Net { v6, addr: addr & mask, mask })
    }
    pub fn holds(&self, v: &[u8]) -> bool { address(v).is_some_and(|(v6, a)| v6 == self.v6 && a & self.mask == self.addr) }
}

// ---------------------------------------------------------------- calculation

pub type Get<'a> = &'a dyn Fn(usize) -> V;
pub fn num(x: f64) -> V { if x.is_finite() { V::Num(tidy(x)) } else { V::Null } }
/// Whole numbers print the same however they were calculated.
fn tidy(x: f64) -> Num { if x.fract() == 0.0 && x.abs() < 9e15 { Num::I(x as i64) } else { Num::F(x) } }
/// Exact as long as the result has at most nine decimals, otherwise as a 64-bit float.
pub fn arith(op: char, a: Num, b: Num) -> V {
    let small = |n: i128| n.unsigned_abs() < 1 << 100;
    let exact = match (op, a, b) {
        ('+', Num::I(a), Num::I(b)) => a.checked_add(b).map(Num::I),
        ('-', Num::I(a), Num::I(b)) => a.checked_sub(b).map(Num::I),
        ('*', Num::I(a), Num::I(b)) => a.checked_mul(b).map(Num::I),
        _ => None,
    }.or_else(|| {
        let (a, b) = (a.nano()?, b.nano()?);
        if !small(a) || !small(b) { return None }
        let whole = |n: i128, d: i128| (n % d == 0).then_some(n / d);
        match op { '+' => Some(a + b), '-' => Some(a - b), '*' => whole(a.checked_mul(b)?, NANO), '/' if b != 0 => whole(a.checked_mul(NANO)?, b), '%' if b != 0 => Some(a % b), _ => None }.map(Num::exact)
    });
    if let Some(n) = exact { return V::Num(n) }
    let (a, b) = (a.f64(), b.f64());
    match op { '+' => num(a + b), '-' => num(a - b), '*' => num(a * b), '/' => num(a / b), _ => num(a % b) }
}
/// A text that is written like a number becomes one, so that `coalesce(bytes, 0)` has one kind of value.
fn settle(v: V) -> V {
    if let V::Str(s) = &v {
        if s.first().is_some_and(|c| c.is_ascii_digit() || *c == b'-') {
            if let Some(n @ (Num::I(_) | Num::D(_))) = Num::parse(s) { if n.to_string().as_bytes() == &s[..] { return V::Num(n) } }
        }
    }
    v
}
fn chars(v: &[u8]) -> Vec<char> { String::from_utf8_lossy(v).chars().collect() }
fn text(s: String) -> V { V::Str(s.into_bytes()) }
fn hex(c: u8) -> Option<u8> { (c as char).to_digit(16).map(|x| x as u8) }
fn hold(op: Op, o: Ordering) -> u8 { op.holds(o) as u8 }

impl E {
    /// Is the value a number whatever the fields hold?
    fn numeric(&self) -> bool {
        match self {
            E::Lit(V::Num(_)) | E::Neg(_) => true,
            E::Bin(op, ..) => *op != '.',
            E::Call(f, ..) => matches!(f, F::Len | F::ToNumber | F::Abs | F::Ceil | F::Floor | F::Round | F::Sqrt | F::Pow | F::Exp | F::Ln | F::Log | F::Strptime | F::Relative | F::MvCount),
            _ => false,
        }
    }
    /// Is this a condition?
    pub fn cond(&self) -> bool {
        match self {
            E::Bool(_) | E::And(_) | E::Or(_) | E::Not(_) | E::Cmp(..) | E::Glob(..) | E::Regex(..) | E::Net(..) => true,
            E::Call(f, ..) => matches!(f, F::IsNull | F::IsNotNull | F::IsNum | F::IsInt | F::IsStr | F::Cidr | F::Match | F::Like | F::In),
            _ => false,
        }
    }
    fn kids(&self) -> Vec<&E> {
        match self {
            E::Null | E::Bool(_) | E::Lit(_) | E::Field(..) => vec![],
            E::And(v) | E::Or(v) | E::Call(_, v, _) | E::Find(_, v) => v.iter().collect(),
            E::Cmp(_, a, b) | E::Bin(_, a, b) | E::Group(_, a, b) => vec![a, b],
            E::Not(a) | E::Neg(a) | E::Glob(a, _) | E::Regex(a, _) | E::Net(a, _) | E::Subst(a, ..) | E::Groups(a, _) | E::Floor(a, _) | E::Cell(_, _, a) => vec![a],
        }
    }
    fn kids_mut(&mut self) -> Vec<&mut E> {
        match self {
            E::Null | E::Bool(_) | E::Lit(_) | E::Field(..) => vec![],
            E::And(v) | E::Or(v) | E::Call(_, v, _) | E::Find(_, v) => v.iter_mut().collect(),
            E::Cmp(_, a, b) | E::Bin(_, a, b) | E::Group(_, a, b) => vec![a, b],
            E::Not(a) | E::Neg(a) | E::Glob(a, _) | E::Regex(a, _) | E::Net(a, _) | E::Subst(a, ..) | E::Groups(a, _) | E::Floor(a, _) | E::Cell(_, _, a) => vec![a],
        }
    }
    pub fn fields(&self, f: &mut dyn FnMut(&str, usize)) { if let E::Field(n, i) = self { f(n, *i) } self.kids().into_iter().for_each(|k| k.fields(f)) }
    /// The same expression with a column number for every field.
    pub fn bind(&self, of: &mut dyn FnMut(&str) -> usize) -> E {
        fn go(e: &mut E, of: &mut dyn FnMut(&str) -> usize) { if let E::Field(n, i) = e { *i = of(n) } e.kids_mut().into_iter().for_each(|k| go(k, of)) }
        let mut e = self.clone();
        go(&mut e, of);
        e
    }

    pub fn test(&self, g: Get) -> u8 {
        let not = |x: u8| [1, 0, 2][x as usize];
        match self {
            E::Bool(b) => *b as u8,
            E::And(v) => { let mut r = 1; for e in v { match e.test(g) { 0 => return 0, 2 => r = 2, _ => {} } } r }
            E::Or(v) => { let mut r = 0; for e in v { match e.test(g) { 1 => return 1, 2 => r = 2, _ => {} } } r }
            E::Not(e) => not(e.test(g)),
            E::Cmp(op, a, b) => {
                let (x, y) = (a.val(g), b.val(g));
                if x.is_null() || y.is_null() { return 2 }
                // A list passes if one of its values does.
                if let V::List(l) = &x { return l.iter().any(|v| E::Cmp(*op, E::Lit(V::Str(v.clone())).into(), E::Lit(y.clone()).into()).test(g) == 1) as u8 }
                if let V::List(l) = &y { return l.iter().any(|v| E::Cmp(*op, E::Lit(x.clone()).into(), E::Lit(V::Str(v.clone())).into()).test(g) == 1) as u8 }
                let quoted = matches!(**a, E::Lit(V::Str(_))) || matches!(**b, E::Lit(V::Str(_)));
                match (x.num(), y.num()) {
                    // A quoted text is compared as text, unless the other side was calculated as a number.
                    (Some(m), Some(n)) if !quoted || matches!(x, V::Num(_) | V::Time(_)) || matches!(y, V::Num(_) | V::Time(_)) => hold(*op, m.cmp(n)),
                    // A number and something that is none are different, and in no order.
                    (None, _) | (_, None) if !quoted && (a.numeric() || b.numeric()) => (*op == Op::Ne) as u8,
                    _ => hold(*op, x.text().cmp(&y.text())),
                }
            }
            E::Glob(e, p) => match e.val(g) { V::Null => 2, v => p.matches(&v.text()) as u8 },
            E::Regex(e, r) => match e.val(g) { V::Null => 2, v => r.is_match(&v.text()) as u8 },
            E::Net(e, n) => match e.val(g) { V::Null => 2, v => { let t = v.text(); n.iter().any(|n| n.holds(&t)) as u8 } },
            E::Call(f, a, _) => {
                let v = a[0].val(g);
                match f {
                    F::IsNull => v.is_null() as u8,
                    F::IsNotNull => !v.is_null() as u8,
                    _ if v.is_null() => 2,
                    F::IsNum => v.num().is_some() as u8,
                    F::IsInt => matches!(v.num(), Some(Num::I(_))) as u8,
                    F::IsStr => v.num().is_none() as u8,
                    // in(x, a, b): like x=a OR x=b
                    F::In => { let mut r = 0; for b in &a[1..] { match E::Cmp(Op::Eq, E::Lit(v.clone()).into(), b.clone().into()).test(g) { 1 => return 1, 2 => r = 2, _ => {} } } r }
                    _ => unreachable!("a pattern was compiled while parsing"),
                }
            }
            _ => unreachable!("not a condition"),
        }
    }

    pub fn val(&self, g: Get) -> V {
        let n = |e: &E| e.val(g).num();
        if self.cond() { return match self.test(g) { 2 => V::Null, x => V::Num(Num::I(x as i64)) } }
        match self {
            E::Null => V::Null,
            E::Lit(v) => v.clone(),
            E::Field(_, i) => g(*i),
            E::Neg(e) => n(e).map_or(V::Null, |x| arith('-', Num::I(0), x)),
            E::Bin('.', a, b) => { let (a, b) = (a.val(g), b.val(g)); if a.is_null() || b.is_null() { return V::Null } let mut t = a.text(); t.extend(b.text()); V::Str(t) }
            E::Bin('+', a, b) => {
                let (a, b) = (a.val(g), b.val(g));
                match (a.num(), b.num()) { (Some(x), Some(y)) => arith('+', x, y), (None, None) if !a.is_null() && !b.is_null() => { let mut t = a.text(); t.extend(b.text()); V::Str(t) } _ => V::Null }
            }
            E::Bin(op, a, b) => match (n(a), n(b)) { (Some(x), Some(y)) => arith(*op, x, y), _ => V::Null },
            E::Subst(e, r, with, all) => match e.val(g) { V::Null => V::Null, v => { let t = v.text(); V::Str(if *all { r.replace_all(&t, &with[..]) } else { r.replace(&t, &with[..]) }.into_owned()) } },
            E::Groups(e, r) => match e.val(g) {
                V::Null => V::Null,
                v => r.captures(&v.text()).map_or(V::Null, |c| {
                    let mut o = vec![];
                    c.iter().skip(1).for_each(|m| match m { None => o.extend(0u32.to_le_bytes()), Some(m) => { o.extend((m.len() as u32 + 1).to_le_bytes()); o.extend(m.as_bytes()) } });
                    V::Str(o)
                }),
            },
            E::Group(i, e, other) => {
                if let V::Str(b) = e.val(g) {
                    let mut p = 0;
                    for k in 0..=*i {
                        let n = u32::from_le_bytes(b[p..p + 4].try_into().unwrap()) as usize;
                        p += 4;
                        if k == *i && n > 0 { return V::Str(b[p..p + n - 1].to_vec()) }
                        p += n.saturating_sub(1);
                    }
                }
                other.val(g)
            }
            E::Find(t, k) => {
                let k: Vec<V> = k.iter().map(|e| e.val(g)).collect();
                if k.iter().any(|v| v.is_null()) { return V::Null }
                let k: Vec<Vec<u8>> = k.iter().map(|v| v.text()).collect();
                t.find(&k.iter().map(|v| &v[..]).collect::<Vec<_>>()).map_or(V::Null, |r| V::Num(Num::I(r as i64)))
            }
            E::Cell(t, c, r) => match r.val(g) { V::Num(Num::I(r)) => { let v = t.cell(r as u32, *c); if v.is_empty() { V::Null } else { V::Str(v.to_vec()) } } _ => V::Null },
            E::Floor(e, Span::Time(s, o)) => match e.val(g) { V::Time(t) => V::Time((t - o).div_euclid(*s) * s + o), v => v.num().and_then(|x| x.nano()).map_or(V::Null, |x| V::Num(Num::exact((x - *o as i128 * (NANO / 1000)).div_euclid(*s as i128 * (NANO / 1000)) * (*s as i128 * (NANO / 1000)) + *o as i128 * (NANO / 1000)))) },
            E::Floor(e, Span::Num(s)) => match e.val(g).num() { None => V::Null, Some(x) => match x.nano() { Some(x) => V::Num(Num::exact(x.div_euclid(*s) * s)), None => { let s = *s as f64 / 1e9; num((x.f64() / s).floor() * s) } } },
            E::Call(f, a, tz) => call(*f, a, *tz, g),
            _ => unreachable!("a condition"),
        }
    }
}

fn call(f: F, a: &[E], tz: i64, g: Get) -> V {
    match f {
        F::If => return if a[0].test(g) == 1 { a[1].val(g) } else { a[2].val(g) },
        F::Case => return a.chunks_exact(2).find(|c| c[0].test(g) == 1).map_or(V::Null, |c| c[1].val(g)),
        F::Coalesce => return a.iter().map(|e| e.val(g)).find(|v| !v.is_null()).unwrap_or(V::Null),
        F::Min | F::Max => {
            // Numbers are smaller than texts, as in `sort`.
            let it = a.iter().map(|e| e.val(g)).filter(|v| !v.is_null());
            return if f == F::Min { it.min_by(|a, b| a.cmp(b)) } else { it.max_by(|a, b| a.cmp(b)) }.unwrap_or(V::Null);
        }
        _ => {}
    }
    let v: Vec<V> = a.iter().map(|e| e.val(g)).collect();
    if f == F::NullIf { return if E::Cmp(Op::Eq, E::Lit(v[0].clone()).into(), E::Lit(v[1].clone()).into()).test(g) == 1 { V::Null } else { v[0].clone() } }
    if v.iter().any(|x| x.is_null()) { return V::Null }
    let t = |i: usize| v[i].text();
    let n = |i: usize| v[i].num();
    let whole = |i: usize| match n(i) { Some(Num::I(x)) => Some(x), _ => None };
    let float = |f: &dyn Fn(f64) -> f64| n(0).map_or(V::Null, |x| num(f(x.f64())));
    // Rounding is exact for exact numbers.
    let round = |f: &dyn Fn(i128) -> i128, h: &dyn Fn(f64) -> f64| match n(0) { None => V::Null, Some(x) => match x.nano() { Some(x) => V::Num(Num::exact(f(x))), None => num(h(x.f64())) } };
    match f {
        F::Lower => text(String::from_utf8_lossy(&t(0)).to_lowercase()),
        F::Upper => text(String::from_utf8_lossy(&t(0)).to_uppercase()),
        F::Len => V::Num(Num::I(chars(&t(0)).len() as i64)),
        F::Substr => {
            // Counted from 1; a negative start counts from the end.
            let (c, Some(s)) = (chars(&t(0)), whole(1)) else { return V::Null };
            let n = c.len() as i64;
            let from = if s < 0 { (n + s).max(0) } else { (s - 1).max(0) }.min(n);
            let len = if v.len() > 2 { let Some(l) = whole(2) else { return V::Null }; l.max(0) } else { n };
            text(c[from as usize..from.saturating_add(len).min(n) as usize].iter().collect())
        }
        F::Trim | F::LTrim | F::RTrim => {
            let (c, set) = (chars(&t(0)), if v.len() > 1 { chars(&t(1)) } else { vec![' ', '\t'] });
            let (mut a, mut b) = (0, c.len());
            if f != F::RTrim { while a < b && set.contains(&c[a]) { a += 1 } }
            if f != F::LTrim { while a < b && set.contains(&c[b - 1]) { b -= 1 } }
            text(c[a..b].iter().collect())
        }
        F::UrlDecode => {
            let (s, mut o, mut i) = (t(0), vec![], 0);
            while i < s.len() {
                match (s[i], s.get(i + 1).and_then(|&c| hex(c)), s.get(i + 2).and_then(|&c| hex(c))) { (b'%', Some(a), Some(b)) => { o.push(a << 4 | b); i += 3 } (c, ..) => { o.push(c); i += 1 } }
            }
            V::Str(o)
        }
        F::Sha256 => text(crate::store::sha256(&t(0)).iter().map(|b| format!("{b:02x}")).collect()),
        F::ToString if v.len() == 1 => V::Str(t(0)),
        F::ToString => match (&t(1)[..], n(0)) {
            (_, None) => V::Null,
            (b"hex", Some(Num::I(x))) => text(if x < 0 { format!("-0x{:X}", x.unsigned_abs()) } else { format!("0x{x:X}") }),
            (b"commas", Some(x)) => {
                // At most two decimals, as in SPL.
                let s = match x { Num::I(i) => i.to_string(), x => format!("{:.2}", x.f64()) };
                let (sign, d) = s.strip_prefix('-').map_or(("", &s[..]), |d| ("-", d));
                let (i, frac) = d.split_once('.').map_or((d, String::new()), |(i, f)| (i, format!(".{f}")));
                let mut o = String::new();
                for (k, c) in i.chars().enumerate() { if k > 0 && (i.len() - k) % 3 == 0 { o.push(',') } o.push(c) }
                text(format!("{sign}{o}{frac}"))
            }
            (b"duration", Some(x)) => {
                let s = x.f64();
                let (sign, w) = (if s < 0.0 { "-" } else { "" }, s.abs() as u64);
                let d = if w >= 86400 { format!("{}+", w / 86400) } else { String::new() };
                text(format!("{sign}{d}{:02}:{:02}:{:02}", w / 3600 % 24, w / 60 % 60, w % 60))
            }
            _ => V::Null,
        },
        F::ToNumber if v.len() == 1 => n(0).map_or(V::Null, V::Num),
        F::ToNumber => {
            let (s, Some(base @ 2..=36)) = (String::from_utf8_lossy(&t(0)).into_owned(), whole(1)) else { return V::Null };
            let s = if base == 16 { s.strip_prefix("0x").or(s.strip_prefix("0X")).unwrap_or(&s) } else { &s };
            i64::from_str_radix(s, base as u32).map_or(V::Null, |x| V::Num(Num::I(x)))
        }
        F::Abs => match n(0) { None => V::Null, Some(x) => if x.f64() < 0.0 { arith('-', Num::I(0), x) } else { V::Num(x) } },
        F::Ceil => round(&|x| -(-x).div_euclid(NANO) * NANO, &f64::ceil),
        F::Floor => round(&|x| x.div_euclid(NANO) * NANO, &f64::floor),
        F::Round => {
            let d = if v.len() > 1 { match whole(1) { Some(d @ 0..=15) => d as u32, _ => return V::Null } } else { 0 };
            // Half away from zero.
            let (unit, p) = (if d < 9 { 10i128.pow(9 - d) } else { 1 }, 10f64.powi(d as i32));
            round(&|x| { let y = (x.abs() + unit / 2) / unit * unit; if x < 0 { -y } else { y } }, &|x| (x * p).round() / p)
        }
        F::Sqrt => float(&f64::sqrt),
        F::Exp => float(&f64::exp),
        F::Ln => float(&f64::ln),
        F::Log => { let b = if v.len() > 1 { match n(1) { Some(b) => b.f64(), None => return V::Null } } else { 10.0 }; if b == 10.0 { float(&f64::log10) } else { float(&|x| x.ln() / b.ln()) } }
        F::Pow => match (n(0), n(1)) { (Some(a), Some(b)) => num(a.f64().powf(b.f64())), _ => V::Null },
        F::Strftime => match millis(&v[0]) { Some(x) => V::Str(strftime(x, tz, &t(1))), None => V::Null },
        F::Strptime => strptime(&t(0), &t(1), tz).map_or(V::Null, |x| V::Num(Num::exact(x as i128 * (NANO / 1000)))),
        F::Relative => match (millis(&v[0]), std::str::from_utf8(&t(1))) { (Some(x), Ok(s)) => moment(s, x, tz).map_or(V::Null, |x| V::Num(Num::exact(x as i128 * (NANO / 1000)))), _ => V::Null },
        F::Split => {
            let (s, d) = (t(0), t(1));
            if d.is_empty() { return V::List(chars(&s).into_iter().map(|c| c.to_string().into_bytes()).collect()) }
            let (mut o, mut a) = (vec![], 0);
            for i in memchr::memmem::find_iter(&s, &d) { o.push(s[a..i].to_vec()); a = i + d.len() }
            o.push(s[a..].to_vec());
            V::List(o)
        }
        F::MvCount => V::Num(Num::I(list(&v[0]).len() as i64)),
        F::MvJoin => V::Str(list(&v[0]).join(&t(1)[..])),
        F::MvIndex => {
            let l = list(&v[0]);
            let at = |i: usize| whole(i).map(|x| if x < 0 { x + l.len() as i64 } else { x });
            let Some(a) = at(1) else { return V::Null };
            if v.len() == 2 { return usize::try_from(a).ok().and_then(|a| l.get(a)).map_or(V::Null, |x| V::Str(x.clone())) }
            let Some(b) = at(2) else { return V::Null };
            if a < 0 || b < a || a >= l.len() as i64 { return V::Null }
            V::List(l[a as usize..(b as usize + 1).min(l.len())].to_vec())
        }
        _ => unreachable!(),
    }
}
fn list(v: &V) -> Vec<Vec<u8>> { match v { V::List(l) => l.clone(), v => vec![v.text()] } }
/// A time in milliseconds. Numbers count seconds.
fn millis(v: &V) -> Option<i64> { match v { V::Time(t) => Some(*t), v => match v.num()? { Num::F(x) => Some((x * 1000.0).floor() as i64), x => i64::try_from(x.nano()?.div_euclid(NANO / 1000)).ok() } } }

// ---------------------------------------------------------------- dates

const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
/// Year, month, day of a day number counted from 1970-01-01.
fn civil(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64, m, doy - (153 * mp + 2) / 5 + 1)
}
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = y - (m <= 2) as i64;
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1 - 719_468
}
fn zone(tz: i64, colon: bool) -> String { let m = tz.abs() / 60_000; format!("{}{:02}{}{:02}", if tz < 0 { '-' } else { '+' }, m / 60, if colon { ":" } else { "" }, m % 60) }
fn strftime(ms: i64, tz: i64, f: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let l = ms.saturating_add(tz);
    let (day, t) = (l.div_euclid(86_400_000), l.rem_euclid(86_400_000));
    let ((y, mo, d), (h, mi, s, frac)) = (civil(day), (t / 3_600_000, t / 60_000 % 60, t / 1000 % 60, t % 1000));
    let (wd, h12) = ((day + 4).rem_euclid(7) as usize, if h % 12 == 0 { 12 } else { h % 12 });
    let (mut o, mut i) = (vec![], 0);
    while i < f.len() {
        if f[i] != b'%' || i + 1 == f.len() { o.push(f[i]); i += 1; continue }
        i += 1;
        let _ = match f[i] {
            b'Y' => write!(o, "{y:04}"), b'y' => write!(o, "{:02}", y.rem_euclid(100)), b'm' => write!(o, "{mo:02}"), b'd' => write!(o, "{d:02}"), b'e' => write!(o, "{d:2}"),
            b'H' => write!(o, "{h:02}"), b'I' => write!(o, "{h12:02}"), b'M' => write!(o, "{mi:02}"), b'S' => write!(o, "{s:02}"), b'p' => write!(o, "{}", if h < 12 { "AM" } else { "PM" }),
            b'F' => write!(o, "{y:04}-{mo:02}-{d:02}"), b'T' => write!(o, "{h:02}:{mi:02}:{s:02}"), b'j' => write!(o, "{:03}", day - days(y, 1, 1) + 1),
            b'a' => write!(o, "{}", &DAYS[wd][..3]), b'A' => write!(o, "{}", DAYS[wd]), b'w' => write!(o, "{wd}"),
            b'b' => write!(o, "{}", &MONTHS[mo as usize - 1][..3]), b'B' => write!(o, "{}", MONTHS[mo as usize - 1]),
            b's' => write!(o, "{}", ms.div_euclid(1000)), b'z' => write!(o, "{}", zone(tz, false)), b'Z' => write!(o, "{}", if tz == 0 { "UTC".into() } else { zone(tz, true) }),
            b'N' | b'Q' => write!(o, "{frac:03}"), b'%' => write!(o, "%"),
            // %3N, %6N, %9N: that many digits of the second's fraction
            c @ (b'3' | b'6' | b'9') if matches!(f.get(i + 1), Some(b'N' | b'Q')) => { i += 1; write!(o, "{frac:03}{}", "0".repeat((c - b'3') as usize)) }
            c => write!(o, "%{}", c as char),
        };
        i += 1;
    }
    o
}
fn strptime(v: &[u8], f: &[u8], tz: i64) -> Option<i64> {
    let (mut y, mut mo, mut d, mut h, mut mi, mut s, mut ms, mut pm, mut off, mut abs) = (1970, 1, 1, 0, 0, 0, 0, None, tz, None);
    let f = String::from_utf8_lossy(f).replace("%F", "%Y-%m-%d").replace("%T", "%H:%M:%S");
    let (f, mut i, mut p) = (f.as_bytes(), 0, 0);
    fn digits(v: &[u8], p: &mut usize, most: usize) -> Option<i64> {
        let n = v[*p..].iter().take(most).take_while(|c| c.is_ascii_digit()).count();
        let x = std::str::from_utf8(&v[*p..*p + n]).ok()?.parse().ok()?;
        *p += n;
        Some(x)
    }
    let name = |p: &mut usize, all: &[&str]| -> Option<i64> {
        let i = all.iter().position(|n| v.len() >= *p + 3 && v[*p..*p + 3].eq_ignore_ascii_case(&n.as_bytes()[..3]))?;
        *p += if v[*p..].len() >= all[i].len() && v[*p..*p + all[i].len()].eq_ignore_ascii_case(all[i].as_bytes()) { all[i].len() } else { 3 };
        Some(i as i64)
    };
    while i < f.len() {
        if f[i] == b' ' { while v.get(p) == Some(&b' ') { p += 1 } i += 1; continue }
        if f[i] != b'%' || i + 1 == f.len() { if v.get(p) != Some(&f[i]) { return None } p += 1; i += 1; continue }
        i += 1;
        if p > v.len() { return None }
        match f[i] {
            b'Y' => y = digits(v, &mut p, 4)?, b'y' => { let x = digits(v, &mut p, 2)?; y = x + if x < 69 { 2000 } else { 1900 } }
            b'm' => mo = digits(v, &mut p, 2)?,
            b'd' | b'e' => { if v.get(p) == Some(&b' ') { p += 1 } d = digits(v, &mut p, 2)? }
            b'H' | b'I' => h = digits(v, &mut p, 2)?, b'M' => mi = digits(v, &mut p, 2)?, b'S' => s = digits(v, &mut p, 2)?,
            b'p' => { let x = v.get(p..p + 2)?; pm = Some(if x.eq_ignore_ascii_case(b"AM") { false } else if x.eq_ignore_ascii_case(b"PM") { true } else { return None }); p += 2 }
            b'b' | b'B' => mo = name(&mut p, &MONTHS)? + 1, b'a' | b'A' => { name(&mut p, &DAYS)?; }
            b's' => abs = Some(digits(v, &mut p, 18)?),
            b'z' | b'Z' => { let n = v[p..].iter().take_while(|c| matches!(c, b'+' | b'-' | b':' | b'Z' | b'z' | b'0'..=b'9' | b'U' | b'T' | b'C')).count(); let z = std::str::from_utf8(&v[p..p + n]).ok()?; off = if matches!(z, "UTC" | "Z" | "z") { 0 } else { zone_offset(z)? }; p += n }
            c @ (b'N' | b'Q' | b'3' | b'6' | b'9') => {
                if c.is_ascii_digit() { i += 1; if !matches!(f.get(i), Some(b'N' | b'Q')) { return None } }
                let a = p;
                while v.get(p).is_some_and(|c| c.is_ascii_digit()) { p += 1 }
                if a == p { return None }
                ms = (0..3).fold(0, |x, k| x * 10 + v[a..p].get(k).map_or(0, |c| (c - b'0') as i64));
            }
            b'%' => { if v.get(p) != Some(&b'%') { return None } p += 1 }
            _ => return None,
        }
        i += 1;
    }
    if let Some(a) = abs { return a.checked_mul(1000)?.checked_add(ms) }
    if let Some(pm) = pm { if !(1..=12).contains(&h) { return None } h = h % 12 + if pm { 12 } else { 0 } }
    if !(1..=12).contains(&mo) || h > 23 || mi > 59 || s > 60 || d < 1 || civil(days(y, mo, d)) != (y, mo, d) { return None }
    // As in SPL, text behind the pattern is ignored.
    Some(days(y, mo, d) * 86_400_000 + h * 3_600_000 + mi * 60_000 + s * 1000 + ms - off)
}

// ---------------------------------------------------------------- parser

#[derive(Clone, Debug, PartialEq)]
enum T { Word(String), Str(String), Quoted(String), Op(Op), Sym(char) }
fn lex(s: &str) -> R<Vec<T>> {
    let (b, mut i, mut t) = (s.as_bytes(), 0, vec![]);
    let wordy = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'@' | b':' | b'$' | b'#' | b'{' | b'}') || c >= 0x80;
    while i < b.len() {
        let two = b.get(i + 1) == Some(&b'=');
        match b[i] {
            c if c.is_ascii_whitespace() => i += 1,
            b'"' => t.push(T::Str(quoted(s, &mut i, '"')?)),
            b'\'' => t.push(T::Quoted(quoted(s, &mut i, '\'')?)),
            b'=' => { t.push(T::Op(Op::Eq)); i += 1 + two as usize }
            b'!' if two => { t.push(T::Op(Op::Ne)); i += 2 }
            b'<' => { t.push(T::Op(if two { Op::Le } else { Op::Lt })); i += 1 + two as usize }
            b'>' => { t.push(T::Op(if two { Op::Ge } else { Op::Gt })); i += 1 + two as usize }
            c @ (b'(' | b')' | b',' | b'+' | b'-' | b'*' | b'/' | b'%' | b'.') => { t.push(T::Sym(c as char)); i += 1 }
            c if wordy(c) => {
                let a = i;
                // A dot between two word characters belongs to the name, as in `net.port`; otherwise it joins texts.
                while i < b.len() && (wordy(b[i]) || b[i] == b'.' && b.get(i + 1).is_some_and(|&c| wordy(c))
                    // 1e-5
                    || matches!(b[i], b'+' | b'-') && b[a].is_ascii_digit() && matches!(b[i - 1], b'e' | b'E') && !s[a..i].starts_with("0x") && b.get(i + 1).is_some_and(|c| c.is_ascii_digit())) { i += 1 }
                t.push(T::Word(s[a..i].into()));
            }
            _ => return Err(format!("unexpected `{}`", s[i..].chars().next().unwrap())),
        }
    }
    Ok(t)
}
/// Text between double quotes: `\"` and `\\` are resolved, any other backslash stays, as regular expressions need it.
pub fn unquote(s: &str) -> Vec<u8> {
    let (mut o, mut it) = (String::new(), s.chars().peekable());
    while let Some(c) = it.next() { if c == '\\' && matches!(it.peek(), Some('"' | '\\')) { o.push(it.next().unwrap()) } else { o.push(c) } }
    o.into_bytes()
}
/// `s/pattern/replacement/`, optionally with `g`. The character behind the `s` is the separator.
pub fn sed(of: Box<E>, s: &str) -> R<E> {
    let bad = || format!("rex: `{s}` is not of the form s/pattern/replacement/ or s/pattern/replacement/g");
    let sep = s.strip_prefix('s').and_then(|r| r.chars().next()).filter(|c| c.is_ascii_punctuation() && *c != '\\').ok_or_else(bad)?;
    let (mut v, mut esc) = (vec![String::new()], false);
    for c in s[1 + sep.len_utf8()..].chars() {
        if esc { if c != sep { v.last_mut().unwrap().push('\\') } v.last_mut().unwrap().push(c); esc = false }
        else if c == '\\' { esc = true } else if c == sep { v.push(String::new()) } else { v.last_mut().unwrap().push(c) }
    }
    if v.len() != 3 || esc || !matches!(&v[2][..], "" | "g") { return Err(bad()) }
    Ok(E::Subst(of, regex(&v[0])?, replacement(v[1].as_bytes()), v[2] == "g"))
}
struct P<'a> { t: Vec<T>, i: usize, now: i64, tz: i64, name: &'a str }
/// `name = expression, ...` for eval.
pub fn assignments(s: &str, now: i64, tz: i64) -> R<Vec<(String, E)>> {
    let mut p = P { t: lex(s)?, i: 0, now, tz, name: "eval" };
    let mut v = vec![];
    loop {
        let n = match p.t.get(p.i).cloned() { Some(T::Word(w)) => w, Some(T::Str(w) | T::Quoted(w)) => plain_text(&w), _ => return p.err("a field name") };
        if n == "_raw" || n == "_pos" { return Err(format!("eval: `{n}` cannot be changed")) }
        p.i += 1;
        if p.t.get(p.i) != Some(&T::Op(Op::Eq)) { return p.err("`=`") }
        p.i += 1;
        let e = p.or(0)?;
        if e.cond() { return Err(format!("eval: a condition is not a value; write for example {n} = if(..., 1, 0)")) }
        v.push((n, e));
        if p.i == p.t.len() { return Ok(v) }
        if !p.sym(',') { return p.err("an operator, `,` or the end") }
    }
}
/// A condition for `where`, or any expression.
pub fn expression(s: &str, now: i64, tz: i64, name: &str, cond: bool) -> R<E> {
    let mut p = P { t: lex(s)?, i: 0, now, tz, name };
    let e = p.or(0)?;
    if p.i < p.t.len() { return p.err("an operator or the end") }
    if cond && !e.cond() { return Err(format!("{name}: expected a condition such as bytes > 1000")) }
    Ok(e)
}
pub fn regex(p: &str) -> R<Arc<Regex>> {
    regex::bytes::RegexBuilder::new(p).size_limit(4 << 20).build().map(Arc::new).map_err(|e| format!("bad regular expression: {}", e.to_string().lines().last().unwrap_or("").trim_start_matches("error: ")))
}
fn like(p: &[u8]) -> Glob {
    let (mut g, mut cur) = (vec![], vec![]);
    for &c in p { if matches!(c, b'%' | b'_') { if !cur.is_empty() { g.push(G::Lit(std::mem::take(&mut cur))) } g.push(if c == b'%' { G::Any } else { G::One }) } else { cur.push(c) } }
    if !cur.is_empty() { g.push(G::Lit(cur)) }
    g.dedup_by(|a, b| *a == G::Any && *b == G::Any);
    Glob::new(g)
}
/// `\1` in a replacement means group 1; `$` has no meaning.
pub fn replacement(s: &[u8]) -> Vec<u8> {
    let (mut o, mut i) = (vec![], 0);
    while i < s.len() {
        match (s[i], s.get(i + 1)) { (b'\\', Some(c)) if c.is_ascii_digit() => { o.extend(b"${"); o.push(*c); o.push(b'}'); i += 2 } (b'$', _) => { o.extend(b"$$"); i += 1 } (c, _) => { o.push(c); i += 1 } }
    }
    o
}
impl P<'_> {
    fn err<X>(&self, want: &str) -> R<X> {
        let got = match self.t.get(self.i) { None => "the end".into(), Some(T::Word(w) | T::Str(w) | T::Quoted(w)) => format!("`{w}`"), Some(T::Sym(c)) => format!("`{c}`"), Some(T::Op(o)) => format!("`{}`", match o { Op::Eq => "=", Op::Ne => "!=", Op::Lt => "<", Op::Le => "<=", Op::Gt => ">", Op::Ge => ">=" }) };
        Err(format!("{}: expected {want}, found {got}", self.name))
    }
    fn sym(&mut self, c: char) -> bool { let y = self.t.get(self.i) == Some(&T::Sym(c)); self.i += y as usize; y }
    fn word(&mut self, w: &str) -> bool { let y = matches!(self.t.get(self.i), Some(T::Word(x)) if x.eq_ignore_ascii_case(w)); self.i += y as usize; y }
    fn need(&self, e: E, cond: bool) -> R<E> {
        if e.cond() == cond { return Ok(e) }
        Err(format!("{}: {}", self.name, if cond { "expected a condition, found a value" } else { "expected a value, found a condition; use if(condition, value, other)" }))
    }
    fn or(&mut self, depth: usize) -> R<E> {
        if depth > 100 { return Err("the expression is nested too deeply".into()) }
        let mut v = vec![self.and(depth)?];
        while self.word("OR") { if v.len() == 1 { let x = v.pop().unwrap(); v.push(self.need(x, true)?) } let e = self.and(depth)?; v.push(self.need(e, true)?) }
        Ok(if v.len() == 1 { v.pop().unwrap() } else { E::Or(v) })
    }
    fn and(&mut self, depth: usize) -> R<E> {
        let mut v = vec![self.not(depth)?];
        while self.word("AND") { if v.len() == 1 { let x = v.pop().unwrap(); v.push(self.need(x, true)?) } let e = self.not(depth)?; v.push(self.need(e, true)?) }
        Ok(if v.len() == 1 { v.pop().unwrap() } else { E::And(v) })
    }
    fn not(&mut self, depth: usize) -> R<E> {
        if depth > 100 { return Err("the expression is nested too deeply".into()) }
        if self.word("NOT") { let e = self.not(depth + 1)?; return Ok(E::Not(self.need(e, true)?.into())) }
        let a = self.sum(depth)?;
        if let Some(T::Op(op)) = self.t.get(self.i).cloned() {
            self.i += 1;
            let b = self.sum(depth)?;
            let (a, b) = (self.need(a, false)?, self.need(b, false)?);
            // A text next to `_time` is a time.
            let time = |e: &E, o: &E| -> R<Option<E>> { if let (E::Field(f, _), E::Lit(V::Str(s))) = (o, e) { if f == "_time" { return Ok(Some(E::Lit(V::Time(moment(&String::from_utf8_lossy(s), self.now, self.tz)?)))) } } Ok(None) };
            let (x, y) = (time(&a, &b)?, time(&b, &a)?);
            return Ok(E::Cmp(op, x.unwrap_or(a).into(), y.unwrap_or(b).into()));
        }
        let at = self.i;
        let not = self.word("NOT");
        if self.word("LIKE") { let a = self.need(a, false)?; let p = self.pattern("LIKE")?; let e = E::Glob(a.into(), like(&p)); return Ok(if not { E::Not(e.into()) } else { e }) }
        if self.word("IN") {
            if !self.sym('(') { return self.err("`(`") }
            let mut v = vec![self.need(a, false)?];
            loop { let e = self.sum(depth + 1)?; v.push(self.need(e, false)?); if self.sym(')') { break } if !self.sym(',') { return self.err("`,` or `)`") } }
            let e = E::Call(F::In, v, 0);
            return Ok(if not { E::Not(e.into()) } else { e });
        }
        self.i = at;
        Ok(a)
    }
    fn pattern(&mut self, f: &str) -> R<Vec<u8>> { if let Some(T::Str(p)) = self.t.get(self.i).cloned() { self.i += 1; Ok(unquote(&p)) } else { self.err(&format!("a pattern in double quotes behind {f}")) } }
    fn sum(&mut self, depth: usize) -> R<E> { self.chain(depth, &['+', '-', '.'], |p, d| p.chain(d, &['*', '/', '%'], |p, d| p.unary(d))) }
    fn chain(&mut self, depth: usize, ops: &[char], next: impl Fn(&mut Self, usize) -> R<E>) -> R<E> {
        let mut a = next(self, depth)?;
        while let Some(&op) = ops.iter().find(|&&c| self.t.get(self.i) == Some(&T::Sym(c))) {
            self.i += 1;
            let b = next(self, depth)?;
            a = E::Bin(op, self.need(a, false)?.into(), self.need(b, false)?.into());
        }
        Ok(a)
    }
    fn unary(&mut self, depth: usize) -> R<E> {
        if depth > 100 { return Err("the expression is nested too deeply".into()) }
        if self.sym('+') { return self.unary(depth + 1) }
        if self.sym('-') {
            let e = self.unary(depth + 1)?;
            return Ok(match self.need(e, false)? { E::Lit(V::Num(n)) => E::Lit(arith('-', Num::I(0), n)), e => E::Neg(e.into()) });
        }
        if self.sym('(') { let e = self.or(depth + 1)?; return if self.sym(')') { Ok(e) } else { self.err("`)`") } }
        match self.t.get(self.i).cloned() {
            Some(T::Str(s)) => { self.i += 1; Ok(E::Lit(V::Str(unquote(&s)))) }
            Some(T::Quoted(s)) => { self.i += 1; Ok(E::Field(plain_text(&s), 0)) }
            Some(T::Word(w)) => {
                self.i += 1;
                if self.sym('(') { return self.call(&w, depth) }
                if let Some(n) = Num::parse(w.as_bytes()) { return Ok(E::Lit(V::Num(n))) }
                if w.as_bytes()[0].is_ascii_digit() && parse_int(w.as_bytes()).is_none() && parse_when(w.as_bytes()).is_none() && !w.bytes().any(|c| c.is_ascii_alphabetic()) { return Err(format!("{}: `{w}` is not a number", self.name)) }
                if ["AND", "OR", "NOT", "IN", "LIKE"].contains(&&w.to_ascii_uppercase()[..]) { self.i -= 1; return self.err("a value") }
                Ok(E::Field(w, 0))
            }
            _ => self.err("a field, a number, a text in double quotes or a function"),
        }
    }
    fn call(&mut self, name: &str, depth: usize) -> R<E> {
        let low = name.to_ascii_lowercase();
        let Some(&(_, f, least, most)) = FUNCS.iter().find(|x| x.0 == low) else {
            let mut v: Vec<&str> = FUNCS.iter().map(|x| x.0).collect();
            v.sort_unstable();
            return Err(format!("{}: unknown function `{name}`; available: {}", self.name, v.join(", ")));
        };
        let mut a = vec![];
        if !self.sym(')') { loop { a.push(self.or(depth + 1)?); if self.sym(')') { break } if !self.sym(',') { return self.err("an operator, `,` or `)`") } } }
        if a.len() < least || a.len() > most { return Err(format!("{}: {low} takes {} arguments, not {}", self.name, if least == most { least.to_string() } else if most == 1000 { format!("at least {least}") } else { format!("{least} to {most}") }, a.len())) }
        match &low[..] { "null" => return Ok(E::Null), "true" => return Ok(E::Bool(true)), "false" => return Ok(E::Bool(false)), "now" | "time" => return Ok(E::Lit(V::Num(Num::exact(self.now as i128 * (NANO / 1000))))), _ => {} }
        if f == F::Case && a.len() % 2 == 1 { return Err(format!("{}: case takes pairs of a condition and a value", self.name)) }
        let n = a.len();
        let mut a = a.into_iter().enumerate().map(|(i, e)| self.need(e, f == F::If && i == 0 || f == F::Case && i % 2 == 0)).collect::<R<Vec<E>>>()?;
        let lit = |i: usize, a: &[E]| if let E::Lit(V::Str(s)) = &a[i] { Ok(s.clone()) } else { Err(format!("{}: argument {} of {low} must be a text in double quotes", self.name, i + 1)) };
        Ok(match f {
            F::Like => { let p = lit(1, &a)?; E::Glob(a.swap_remove(0).into(), like(&p)) }
            F::Match => { let p = lit(1, &a)?; E::Regex(a.swap_remove(0).into(), regex(&String::from_utf8_lossy(&p))?) }
            F::Cidr => {
                let p = lit(0, &a)?;
                let nets = p.split(|&c| c == b',').map(|p| Net::parse(p.trim_ascii()).ok_or(format!("{}: `{}` is not a network such as 10.0.0.0/8", self.name, String::from_utf8_lossy(p)))).collect::<R<Vec<_>>>()?;
                E::Net(a.swap_remove(1).into(), nets)
            }
            F::Replace => { let (p, w) = (lit(1, &a)?, lit(2, &a)?); E::Subst(a.swap_remove(0).into(), regex(&String::from_utf8_lossy(&p))?, replacement(&w), true) }
            F::Strftime | F::Strptime | F::Split => { lit(1, &a)?; E::Call(f, a, self.tz) }
            F::Relative => { moment(&String::from_utf8_lossy(&lit(1, &a)?), self.now, self.tz)?; E::Call(f, a, self.tz) }
            F::ToString if n == 2 && !matches!(&lit(1, &a)?[..], b"hex" | b"commas" | b"duration") => return Err(format!("{}: tostring knows \"hex\", \"commas\" and \"duration\"", self.name)),
            _ => E::Call(f, a, self.tz),
        })
    }
}
/// What a field gets: `_time` holds a time, everything else a settled value.
pub fn assign(name: &str, v: V) -> V { if name == "_time" { millis(&v).map_or(V::Null, V::Time) } else { settle(v) } }
