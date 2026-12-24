//! A view that is kept and refreshed must always answer like one that was just opened.
use hounddb::{db::{merge_parts, Db, Keep, Writer}, disk::F, store::Query, wal};
use std::{fs::{File, OpenOptions}, io::Write, os::unix::fs::FileExt, path::{Path, PathBuf}};

struct Rng(u64);
impl Rng { fn below(&mut self, n: u64) -> u64 { self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (self.0 >> 33) % n } }

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("hounddb-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}
/// The bytes of one record.
fn record(tmp: &Path, seed: u64, seq: u64, synced: u64, data: &[u8]) -> Vec<u8> {
    let mut f = F::create(tmp, false);
    wal::append(&mut f, seed, 1, seq, synced, data);
    f.flush().unwrap();
    std::fs::read(tmp).unwrap()
}
fn add(d: &Path, n: u64, b: &[u8]) { OpenOptions::new().append(true).open(d.join(wal::name(n))).unwrap().write_all(b).unwrap() }
fn lines(r: &mut Rng) -> Vec<u8> {
    (0..1 + r.below(30)).flat_map(|_| format!("{{\"time\":\"2026-01-01T00:00:0{}.000Z\",\"user\":\"u{}\",\"cmd\":\"C:\\\\\\\\x{}\"}}\n", r.below(10), r.below(9), r.below(40)).into_bytes()).collect()
}
/// Everything a view says.
fn told(d: &Db) -> (Vec<u8>, Vec<String>, Option<u64>, u64, Vec<Vec<u8>>, Vec<u8>, Option<u64>) {
    let mut all = vec![];
    let bad = d.dump(|b| all.extend_from_slice(b));
    let (mut tail, mut first) = (vec![], None);
    for (i, (at, t)) in d.unsealed().unwrap().iter().enumerate() {
        if i == 0 { first = *at }
        assert_eq!(t.last(), Some(&b'\n'));
        if let (Some(a), Some(f)) = (at, first) { assert_eq!(*a, f + tail.len() as u64) }
        tail.extend_from_slice(t);
    }
    (all, bad, d.end(), d.man.gen, d.find(b"u3").lines, tail, first)
}
fn same(kept: &mut Db, dir: &Path) {
    kept.refresh().unwrap();
    let new = Db::open(dir).unwrap();
    assert!(told(kept) == told(&new));
    assert_eq!(kept.damaged(), new.damaged());
}

#[test]
fn a_kept_view_equals_a_new_one() {
    for seed in 0..6 {
        let (d, r) = (dir(&format!("refresh{seed}")), &mut Rng(seed));
        let tmp = d.with_extension("rec");
        let mut w = Writer::open(&d, 1 << 14).unwrap();
        let mut kept = Db::open(&d).unwrap();
        File::create(d.join(wal::name(w.man.next_wal))).unwrap();
        w.start_receiving();
        let (mut seq, mut newest, mut torn) = (0, w.man.next_wal, vec![]);
        for _ in 0..150 {
            match r.below(12) {
                // The next log begins. The older ones wait to be sealed.
                0 if torn.is_empty() => { newest += 1; File::create(d.join(wal::name(newest))).unwrap(); }
                1 | 2 if newest > w.man.next_wal => { w.seal(w.man.next_wal).unwrap(); }
                3 if w.man.parts.len() > 2 => {
                    let src: Vec<_> = w.man.parts[..2].to_vec();
                    let p = merge_parts(&d, &src, &w.merge_name()).unwrap();
                    w.install(&src, Some(p));
                }
                4 if w.man.parts.len() > 1 => { let k = Keep { bytes: Some(1), ..Default::default() }; w.expire(&k, 0, false).unwrap(); }
                // A record that is only half there, and later its rest.
                5 if torn.is_empty() => {
                    seq += 1;
                    let b = record(&tmp, w.man.seed, seq, 0, &lines(r));
                    let n = 1 + r.below(b.len() as u64 - 1) as usize;
                    add(&d, newest, &b[..n]);
                    torn = b[n..].to_vec();
                }
                _ if !torn.is_empty() => { add(&d, newest, &torn); torn.clear() }
                // A marker without data.
                6 => add(&d, newest, &record(&tmp, w.man.seed, 0, 0, &[])),
                _ => { seq += 1; add(&d, newest, &record(&tmp, w.man.seed, seq, 0, &lines(r))) }
            }
            if r.below(3) > 0 { same(&mut kept, &d) }
        }
        // From one line to another, without a miss: compared with looking at every line.
        if !torn.is_empty() { add(&d, newest, &torn) }
        same(&mut kept, &d);
        let q = Query::new(b"u3");
        let (.., tail, first) = told(&kept);
        let mut starts = vec![first.unwrap_or(0)];
        tail.iter().enumerate().filter(|x| *x.1 == b'\n').for_each(|(i, _)| starts.push(starts[0] + i as u64 + 1));
        for _ in 0..300 {
            let (a, b) = (starts[r.below(starts.len() as u64) as usize], starts[r.below(starts.len() as u64) as usize]);
            let mut got = vec![];
            kept.find_unsealed(&q, a, b, |l| got.push(l.to_vec())).unwrap();
            let want: Vec<Vec<u8>> = starts.iter().zip(tail.split_inclusive(|&c| c == b'\n')).filter(|(p, l)| **p >= a && **p <= b && q.line(&l[..l.len() - 1])).map(|(_, l)| l[..l.len() - 1].to_vec()).collect();
            assert_eq!(got, want);
        }
        // Damage in what was already durable is told by both, whether it lies in front of the kept view or in it.
        let b = [record(&tmp, w.man.seed, seq + 1, 0, b"{\"user\":\"u3\"}\n"), record(&tmp, w.man.seed, seq + 2, u64::MAX, b"{\"user\":\"u3\"}\n")].concat();
        let at = std::fs::metadata(d.join(wal::name(newest))).unwrap().len();
        add(&d, newest, &b);
        OpenOptions::new().write(true).open(d.join(wal::name(newest))).unwrap().write_all_at(b"x", at + 50).unwrap();
        same(&mut kept, &d);
        assert!(!kept.damaged().is_empty() && kept.end().is_none_or(|e| e == kept.man.end()) || newest > w.man.next_wal);
        std::fs::remove_dir_all(&d).unwrap();
        let _ = std::fs::remove_file(&tmp);
    }
}

#[test]
fn records_larger_than_one_read() {
    let d = dir("large");
    let tmp = d.with_extension("rec");
    let mut w = Writer::open(&d, 1 << 20).unwrap();
    let n = w.man.next_wal;
    File::create(d.join(wal::name(n))).unwrap();
    w.start_receiving();
    let mut kept = Db::open(&d).unwrap();
    let line = |c: u8, n: usize| { let mut l = vec![c; n]; l.push(b'\n'); l };
    let mut all = vec![];
    for (i, size) in [5 << 20, 20 << 20, 1, 9 << 20, 50 << 20, 7].into_iter().enumerate() {
        let l = line(b'a' + i as u8, size);
        add(&d, n, &record(&tmp, w.man.seed, i as u64 + 1, 0, &l));
        all.extend(l);
        if i % 2 == 1 { kept.refresh().unwrap() }
        let mut v = vec![];
        Db::open(&d).unwrap().dump(|b| v.extend_from_slice(b));
        assert!(v == all);
    }
    let mut v = vec![];
    assert!(kept.dump(|b| v.extend_from_slice(b)).is_empty());
    assert!(v == all);
    std::fs::remove_dir_all(&d).unwrap();
    let _ = std::fs::remove_file(&tmp);
}
