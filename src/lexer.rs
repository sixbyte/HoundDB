//! Splits a log line into a skeleton (fixed structure) and variable tokens.
//! No log-format configuration: only quoting, delimiters and ISO-8601 timestamps are known.

pub const HOLE: u8 = 1;

const fn table(d: &[u8]) -> [bool; 256] {
    let mut t = [false; 256];
    let mut i = 0;
    while i < d.len() {
        t[d[i] as usize] = true;
        i += 1;
    }
    t
}
static DELIM: [bool; 256] = table(b" \t,{}[]():=/?&;|<>\"");
static EDGE: [bool; 256] = table(b" \t,{}[]():=/?&;|<>\"\\");
pub fn is_delim(c: u8) -> bool { DELIM[c as usize] }
/// The delimiter-free pieces of a value. These are the units of search.
pub fn pieces(v: &[u8]) -> impl Iterator<Item = &[u8]> { v.split(|&c| DELIM[c as usize]).filter(|p| !p.is_empty()) }
/// Words end at delimiters and at backslashes: `C:\Windows\cmd.exe`, and JSON text such as `C:\\Windows` or `one\ntwo`.
/// The backslash is no delimiter for the lexer, so it does not change how lines are stored.
pub fn is_edge(c: u8) -> bool { EDGE[c as usize] }
/// Length of the rest of a JSON escape that stands at `i`, behind its backslash: `n`, `r`, `t` or `u00XX` (ASCII).
/// In a log that is not JSON this may be the start of a word (`C:\new`), so it never replaces the word itself.
fn escape(v: &[u8], i: usize) -> usize {
    let n = match v[i..] {
        [b'n' | b'r' | b't', ..] => 1,
        [b'u', b'0', b'0', b'0'..=b'7', x, ..] if x.is_ascii_hexdigit() => 5,
        _ => return 0,
    };
    // `\\n` is an escaped backslash and the letter n.
    if v[..i].iter().rev().take_while(|&&c| c == b'\\').count() % 2 == 1 { n } else { 0 }
}
/// Can a word start at `i`?
pub fn opens(v: &[u8], i: usize) -> bool { i == 0 || is_edge(v[i - 1]) || escape(v, i - 1) == 1 || (i >= 5 && escape(v, i - 5) == 5) }
/// Can a word end before `i`?
pub fn closes(v: &[u8], i: usize) -> bool { i == v.len() || is_edge(v[i]) }
/// Every text without edges inside that `holds` finds in `v`, as (start, end). These are the entries of the map.
pub fn words(v: &[u8], mut f: impl FnMut(usize, usize)) {
    let mut s = 0;
    while s < v.len() {
        let e = v[s..].iter().position(|&c| EDGE[c as usize]).map_or(v.len(), |n| s + n);
        if e > s {
            f(s, e);
            let n = if s > 0 && v[s - 1] == b'\\' { escape(v, s) } else { 0 };
            if n > 0 && s + n < e { f(s + n, e) }
        }
        s = e + 1;
    }
}
/// A text to look for, prepared once: that takes longer than searching a short value.
pub struct Term { text: Vec<u8>, first: bool, last: bool, find: memchr::memmem::Finder<'static> }
impl Term {
    pub fn new(t: &[u8]) -> Term { Term { text: t.to_vec(), first: t.first().is_some_and(|&c| is_edge(c)), last: t.last().is_some_and(|&c| is_edge(c)), find: memchr::memmem::Finder::new(t).into_owned() } }
    /// Where the text occurs, as a word or not. Occurrences do not overlap.
    pub fn places<'a>(&'a self, v: &'a [u8]) -> impl Iterator<Item = usize> + 'a { self.find.find_iter(v) }
    pub fn find(&self, v: &[u8]) -> Option<usize> { self.find.find(v) }
    /// Does it occur in `v` as a word or a sequence of words? An empty text is nowhere.
    pub fn within(&self, v: &[u8]) -> bool {
        if self.text.is_empty() || v.len() < self.text.len() { return false }
        let mut from = 0;
        // Occurrences may overlap, and only a later one may be a word.
        while let Some(i) = self.find.find(&v[from..]) {
            let i = from + i;
            if (self.first || opens(v, i)) && (self.last || closes(v, i + self.text.len())) { return true }
            from = i + 1;
        }
        false
    }
}
/// `Term::within` for a single use.
pub fn holds(v: &[u8], t: &[u8]) -> bool { Term::new(t).within(v) }
/// Lines with this many tabs are tab-separated: fields may contain spaces and quotes.
const TABS: usize = 4;
fn tabbed(l: &[u8]) -> bool { memchr::memchr_iter(b'\t', l).take(TABS).count() == TABS }

/// A skeleton split at its holes, ready for `lex_as`.
pub struct Shape { lits: Vec<Vec<u8>>, tabs: bool }
impl Shape { pub fn new(skel: &[u8]) -> Shape { Shape { lits: skel.split(|&c| c == HOLE).map(|x| x.to_vec()).collect(), tabs: tabbed(skel) } } }

#[derive(PartialEq, Clone, Copy)]
pub enum Lexed {
    /// Cannot be represented: store the line raw.
    Raw,
    /// Valid, but contains an unpaired quote, so the skeleton must not drive `lex_as`.
    Odd,
    Clean,
}

/// The next `"` from `i` on that no backslash precedes, or a place behind the end.
#[inline]
fn quote(l: &[u8], mut i: usize) -> usize {
    const ONES: u64 = u64::MAX / 255;
    // Eight bytes at a time: is one of them the byte `c`?
    let has = |w: u64, c: u8| { let x = w ^ (ONES * c as u64); x.wrapping_sub(ONES) & !x & (ONES << 7) };
    while i < l.len() {
        if let Some(w) = l.get(i..i + 8) {
            let w = u64::from_le_bytes(w.try_into().unwrap());
            // The lowest hit is exact, only those above it may be wrong.
            let m = has(w, b'"') | has(w, b'\\');
            if m == 0 { i += 8; continue }
            i += m.trailing_zeros() as usize / 8;
        }
        match l[i] { b'"' => return i, b'\\' => i += 2, _ => i += 1 }
    }
    i
}

/// Appends the skeleton to `skel` and token ranges (relative to `line`) to `toks`.
/// Quoted strings followed by ':' are treated as keys and belong to the skeleton.
#[inline]
pub fn lex(line: &[u8], skel: &mut Vec<u8>, toks: &mut Vec<(u32, u32)>) -> Lexed {
    let mut out = Lexed::Clean;
    let n = line.len();
    let mut i = 0;
    if tabbed(line) {
        for f in line.split(|&c| c == b'\t') {
            if i > 0 { skel.push(b'\t') }
            skel.push(HOLE);
            toks.push((i as u32, (i + f.len()) as u32));
            i += f.len() + 1;
        }
        return out;
    }
    while i < n {
        let c = line[i];
        if c == HOLE {
            return Lexed::Raw;
        }
        if c == b'"' {
            let j = quote(line, i + 1);
            if j >= n {
                out = Lexed::Odd;
                skel.push(c);
                i += 1;
                continue;
            }
            if j + 1 < n && line[j + 1] == b':' {
                if memchr::memchr(HOLE, &line[i..=j]).is_some() {
                    return Lexed::Raw;
                }
                skel.extend_from_slice(&line[i..=j]);
            } else {
                skel.extend_from_slice(&[b'"', HOLE, b'"']);
                toks.push((i as u32 + 1, j as u32));
            }
            i = j + 1;
        } else if DELIM[c as usize] {
            skel.push(c);
            i += 1;
        } else {
            let s = i;
            if n - i >= 24 && line[i + 23] == b'Z' && parse_time(&line[i..i + 24]).is_some() {
                i += 24;
            } else {
                while i < n && !DELIM[line[i] as usize] {
                    i += 1;
                }
            }
            skel.push(HOLE);
            toks.push((s as u32, i as u32));
        }
    }
    out
}

/// Like `lex`, for lines that contain the byte used to mark holes as well. It is then taken for another
/// control character, so that such a line is stored raw but can still be searched.
pub fn lex_any(line: &[u8], skel: &mut Vec<u8>, toks: &mut Vec<(u32, u32)>) {
    if memchr::memchr(HOLE, line).is_none() { lex(line, skel, toks); return }
    let l: Vec<u8> = line.iter().map(|&c| if c == HOLE { HOLE + 1 } else { c }).collect();
    lex(&l, skel, toks);
}

/// Fast path: check a line against a known clean skeleton instead of building a new one.
/// Accepts only lines for which `lex` would return the same skeleton and tokens.
#[inline]
pub fn lex_as(line: &[u8], shape: &Shape, toks: &mut Vec<(u32, u32)>) -> bool {
    let n = line.len();
    if shape.tabs != tabbed(line) {
        return false;
    }
    let lits = &shape.lits;
    let mut i = 0;
    for (k, l) in lits.iter().enumerate() {
        if n - i < l.len() || &line[i..i + l.len()] != &l[..] {
            return false;
        }
        i += l.len();
        let Some(next) = lits.get(k + 1) else { break };
        let s = i;
        if shape.tabs {
            i = memchr::memchr(b'\t', &line[i..]).map_or(n, |x| i + x);
        } else if l.last() == Some(&b'"') && next.first() == Some(&b'"') {
            i = quote(line, i);
            if i >= n {
                return false;
            }
        } else {
            if n - i >= 24 && line[i + 23] == b'Z' && parse_time(&line[i..i + 24]).is_some() {
                i += 24;
            } else {
                while i < n && !DELIM[line[i] as usize] {
                    i += 1;
                }
            }
            // An empty or HOLE-led token would have been lexed differently.
            if i == s || line[s] == HOLE {
                return false;
            }
        }
        toks.push((s as u32, i as u32));
    }
    i == n
}

fn num(b: &[u8]) -> Option<i64> {
    let mut v = 0i64;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (c - b'0') as i64;
    }
    Some(v)
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` to epoch milliseconds, only if it round-trips exactly.
pub fn parse_time(b: &[u8]) -> Option<i64> {
    if b.len() != 24 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' || b[19] != b'.' || b[23] != b'Z' {
        return None;
    }
    let (y, m, d) = (num(&b[0..4])?, num(&b[5..7])?, num(&b[8..10])?);
    let (h, mi, s, ms) = (num(&b[11..13])?, num(&b[14..16])?, num(&b[17..19])?, num(&b[20..23])?);
    // Exact month lengths guarantee that the value round-trips.
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let dim = [31, 28 + leap as i64, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if !(1..=12).contains(&m) || d < 1 || d > dim[m as usize - 1] || h > 23 || mi > 59 || s > 59 {
        return None;
    }
    let yy = if m <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some((((days * 24 + h) * 60 + mi) * 60 + s) * 1000 + ms)
}

fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

pub fn write_time(ms: i64, out: &mut Vec<u8>) {
    let (y, m, d) = civil(ms.div_euclid(86_400_000));
    let r = ms.rem_euclid(86_400_000);
    let mut b = *b"0000-00-00T00:00:00.000Z";
    let mut put = |at: usize, len: usize, mut v: i64| {
        for k in (0..len).rev() {
            b[at + k] = b'0' + (v % 10) as u8;
            v /= 10;
        }
    };
    put(0, 4, y);
    put(5, 2, m);
    put(8, 2, d);
    put(11, 2, r / 3_600_000);
    put(14, 2, r / 60_000 % 60);
    put(17, 2, r / 1000 % 60);
    put(20, 3, r % 1000);
    out.extend_from_slice(&b);
}

#[cfg(test)]
mod tests {
    #[test]
    fn quotes_are_found_like_one_byte_at_a_time() {
        let mut x = 1u64;
        for _ in 0..200_000 {
            let mut next = |n: u64| { x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (x >> 33) % n };
            let l: Vec<u8> = (0..next(40)).map(|_| b"\"\\#]!\x01\x80\xa2\xdcabcdefgh"[next(17) as usize]).collect();
            let from = next(4) as usize;
            let mut i = from;
            while i < l.len() && l[i] != b'"' { i += if l[i] == b'\\' { 2 } else { 1 } }
            assert_eq!(super::quote(&l, from), i, "{l:?}");
        }
    }
}
