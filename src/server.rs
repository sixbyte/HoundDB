//! TCP receiver with durable acknowledgements, and the matching sender.
//!
//! Frame:  magic u32 | len u32 | client u64 | seq u64 | xxh3 u64 | payload (whole lines)
//! Reply:  status u8 (0 stored, 1 gap or bad request, 2 disk full: send again later) | last stored seq u64
//! An empty frame asks for the last stored sequence number. Batches are numbered 1, 2, 3...
//! per client; resending a stored batch is harmless.
use crate::{db::{merge_parts, now_ms, Keep, Part, Writer}, disk::{self, F}, wal};
use std::{collections::BTreeMap, io::{Read, Write}, net::{TcpListener, TcpStream}, path::Path, sync::{atomic::{AtomicBool, Ordering}, mpsc::*, Arc}, time::{Duration, Instant}};
use xxhash_rust::xxh3::xxh3_64_with_seed;

const MAGIC: u32 = 0x3146_5352;
pub const MAX_FRAME: usize = 4 << 20;
const GROUP: usize = 8 << 20;

const FULL: u8 = 2;

#[derive(Clone)]
pub struct Cfg {
    pub part: u64,
    pub cell: usize,
    pub age: Duration,
    pub fan: usize,
    pub keep: Keep,
    /// Refuse new data while the disk has less free space than this. Never less than sealing needs, see `reserve`.
    pub min_free: u64,
}
impl Default for Cfg { fn default() -> Self { Cfg { part: 128 << 20, cell: 16 << 20, age: Duration::from_secs(60), fan: 8, keep: Keep::default(), min_free: 0 } } }
const SPARE: u64 = 32 << 20;
/// Space for turning a receive log of this size into a part, even if nothing in it can be compressed.
fn sealing(log: u64) -> u64 { log + log / 4 + SPARE }
/// With this much free space, whatever has been acknowledged can also be sealed.
fn reserve(cfg: &Cfg) -> u64 { cfg.min_free.max(sealing(cfg.part + (GROUP + MAX_FRAME) as u64) + SPARE) }
fn room(dir: &Path, need: u64) -> bool { disk::free(dir).is_none_or(|f| f >= need) }
struct Msg { client: u64, seq: u64, data: Vec<u8>, to: TcpStream }

fn reply(to: &mut TcpStream, status: u8, seq: u64) -> bool {
    let mut b = [status; 9];
    b[1..].copy_from_slice(&seq.to_le_bytes());
    to.write_all(&b).is_ok()
}
fn connection(mut s: TcpStream, tx: SyncSender<Msg>) {
    let _ = s.set_nodelay(true);
    // A client that stops reading must not stall the log writer.
    let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
    let mut h = [0u8; 32];
    while s.read_exact(&mut h).is_ok() {
        let u = |i: usize| u64::from_le_bytes(h[i..i + 8].try_into().unwrap());
        let len = u32::from_le_bytes(h[4..8].try_into().unwrap()) as usize;
        if h[..4] != MAGIC.to_le_bytes() || len > MAX_FRAME { return }
        let mut data = vec![0; len];
        if s.read_exact(&mut data).is_err() { return }
        if xxh3_64_with_seed(&data, u(8) ^ u(16)) != u(24) || (len > 0 && data[len - 1] != b'\n') { return }
        let Ok(to) = s.try_clone() else { return };
        if tx.send(Msg { client: u(8), seq: u(16), data, to }).is_err() { return }
    }
}

/// Runs until `stop` is set. Killing the process at any moment is equally safe.
pub fn serve(dir: &Path, l: TcpListener, cfg: Cfg, stop: Arc<AtomicBool>) -> Result<(), String> {
    let mut w = Writer::open(dir, cfg.cell)?;
    let (old, mut last) = w.recover()?;
    let seed = w.man.seed;
    let mut n = old.last().map_or(w.man.next_wal, |x| x + 1);
    let root = dir.to_path_buf();
    let new_log = move |n: u64| { let f = F::create(&root.join(wal::name(n)), false); disk::sync_dir(&root); f };
    let mut log = new_log(n);
    if old.is_empty() { w.start_receiving() }
    // At most two closed logs wait for sealing; beyond that, receiving slows down.
    let (stx, srx) = sync_channel::<u64>(2);
    let (fan, root, cf, st) = (cfg.fan, dir.to_path_buf(), cfg.clone(), stop.clone());
    let sealer = std::thread::spawn(move || {
        let (mut due, mut said) = (Instant::now(), String::new());
        // Remove what need not be kept any more. Checked every few seconds, and at once if space is short.
        let mut tidy = |w: &mut Writer| {
            if !cf.keep.any() || Instant::now() < due { return }
            due = Instant::now() + (cf.age / 4).clamp(Duration::from_millis(50), Duration::from_secs(5));
            // Publishing the new start needs a little space as well.
            if !room(&w.dir, 1 << 20) { return }
            match w.expire(&cf.keep, now_ms(), false) {
                Ok(x) => { said.clear(); if x.parts > 0 { eprintln!("removed {} old parts, {} lines, {} bytes: the store now starts at {}", x.parts, x.rows, x.stored, x.start) } }
                Err(e) => if said != e { eprintln!("nothing is removed: {e}"); said = e },
            }
        };
        let go = |w: &mut Writer, n: u64, tidy: &mut dyn FnMut(&mut Writer)| {
            let need = sealing(std::fs::metadata(w.dir.join(wal::name(n))).map_or(0, |m| m.len()));
            let mut waited = false;
            while !room(&w.dir, need) {
                // The log stays where it is, durable and searchable. After a stop, the next start seals it.
                if st.load(Ordering::Relaxed) { return false }
                if !waited { eprintln!("disk full: {} waits for {need} free bytes", wal::name(n)); waited = true }
                tidy(w);
                std::thread::sleep(Duration::from_millis(50));
            }
            if let Err(e) = w.seal(n) { eprintln!("fatal: {e}"); std::process::abort() }
            true
        };
        // Logs are sealed in order: after one had to stay, so do all behind it.
        let mut on = old.into_iter().all(|n| go(&mut w, n, &mut tidy));
        // Merging runs on its own thread; only the final manifest switch happens here.
        let mut job: Option<(Vec<Part>, std::thread::JoinHandle<Result<Part, String>>)> = None;
        loop {
            let next = srx.recv_timeout(Duration::from_millis(20));
            if let Ok(n) = next { on = on && go(&mut w, n, &mut tidy) }
            let end = next == Err(RecvTimeoutError::Disconnected);
            if job.as_ref().is_some_and(|j| end || j.1.is_finished()) {
                let (src, h) = job.take().unwrap();
                match h.join() {
                    Ok(Ok(p)) => w.install(&src, Some(p)),
                    Ok(Err(e)) => { eprintln!("merge skipped: {e}"); w.install(&src, None) }
                    Err(_) => { eprintln!("merge thread failed"); w.install(&src, None) }
                }
            }
            if end { break }
            if job.is_none() { tidy(&mut w) }
            if job.is_none() && fan > 1 {
                // Sources and result exist side by side for a while: only if receiving can go on meanwhile.
                if let Some(src) = w.merge_plan(fan, &cf.keep).filter(|s| room(&w.dir, s.iter().map(|p| p.stored()).sum::<u64>() + reserve(&cf))) {
                    let (d, n, s) = (root.clone(), w.merge_name(), src.clone());
                    job = Some((src, std::thread::spawn(move || merge_parts(&d, &s, &n))));
                }
            }
        }
    });
    let (tx, rx) = sync_channel::<Msg>(4);
    l.set_nonblocking(true).map_err(|e| e.to_string())?;
    let st = stop.clone();
    let acceptor = std::thread::spawn(move || while !st.load(Ordering::Relaxed) {
        match l.accept() {
            Ok((s, _)) => { let _ = s.set_nonblocking(false); let tx = tx.clone(); std::thread::spawn(move || connection(s, tx)); }
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    });
    let (mut synced, mut marked) = (0, true);
    let mut born = Instant::now();
    let mut full = false;
    while !stop.load(Ordering::Relaxed) {
        // Group commit: everything that has queued up shares one sync.
        let mut batch = vec![];
        match rx.recv_timeout(Duration::from_millis(50)) { Ok(m) => batch.push(m), Err(RecvTimeoutError::Timeout) => {} Err(_) => break }
        let mut size = batch.iter().map(|m| m.data.len()).sum::<usize>();
        while size > 0 && size < GROUP { match rx.try_recv() { Ok(m) => { size += m.data.len(); batch.push(m) } Err(_) => break } }
        if room(dir, reserve(&cfg)) == full {
            full = !full;
            eprintln!("{}", if full { "disk full: new data is refused until there is space again" } else { "there is space again: receiving continues" });
        }
        let mut out = vec![];
        for m in batch {
            let have = last.get(&m.client).copied().unwrap_or(0);
            let ok = m.data.is_empty() || m.seq > 0 && m.seq <= have || m.seq == have + 1;
            let new = ok && !m.data.is_empty() && m.seq == have + 1;
            if new && !full {
                if log.pos == 0 { born = Instant::now() }
                wal::append(&mut log, seed, m.client, m.seq, synced, &m.data);
                last.insert(m.client, m.seq);
            }
            out.push((m.to, m.client, if new && full { FULL } else { !ok as u8 }, last.get(&m.client).copied().unwrap_or(0)));
        }
        if log.pos > synced { log.sync(); synced = log.pos; marked = false } else if !marked && size == 0 {
            wal::append(&mut log, seed, 0, 0, synced, &[]);
            log.sync();
            synced = log.pos;
            marked = true;
        }
        for (mut to, c, s, q) in out { if s == 0 { disk::trace(|| disk::Op::Ack(c, q)) } reply(&mut to, s, q); }
        if full { continue }
        if log.pos >= cfg.part || (log.pos > 0 && born.elapsed() >= cfg.age) {
            n += 1;
            log = new_log(n);
            (synced, marked) = (0, true);
            if stx.send(n - 1).is_err() { return Err("sealer stopped".into()) }
        }
    }
    drop((stx, rx));
    acceptor.join().map_err(|_| "acceptor failed")?;
    sealer.join().map_err(|_| "sealer failed")?;
    Ok(())
}

pub fn frame(magic: u32, client: u64, seq: u64, d: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(32 + d.len());
    b.extend(magic.to_le_bytes()); b.extend((d.len() as u32).to_le_bytes()); b.extend(client.to_le_bytes()); b.extend(seq.to_le_bytes());
    b.extend(xxh3_64_with_seed(d, client ^ seq).to_le_bytes()); b.extend(d);
    b
}
/// Send numbered batches, reconnecting and resuming from the server's position until all are stored.
/// `give_up` ends the attempt early (used by tests).
pub fn send(addr: &str, client: u64, batches: &[&[u8]], window: u64, give_up: &AtomicBool) -> BTreeMap<&'static str, u64> {
    let (mut acked, mut reconnects, mut sent) = (0u64, 0u64, 0u64);
    let total = batches.len() as u64;
    while acked < total && !give_up.load(Ordering::Relaxed) {
        let mut go = || -> std::io::Result<()> {
            let mut s = TcpStream::connect(addr)?;
            s.set_nodelay(true)?;
            s.set_read_timeout(Some(Duration::from_secs(10)))?;
            let mut r = [0u8; 9];
            s.write_all(&frame(MAGIC, client, 0, &[]))?;
            s.read_exact(&mut r)?;
            acked = u64::from_le_bytes(r[1..].try_into().unwrap());
            let mut next = acked + 1;
            while acked < total {
                while next <= total && next <= acked + window { s.write_all(&frame(MAGIC, client, next, batches[next as usize - 1]))?; next += 1; sent += 1 }
                s.read_exact(&mut r)?;
                acked = u64::from_le_bytes(r[1..].try_into().unwrap());
                if r[0] == FULL { std::thread::sleep(Duration::from_millis(500)) }
                if r[0] != 0 { return Err(std::io::Error::other("refused")) }
            }
            Ok(())
        };
        if go().is_err() { reconnects += 1; std::thread::sleep(Duration::from_millis(20)) }
    }
    BTreeMap::from([("acked", acked), ("reconnects", reconnects), ("sent", sent)])
}
/// Cut a log into batches of whole lines. Deterministic, so a restarted sender numbers them identically.
pub fn batches(d: &[u8], size: usize) -> Vec<&[u8]> {
    let (mut v, mut a) = (vec![], 0);
    while a < d.len() {
        let e = (a + size).min(d.len());
        let b = match memchr::memrchr(b'\n', &d[a..e]) { Some(x) => a + x + 1, None => memchr::memchr(b'\n', &d[e..]).map_or(d.len(), |x| e + x + 1) };
        v.push(&d[a..b]);
        a = b;
    }
    v
}
