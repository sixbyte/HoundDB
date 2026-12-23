//! TCP receiver with durable acknowledgements, and the matching sender.
//!
//! Frame:  magic u32 | len u32 | client u64 | seq u64 | xxh3 u64 | payload (whole lines)
//! Reply:  status u8 (0 stored, 1 gap or bad request) | last stored seq u64
//! An empty frame asks for the last stored sequence number. Batches are numbered 1, 2, 3...
//! per client; resending a stored batch is harmless.
use crate::{db::{merge_parts, Part, Writer}, disk::{self, F}, wal};
use std::{collections::BTreeMap, io::{Read, Write}, net::{TcpListener, TcpStream}, path::Path, sync::{atomic::{AtomicBool, Ordering}, mpsc::*, Arc}, time::{Duration, Instant}};
use xxhash_rust::xxh3::xxh3_64_with_seed;

const MAGIC: u32 = 0x3146_5352;
pub const MAX_FRAME: usize = 4 << 20;
const GROUP: usize = 8 << 20;

#[derive(Clone)]
pub struct Cfg { pub part: u64, pub cell: usize, pub age: Duration, pub fan: usize, pub verbose: bool }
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
    let (v, fan, root) = (cfg.verbose, cfg.fan, dir.to_path_buf());
    let sealer = std::thread::spawn(move || {
        let go = |w: &mut Writer, n: u64| match w.seal(n) {
            Ok(b) => for (id, t) in b.alerts { if v { println!("ALERT session={} t={t}", id.iter().map(|x| format!("{x:02x}")).collect::<String>()) } },
            Err(e) => { eprintln!("fatal: {e}"); std::process::abort() }
        };
        old.into_iter().for_each(|n| go(&mut w, n));
        // Merging runs on its own thread; only the final manifest switch happens here.
        let mut job: Option<(Vec<Part>, std::thread::JoinHandle<Result<Part, String>>)> = None;
        loop {
            let next = srx.recv_timeout(Duration::from_millis(20));
            if let Ok(n) = next { go(&mut w, n) }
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
            if job.is_none() && fan > 1 {
                if let Some(src) = w.merge_plan(fan) {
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
    while !stop.load(Ordering::Relaxed) {
        // Group commit: everything that has queued up shares one sync.
        let mut batch = vec![];
        match rx.recv_timeout(Duration::from_millis(50)) { Ok(m) => batch.push(m), Err(RecvTimeoutError::Timeout) => {} Err(_) => break }
        let mut size = batch.iter().map(|m| m.data.len()).sum::<usize>();
        while size > 0 && size < GROUP { match rx.try_recv() { Ok(m) => { size += m.data.len(); batch.push(m) } Err(_) => break } }
        let mut out = vec![];
        for m in batch {
            let have = last.get(&m.client).copied().unwrap_or(0);
            let ok = m.data.is_empty() || m.seq > 0 && m.seq <= have || m.seq == have + 1;
            if ok && !m.data.is_empty() && m.seq == have + 1 {
                if log.pos == 0 { born = Instant::now() }
                wal::append(&mut log, seed, m.client, m.seq, synced, &m.data);
                last.insert(m.client, m.seq);
            }
            out.push((m.to, m.client, !ok as u8, last.get(&m.client).copied().unwrap_or(0)));
        }
        if log.pos > synced { log.sync(); synced = log.pos; marked = false } else if !marked && size == 0 {
            wal::append(&mut log, seed, 0, 0, synced, &[]);
            log.sync();
            synced = log.pos;
            marked = true;
        }
        for (mut to, c, s, q) in out { if s == 0 { disk::trace(|| disk::Op::Ack(c, q)) } reply(&mut to, s, q); }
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
                if r[0] != 0 { return Err(std::io::Error::other("gap")) }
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
