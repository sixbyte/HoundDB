//! Groups that do not fit into memory. Every thread writes its groups to a temporary file, divided by a hash
//! of the group. Afterwards each division is small enough to be merged in memory, one per thread at a time.
use super::*;
use std::{fs::File, os::unix::fs::{FileExt, OpenOptionsExt}, sync::atomic::AtomicU32};

pub const DIVISIONS: usize = 64;
/// Written at once, and thus also held in memory at once.
const PIECE: usize = 1 << 20;

/// Where the files of one search go, and how much space they may take together.
pub struct Space { pub dir: PathBuf, keep_free: u64, max: u64, used: AtomicU64 }
impl Space {
    pub fn new(o: &Options) -> Space { Space { dir: o.temp.clone().unwrap_or_else(std::env::temp_dir), keep_free: o.temp_keep_free, max: o.temp_max, used: AtomicU64::new(0) } }
    fn take(&self, n: u64) -> Result<(), String> {
        let dir = self.dir.display();
        if self.used.fetch_add(n, Relaxed).saturating_add(n) > self.max { return Err(format!("the search needs more than the {} MB of temporary files that it may use; narrow it down", self.max / 1_000_000)) }
        if crate::disk::free(&self.dir).is_some_and(|f| f < self.keep_free.saturating_add(n)) { return Err(format!("the search needs more temporary space than there is in {dir}, where {} MB have to stay free; narrow it down, or choose another directory with --temp", self.keep_free / 1_000_000)) }
        Ok(())
    }
}

pub struct Spill<'a> { f: File, space: &'a Space, end: u64, /** offset and length of the pieces of every division */ at: Vec<Vec<(u64, usize)>> }
impl Spill<'_> {
    /// The file loses its name right away, so nothing stays behind whatever happens.
    pub fn new(space: &Space) -> Result<Spill<'_>, String> {
        let dir = &space.dir;
        static NO: AtomicU32 = AtomicU32::new(0);
        let fail = |e: std::io::Error| format!("temporary file in {}: {e}", dir.display());
        loop {
            let p = dir.join(format!("hounddb-{}-{}.tmp", std::process::id(), NO.fetch_add(1, Relaxed)));
            match File::options().read(true).write(true).create_new(true).mode(0o600).open(&p) {
                Ok(f) => { std::fs::remove_file(&p).map_err(fail)?; return Ok(Spill { f, space, end: 0, at: vec![vec![]; DIVISIONS] }) }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(fail(e)),
            }
        }
    }
    pub fn put(&mut self, g: Groups) -> Result<(), String> {
        let mut parts: Vec<Vec<(Vec<u8>, Vec<St>)>> = (0..DIVISIONS).map(|_| vec![]).collect();
        for (k, s) in g { parts[hash(&k) as usize % DIVISIONS].push((k, s)) }
        let mut o = vec![];
        for (d, v) in parts.into_iter().enumerate() {
            for (k, s) in v {
                put_bytes(&mut o, &k);
                s.iter().for_each(|s| s.write(&mut o));
                if o.len() >= PIECE { self.piece(d, &mut o)? }
            }
            self.piece(d, &mut o)?;
        }
        Ok(())
    }
    fn piece(&mut self, d: usize, o: &mut Vec<u8>) -> Result<(), String> {
        if o.is_empty() { return Ok(()) }
        self.space.take(o.len() as u64)?;
        self.f.write_all_at(o, self.end).map_err(|e| format!("temporary file in {}: {e}", self.space.dir.display()))?;
        self.at[d].push((self.end, o.len()));
        self.end += o.len() as u64;
        o.clear();
        Ok(())
    }
    /// Add division `d` to `out`. `held`: groups and values in memory in all threads, of which there may be `room`.
    pub fn read(&self, d: usize, aggs: &[(Func, Option<usize>)], out: &mut Groups, held: &AtomicUsize, room: usize) -> Result<(), String> {
        for &(at, n) in &self.at[d] {
            let mut b = vec![0; n];
            self.f.read_exact_at(&mut b, at).map_err(|e| format!("temporary file in {}: {e}", self.space.dir.display()))?;
            let (p, mut new) = (&mut 0, 0);
            while *p < n {
                let k = get_bytes(&b, p);
                let s: Vec<St> = aggs.iter().map(|a| St::read(a.0, &b, p)).collect();
                match out.get_mut(k) {
                    Some(t) => for (a, b) in t.iter_mut().zip(s) { let n = a.size(); a.merge(b); new += a.size().saturating_sub(n) },
                    None => { new += 1 + s.iter().map(|s| s.size()).sum::<usize>(); out.insert(k.to_vec(), s); }
                }
            }
            if held.fetch_add(new, Relaxed) + new > room {
                return Err(format!("the search needs more than {room} values of few groups in memory; narrow it down or aggregate in two steps"))
            }
        }
        Ok(())
    }
}
fn put_num(o: &mut Vec<u8>, x: Num) { let (k, b) = bits(x); o.push(k); o.extend_from_slice(&b.to_le_bytes()) }
fn take<const N: usize>(b: &[u8], p: &mut usize) -> [u8; N] { *p += N; b[*p - N..*p].try_into().unwrap() }
fn byte(b: &[u8], p: &mut usize) -> u8 { take::<1>(b, p)[0] }
fn get_num(b: &[u8], p: &mut usize) -> Num { let k = byte(b, p); unbits((k, u128::from_le_bytes(take(b, p)))) }
/// Numbers keep every bit, unlike in the key of a group.
fn put_v(o: &mut Vec<u8>, v: &V) { if let V::Num(x) = v { o.push(9); put_num(o, *x) } else { v.key(o) } }
fn get_v(b: &[u8], p: &mut usize) -> V { if b[*p] == 9 { *p += 1; V::Num(get_num(b, p)) } else { V::from_key(b, p) } }
fn put_total(o: &mut Vec<u8>, t: &Total) { put_var(o, t.n); [t.int, t.nano].iter().for_each(|x| o.extend_from_slice(&x.to_le_bytes())); o.extend_from_slice(&t.f.to_le_bytes()) }
fn get_total(b: &[u8], p: &mut usize) -> Total { Total { n: get_var(b, p), int: i128::from_le_bytes(take(b, p)), nano: i128::from_le_bytes(take(b, p)), f: f64::from_le_bytes(take(b, p)) } }
impl St {
    fn write(&self, o: &mut Vec<u8>) {
        match self {
            St::Count(n) => put_var(o, *n),
            St::Sum(t) | St::Avg(t) => put_total(o, t),
            St::Min(v) | St::Max(v) => { o.push(v.is_some() as u8); if let Some(v) = v { put_v(o, v) } }
            St::Dc(s) => { put_var(o, s.len() as u64); s.iter().for_each(|x| o.extend_from_slice(&x.to_le_bytes())) }
            St::Values(_, s) => { put_var(o, s.len() as u64); s.iter().for_each(|x| put_bytes(o, x)) }
            St::List(_, l) => { put_var(o, l.len() as u64); l.iter().for_each(|x| { put_var(o, x.0); put_bytes(o, &x.1) }) }
            St::Edge(_, at, v) => { o.push(at.is_some() as u8); if let Some(a) = at { o.extend_from_slice(&a.0.to_le_bytes()); put_var(o, a.1); put_v(o, v) } }
            St::Perc(_, m) => { put_var(o, m.len() as u64); m.iter().for_each(|(k, n)| { o.push(k.0); o.extend_from_slice(&k.1.to_le_bytes()); put_var(o, *n) }) }
            St::Mode(m) => { put_var(o, m.len() as u64); m.iter().for_each(|(k, n)| { put_bytes(o, k); put_var(o, *n) }) }
            St::Range(r) => { o.push(r.is_some() as u8); if let Some((a, b)) = r { put_num(o, *a); put_num(o, *b) } }
            St::Var(_, _, m) => { [m.n, m.s, m.q].iter().for_each(|x| o.extend_from_slice(&x.to_le_bytes())); [m.fn_, m.mean, m.m2].iter().for_each(|x| o.extend_from_slice(&x.to_le_bytes())) }
            St::Field(_) => unreachable!("one group only"),
        }
    }
    fn read(f: Func, b: &[u8], p: &mut usize) -> St {
        let mut s = St::new(f);
        match &mut s {
            St::Count(n) => *n = get_var(b, p),
            St::Sum(t) | St::Avg(t) => *t = get_total(b, p),
            St::Min(v) | St::Max(v) => if byte(b, p) == 1 { *v = Some(get_v(b, p)) },
            St::Dc(s) => for _ in 0..get_var(b, p) { s.insert(u128::from_le_bytes(take(b, p))); },
            St::Values(_, s) => for _ in 0..get_var(b, p) { s.insert(get_bytes(b, p).to_vec()); },
            St::List(_, l) => for _ in 0..get_var(b, p) { l.push((get_var(b, p), get_bytes(b, p).to_vec())) },
            St::Edge(_, at, v) => if byte(b, p) == 1 { *at = Some((i64::from_le_bytes(take(b, p)), get_var(b, p))); *v = get_v(b, p) },
            St::Perc(_, m) => for _ in 0..get_var(b, p) { let k = (byte(b, p), u128::from_le_bytes(take(b, p))); m.insert(k, get_var(b, p)); },
            St::Mode(m) => for _ in 0..get_var(b, p) { let k = get_bytes(b, p).to_vec(); m.insert(k, get_var(b, p)); },
            St::Range(r) => if byte(b, p) == 1 { *r = Some((get_num(b, p), get_num(b, p))) },
            St::Var(_, _, m) => *m = Moments { n: i128::from_le_bytes(take(b, p)), s: i128::from_le_bytes(take(b, p)), q: i128::from_le_bytes(take(b, p)), fn_: f64::from_le_bytes(take(b, p)), mean: f64::from_le_bytes(take(b, p)), m2: f64::from_le_bytes(take(b, p)) },
            St::Field(_) => unreachable!("one group only"),
        }
        s
    }
}

/// The table behind `rest[..n]`, made from the groups in `files`, and `n`.
/// The commands behind the aggregation run on each division as far as that gives the same result,
/// so that only what they leave has to fit into memory.
pub(super) fn merge(files: &[Spill], plan: &AggPlan, rest: &[Cmd], cx: &Cx, job: &Job) -> Result<(Table, usize), String> {
    let o = cx.o;
    let Cmd::Stats { by, .. } = &rest[0] else { unreachable!() };
    let k = 1 + rest[1..].iter().position(|c| !streams(c)).unwrap_or(rest.len() - 1);
    // A second aggregation can start on the divisions, unless it depends on the order of the rows.
    let second = match rest.get(k) { Some(Cmd::Stats { aggs, .. }) => !aggs.iter().any(|a| a.f.timed() || matches!(a.f, Func::First | Func::Last | Func::List(_))), Some(Cmd::Top { .. }) => true, _ => false };
    let mut names = Names::default();
    let again = if second { agg_plan(&rest[k], &mut names, o.tz, cx.span) } else { None };
    let sort = if let Some(Cmd::Sort { n, keys }) = rest.get(k) { Some((*n, keys)) } else { None };
    let limit = rest[k + sort.is_some() as usize..].iter().map_while(|c| if let Cmd::Head(n) = c { Some(*n) } else { None }).chain(sort.map(|s| s.0))
        .chain((k + sort.is_some() as usize == rest.len()).then(|| o.max_rows.saturating_add(1))).min().unwrap_or(usize::MAX);
    // Rows with the values of their group, which give the order.
    type Part = (Vec<String>, bool, Vec<(Vec<V>, Row)>, Groups);
    let (next, held, kept) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    let one = |d: usize| -> Result<Part, String> {
        let mut g = Groups::default();
        for f in files { f.read(d, &plan.aggs, &mut g, &held, o.max_held)? }
        let mine = g.values().map(|s| 1 + s.iter().map(|s| s.size()).sum::<usize>()).sum::<usize>();
        let mut t = finish(&rest[0], g, cx.span, o.tz, cx.range)?;
        held.fetch_sub(mine.min(held.load(Relaxed)), Relaxed);
        let keys: Vec<Vec<V>> = t.rows.iter().map(|r| r.v[..by.len()].to_vec()).collect();
        t.rows.iter_mut().enumerate().for_each(|(i, r)| r.at = Some(At { unit: 0, group: 0, row: i as u32, line: 0 }));
        for c in &rest[1..k] { step(&mut t, c, &mut false, cx)?; }
        if let Some(a) = &again { t.rows.iter_mut().for_each(|r| r.at = None); let g = t.group(a, &names.v)?; return Ok((t.names, t.open, vec![], g)) }
        if let Some((_, k)) = sort { t.sort(k, limit)? } else { t.rows.truncate(limit) }
        if kept.fetch_add(t.rows.len(), Relaxed) + t.rows.len() > o.max_held { return Err(format!("the result has more than {} rows in memory; filter, sort with a limit or aggregate further", o.max_held)) }
        Ok((t.names, t.open, t.rows.into_iter().map(|mut r| (keys[r.at.take().unwrap().row as usize].clone(), r)).collect(), Groups::default()))
    };
    let work = || {
        let mut v = vec![];
        loop {
            job.check();
            if job.stop.load(Relaxed) { break }
            let d = next.fetch_add(1, Relaxed);
            if d >= DIVISIONS { break }
            match one(d) { Ok(x) => v.push(x), Err(e) => job.abort(Err(e)) }
        }
        v
    };
    let parts: Vec<Part> = std::thread::scope(|s| { let h: Vec<_> = (0..o.threads.clamp(1, DIVISIONS)).map(|_| s.spawn(work)).collect(); h.into_iter().flat_map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect() });
    if let Some(Err(e)) = &*job.why.lock().unwrap() { return Err(e.clone()) }
    let (mut table, mut rows, mut groups) = (None, vec![], Groups::default());
    for (names, open, r, g) in parts {
        table.get_or_insert(Table { names, rows: vec![], open });
        rows.extend(r);
        if groups.is_empty() { groups = g } else { add(&mut groups, g) }
        if groups.len() > o.max_held { return Err(format!("the second aggregation needs more than {} groups in memory; narrow it down", o.max_held)) }
    }
    // Stopped before the first division.
    let Some(mut table) = table else { return Ok((finish(&rest[0], Groups::default(), cx.span, o.tz, cx.range)?, 1)) };
    if second { return Ok((finish(&rest[k], groups, cx.span, o.tz, cx.range)?, k + 1)) }
    let mut keyed: Vec<(Vec<Option<Num>>, Vec<V>, Row)> = rows.into_iter().map(|(k, r)| (k.iter().map(|v| v.num()).collect(), k, r)).collect();
    keyed.sort_by(|a, b| (0..by.len()).map(|i| a.1[i].cmp_as(a.0[i], &b.1[i], b.0[i])).find(|o| o.is_ne()).unwrap_or(Ordering::Equal));
    table.rows = keyed.into_iter().map(|x| x.2).collect();
    Ok((table, k))
}
