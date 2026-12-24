//! Which part of a line belongs to which field. Decided once per line skeleton, at search time:
//! changing a definition never requires ingesting again.
use crate::{codec::parse_dec, lexer::{is_delim, parse_time, HOLE}};

/// Version of the built-in rule that finds the time of a line. Cells store the range of their times,
/// so any change to `time_hole` or `parse_when` needs a new number; older ranges are then ignored.
pub const TIME_RULE: u64 = 1;
const TIME_KEYS: [&str; 10] = ["time", "timestamp", "@timestamp", "_time", "ts", "eventTime", "CreationTime", "TimeGenerated", "TimeCreated", "datetime"];

/// Whether the time ranges of the cells also hold for a reader that takes the time from the first of `keys` that a JSON
/// line has. Otherwise a line may have another time for it than it has here.
pub fn same_time<S: AsRef<str>>(keys: &[S]) -> bool { !keys.is_empty() && keys.len() <= TIME_KEYS.len() && keys.iter().zip(TIME_KEYS).all(|(a, b)| a.as_ref() == b) }

#[derive(Clone, Debug, PartialEq)]
pub enum Piece { Lit(Vec<u8>), Hole(usize) }
/// Where the value of a field comes from.
#[derive(Clone, Debug)]
pub enum Spec {
    /// The pieces, joined. `json`: how to read a single hole that holds a JSON value.
    Pieces(Vec<Piece>, Json),
    /// Part `name` of another field's value, cut out by the definitions for that field.
    Part(Box<Spec>, String, String),
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Json { No, String, Scalar }

// ---------------------------------------------------------------- JSON

/// Scalar members of the first JSON object in a skeleton: name, hole, is it a string?
/// Members of nested objects are named `outer.inner`. Arrays are skipped.
fn members(skel: &[u8]) -> Vec<(Vec<u8>, usize, bool)> {
    struct P<'a> { s: &'a [u8], i: usize, holes: usize, out: Vec<(Vec<u8>, usize, bool)> }
    impl P<'_> {
        fn peek(&self) -> u8 { self.s.get(self.i).copied().unwrap_or(0) }
        fn bump(&mut self) { self.holes += (self.peek() == HOLE) as usize; self.i += 1 }
        fn space(&mut self) { while matches!(self.peek(), b' ' | b'\t') { self.i += 1 } }
        fn string(&mut self) -> Option<Vec<u8>> {
            if self.peek() != b'"' { return None }
            self.i += 1;
            let a = self.i;
            while self.i < self.s.len() && self.peek() != b'"' { if self.peek() == b'\\' { self.i += 1 } self.bump() }
            let v = self.s.get(a..self.i)?.to_vec();
            self.i += 1;
            (self.i <= self.s.len()).then_some(v)
        }
        /// None: not JSON from here on. What was found before still counts.
        fn object(&mut self, path: &[u8], depth: usize) -> Option<()> {
            self.i += 1;
            self.space();
            if self.peek() == b'}' { self.i += 1; return Some(()) }
            loop {
                self.space();
                let k = self.string()?;
                self.space();
                if self.peek() != b':' { return None }
                self.i += 1;
                self.space();
                let mut name = path.to_vec();
                if !path.is_empty() { name.push(b'.') }
                name.extend(unescape(&k).unwrap_or(k));
                match self.peek() {
                    b'"' => {
                        let h = self.holes;
                        if self.string()? == [HOLE] { self.out.push((name, h, true)) }
                    }
                    HOLE => { let h = self.holes; self.bump(); if matches!(self.peek(), b',' | b'}' | b' ' | b'\t') { self.out.push((name, h, false)) } }
                    b'{' if depth < 32 => self.object(&name, depth + 1)?,
                    b'[' => self.array()?,
                    _ => return None,
                }
                self.space();
                match self.peek() { b',' => self.i += 1, b'}' => { self.i += 1; return Some(()) } _ => return None }
            }
        }
        fn array(&mut self) -> Option<()> {
            let mut open = 0;
            while self.i < self.s.len() {
                match self.peek() {
                    b'"' => { self.string()?; continue }
                    b'[' | b'{' => open += 1,
                    b']' | b'}' => open -= 1,
                    _ => {}
                }
                self.bump();
                if open == 0 { return Some(()) }
            }
            None
        }
    }
    let Some(at) = memchr::memmem::find(skel, b"{\"") else { return vec![] };
    let mut p = P { s: skel, i: at, holes: holes(&skel[..at]), out: vec![] };
    p.object(b"", 0);
    p.out
}
fn holes(s: &[u8]) -> usize { memchr::memchr_iter(HOLE, s).count() }

/// JSON string escapes resolved. None: there are none, or they are not valid.
pub fn unescape(v: &[u8]) -> Option<Vec<u8>> {
    memchr::memchr(b'\\', v)?;
    let (mut o, mut i) = (Vec::with_capacity(v.len()), 0);
    let hex = |at: usize| v.get(at..at + 4).filter(|h| h.iter().all(|c| c.is_ascii_hexdigit())).and_then(|h| u32::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
    while i < v.len() {
        if v[i] != b'\\' { o.push(v[i]); i += 1; continue }
        i += 2;
        o.push(match v.get(i - 1)? {
            b'n' => b'\n', b't' => b'\t', b'r' => b'\r', b'b' => 8, b'f' => 12,
            &c @ (b'"' | b'\\' | b'/') => c,
            b'u' => {
                let mut c = hex(i)?;
                i += 4;
                if (0xD800..0xDC00).contains(&c) && v.get(i..i + 2) == Some(b"\\u") {
                    if let Some(l) = hex(i + 2).filter(|l| (0xDC00..0xE000).contains(l)) { c = 0x10000 + ((c - 0xD800) << 10) + (l - 0xDC00); i += 6 }
                }
                o.extend_from_slice(char::from_u32(c).unwrap_or('\u{FFFD}').encode_utf8(&mut [0; 4]).as_bytes());
                continue;
            }
            _ => return None,
        });
    }
    Some(o)
}

// ---------------------------------------------------------------- time

/// The hole that holds the time of a line, by the built-in rule: a well-known JSON key,
/// otherwise the first value of the line.
pub struct TimeHole { pub hole: usize, key: bool }
impl TimeHole {
    pub fn parse(&self, v: &[u8]) -> Option<i64> {
        if let Some(t) = parse_time(v) { return Some(t) }
        if self.key { unescape(v).map_or_else(|| parse_when(v), |v| parse_when(&v)) } else if v.contains(&b'-') || parse_dec(v).is_some() { parse_when(v) } else { None }
    }
}
pub fn time_hole(skel: &[u8]) -> Option<TimeHole> {
    let m = members(skel);
    TIME_KEYS.iter().find_map(|k| m.iter().find(|x| x.0 == k.as_bytes())).map(|x| TimeHole { hole: x.1, key: true }).or_else(|| skel.contains(&HOLE).then_some(TimeHole { hole: 0, key: false }))
}
/// ISO 8601 (UTC unless it has an offset) or Unix time in s, ms, us or ns, as milliseconds.
pub fn parse_when(v: &[u8]) -> Option<i64> {
    if let Some(t) = parse_time(v) { return Some(t) }
    let s = std::str::from_utf8(v).ok()?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let millis = |f: &str| { let mut b = [b'0'; 3]; f.bytes().take(3).enumerate().for_each(|(i, c)| b[i] = c); std::str::from_utf8(&b).unwrap().parse::<i64>().unwrap() };
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if digits(int) && (frac.is_empty() && !s.contains('.') || digits(frac)) {
        let n: i64 = int.parse().ok()?;
        return match (int.len(), frac.is_empty()) { (10, _) => Some(n * 1000 + millis(frac)), (13, true) => Some(n), (16, true) => Some(n / 1000), (19, true) => Some(n / 1_000_000), _ => None };
    }
    if v.len() < 10 || !v.is_ascii() { return None }
    let (date, mut rest) = s.split_at(10);
    let (mut clock, mut ms, mut off) = ("00:00:00".to_string(), 0, 0);
    if !rest.is_empty() {
        if !matches!(rest.as_bytes()[0], b'T' | b't' | b' ') { return None }
        rest = &rest[1..];
        let z = rest.find(['Z', 'z', '+', '-']).unwrap_or(rest.len());
        let (c, zone) = rest.split_at(z);
        let (c, f) = match c.split_once(['.', ',']) { Some((c, f)) => (c, if digits(f) { f } else { return None }), None => (c, "") };
        clock = match c.len() { 5 => format!("{c}:00"), 8 => c.into(), _ => return None };
        ms = millis(f);
        off = match zone { "" | "Z" | "z" => 0, z => zone_offset(z)? };
    }
    Some(parse_time(format!("{date}T{clock}.000Z").as_bytes())? + ms - off)
}
/// `+09:00`, `+0900` or `+09` in milliseconds.
pub fn zone_offset(z: &str) -> Option<i64> {
    let (sign, d) = match z.as_bytes().first()? { b'+' => (1, &z[1..]), b'-' => (-1, &z[1..]), _ => return None };
    let d = d.replace(':', "");
    if !matches!(d.len(), 2 | 4) || !d.bytes().all(|c| c.is_ascii_digit()) { return None }
    let (h, m): (i64, i64) = (d[..2].parse().ok()?, d.get(2..).filter(|m| !m.is_empty()).map_or(Some(0), |m| m.parse().ok())?);
    (h < 24 && m < 60).then_some(sign * (h * 60 + m) * 60_000)
}

// ---------------------------------------------------------------- definitions

#[derive(Clone, Debug)]
enum T { Lit(Vec<u8>), Field { name: String, rest: bool } }
type Template = Vec<T>;

/// Definitions for logs that are not JSON, from a file like
/// ```text
/// line proxy = <time> <ip> <user> <method> <url> <status> "<ua>"
/// field url  = <scheme>://<host>/<path>
/// time = time
/// ```
/// `<name>` ends at the text that follows it in the template and never contains a blank outside quotes;
/// `<name*>` may. `<_>` is skipped. The first template that fits the whole line, or the whole value, is used.
#[derive(Clone, Default, Debug)]
pub struct Defs { lines: Vec<Template>, parts: Vec<(String, Template)>, pub time: Option<String> }
impl Defs {
    pub fn parse(text: &str) -> Result<Defs, String> {
        let mut d = Defs::default();
        for (n, l) in text.lines().enumerate() {
            let l = l.trim();
            if l.is_empty() || l.starts_with('#') { continue }
            (|| {
                let (head, body) = l.split_once('=').ok_or("expected `line <name> = ..`, `field <name> = ..` or `time = ..`")?;
                match head.split_whitespace().collect::<Vec<_>>()[..] {
                    ["time"] => d.time = Some(body.trim().into()),
                    ["line", _] => d.lines.push(template(body.trim(), true)?),
                    ["field", f] => d.parts.push((f.into(), template(body.trim(), false)?)),
                    _ => return Err("expected `line <name> = ..`, `field <name> = ..` or `time = ..`".into()),
                }
                Ok(())
            })().map_err(|e: String| format!("field definitions, line {}: {e}", n + 1))?;
        }
        Ok(d)
    }
    /// All fields of the lines with this skeleton. Definitions win over JSON keys, earlier members over later ones.
    pub fn resolve(&self, skel: &[u8]) -> Vec<(String, Spec)> {
        let mut out: Vec<(String, Spec)> = vec![];
        let add = |out: &mut Vec<(String, Spec)>, n: &str, s: Spec| if out.iter().all(|x| x.0 != n) { out.push((n.into(), s)) };
        let cut = |out: &mut Vec<(String, Spec)>, t: &Template, s: &[u8], first: usize| -> bool {
            let Some(v) = fit(t, s) else { return false };
            for (n, a, b) in v {
                let mut h = first + holes(&s[..a]);
                let mut p: Vec<Piece> = vec![];
                for &c in &s[a..b] {
                    if c == HOLE { p.push(Piece::Hole(h)); h += 1 } else if let Some(Piece::Lit(l)) = p.last_mut() { l.push(c) } else { p.push(Piece::Lit(vec![c])) }
                }
                add(out, n, Spec::Pieces(p, Json::No));
            }
            true
        };
        for t in &self.lines { if cut(&mut out, t, skel, 0) { break } }
        for (n, h, string) in members(skel) { add(&mut out, &String::from_utf8_lossy(&n), Spec::Pieces(vec![Piece::Hole(h)], if string { Json::String } else { Json::Scalar })) }
        let mut i = 0;
        while i < out.len() {
            let (n, s) = out[i].clone();
            i += 1;
            if self.parts.iter().all(|p| p.0 != n) { continue }
            match &s {
                Spec::Pieces(p, Json::No) if p.len() > 1 => {
                    // The structure is visible in the skeleton: no value has to be looked at.
                    let first = p.iter().find_map(|x| if let Piece::Hole(h) = x { Some(*h) } else { None }).unwrap_or(0);
                    let sk: Vec<u8> = p.iter().flat_map(|x| match x { Piece::Lit(l) => l.clone(), Piece::Hole(_) => vec![HOLE] }).collect();
                    for (_, t) in self.parts.iter().filter(|x| x.0 == n) { if cut(&mut out, t, &sk, first) { break } }
                }
                Spec::Part(..) => {}
                _ => for name in self.parts.iter().filter(|x| x.0 == n).flat_map(|x| &x.1).filter_map(|t| if let T::Field { name, .. } = t { Some(name) } else { None }).filter(|x| *x != "_") {
                    add(&mut out, name, Spec::Part(Box::new(s.clone()), n.clone(), name.clone()));
                },
            }
        }
        out
    }
    /// Part `name` of a value of field `of`.
    pub fn part<'a>(&self, of: &str, name: &str, v: &'a [u8]) -> Option<&'a [u8]> {
        self.parts.iter().filter(|x| x.0 == of).find_map(|x| fit(&x.1, v))?.into_iter().find(|x| x.0 == name).map(|x| &v[x.1..x.2])
    }
}
fn template(s: &str, line: bool) -> Result<Template, String> {
    let s = s.replace("\\t", "\t");
    let (mut t, mut r): (Template, &str) = (vec![], &s);
    while !r.is_empty() {
        let field = r.strip_prefix('<').and_then(|x| x.split_once('>')).filter(|x| { let n = x.0.strip_suffix('*').unwrap_or(x.0); !n.is_empty() && n.chars().all(|c| c.is_alphanumeric() || "_.-@".contains(c)) });
        if let Some((n, rest)) = field {
            if matches!(t.last(), Some(T::Field { .. })) { return Err("two fields need some text between them".into()) }
            t.push(T::Field { name: n.trim_end_matches('*').into(), rest: n.ends_with('*') });
            r = rest;
        } else {
            let c = r.chars().next().unwrap();
            if line && !(c.is_ascii() && is_delim(c as u8)) { return Err(format!("`{c}`: only blanks, tabs and the characters , {{ }} [ ] ( ) : = / ? & ; | < > \" can stand between fields")) }
            if !matches!(t.last(), Some(T::Lit(_))) { t.push(T::Lit(vec![])) }
            let Some(T::Lit(l)) = t.last_mut() else { unreachable!() };
            l.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            r = &r[c.len_utf8()..];
        }
    }
    if t.iter().any(|x| matches!(x, T::Field { .. })) { Ok(t) } else { Err("a template needs at least one <field>".into()) }
}
/// Ranges of the fields in `s`, if the template fits all of it.
fn fit<'t>(t: &'t Template, s: &[u8]) -> Option<Vec<(&'t str, usize, usize)>> {
    let (mut i, mut v) = (0, vec![]);
    for (k, x) in t.iter().enumerate() {
        match x {
            T::Lit(l) => { if !s[i..].starts_with(l) { return None } i += l.len() }
            T::Field { name, rest } => {
                let e = match t.get(k + 1) {
                    Some(T::Lit(l)) if k + 2 == t.len() && *rest => s[i..].len().checked_sub(l.len())? + i,
                    Some(T::Lit(l)) => i + memchr::memmem::find(&s[i..], l)?,
                    _ => s.len(),
                };
                if !rest && s[i..e].iter().any(|c| matches!(c, b' ' | b'\t')) { return None }
                if name != "_" { v.push((name.as_str(), i, e)) }
                i = e;
            }
        }
    }
    (i == s.len()).then_some(v)
}
