//! Every durable operation goes through this module, so tests can record the exact order of
//! writes and syncs and replay any power failure. A failed sync aborts: retrying is not safe.
use sha2::{Digest, Sha256};
use std::{fs::File, io::{self, Write}, path::{Path, PathBuf}, sync::{atomic::{AtomicBool, Ordering}, Mutex}};

#[derive(Clone, Debug)]
pub enum Op {
    Create(PathBuf),
    Write(PathBuf, u64, Vec<u8>),
    Truncate(PathBuf, u64),
    Sync(PathBuf),
    Mkdir(PathBuf),
    Rename(PathBuf, PathBuf),
    Remove(PathBuf),
    SyncDir(PathBuf),
    /// Not a disk operation: the point at which a client was told that its data is safe.
    Ack(u64, u64),
}
static ON: AtomicBool = AtomicBool::new(false);
static TRACE: Mutex<Vec<Op>> = Mutex::new(Vec::new());
pub fn trace_start() { TRACE.lock().unwrap().clear(); ON.store(true, Ordering::SeqCst) }
pub fn trace_stop() -> Vec<Op> { ON.store(false, Ordering::SeqCst); std::mem::take(&mut TRACE.lock().unwrap()) }
pub fn trace(op: impl FnOnce() -> Op) { if ON.load(Ordering::Relaxed) { TRACE.lock().unwrap().push(op()) } }

pub fn must<T>(r: io::Result<T>, what: &str, p: &Path) -> T {
    r.unwrap_or_else(|e| {
        eprintln!("fatal: {what} {}: {e}", p.display());
        std::process::abort()
    })
}

/// Append-only file with a running SHA-256.
pub struct F { f: File, pub path: PathBuf, pub pos: u64, buf: Vec<u8>, sha: Option<Sha256> }
const BUF: usize = 1 << 18;
impl F {
    pub fn create(p: &Path, hash: bool) -> F {
        trace(|| Op::Create(p.into()));
        let f = must(File::create(p), "create", p);
        F { f, path: p.into(), pos: 0, buf: vec![], sha: hash.then(Sha256::new) }
    }
    fn spill(&mut self) {
        if self.buf.is_empty() { return }
        trace(|| Op::Write(self.path.clone(), self.pos - self.buf.len() as u64, self.buf.clone()));
        must(self.f.write_all(&self.buf), "write", &self.path);
        if let Some(s) = &mut self.sha { s.update(&self.buf) }
        self.buf.clear();
    }
    pub fn sync(&mut self) {
        self.spill();
        must(self.f.sync_data(), "sync", &self.path);
        trace(|| Op::Sync(self.path.clone()));
    }
    /// Sync and return (size, SHA-256).
    pub fn finish(mut self) -> (u64, [u8; 32]) {
        self.sync();
        (self.pos, self.sha.take().map_or([0; 32], |s| s.finalize().into()))
    }
}
impl Write for F {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(b);
        self.pos += b.len() as u64;
        if self.buf.len() >= BUF { self.spill() }
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> { self.spill(); Ok(()) }
}
pub fn truncate(p: &Path, len: u64) {
    let f = must(File::options().write(true).open(p), "open", p);
    if must(f.metadata(), "stat", p).len() != len {
        trace(|| Op::Truncate(p.into(), len));
        must(f.set_len(len), "truncate", p);
    }
    must(f.sync_all(), "sync", p);
    trace(|| Op::Sync(p.into()));
}
/// Bytes that can still be written to the file system that holds `p`. None: unknown.
pub fn free(p: &Path) -> Option<u64> {
    let c = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(p.as_os_str())).ok()?;
    let mut s = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c` is a valid C string, and `s` is only read after the call has filled it.
    let s = unsafe { if libc::statvfs(c.as_ptr(), s.as_mut_ptr()) != 0 { return None } s.assume_init() };
    Some(s.f_bavail as u64 * s.f_frsize as u64)
}
pub fn sync_dir(p: &Path) { must(File::open(p).and_then(|f| f.sync_all()), "sync dir", p); trace(|| Op::SyncDir(p.into())) }
pub fn mkdir(p: &Path) { trace(|| Op::Mkdir(p.into())); must(std::fs::create_dir_all(p), "mkdir", p) }
pub fn rename(a: &Path, b: &Path) { trace(|| Op::Rename(a.into(), b.into())); must(std::fs::rename(a, b), "rename", a) }
pub fn remove(p: &Path) {
    if p.is_dir() {
        for e in must(std::fs::read_dir(p), "list", p).flatten() { remove(&e.path()) }
        trace(|| Op::Remove(p.into()));
        must(std::fs::remove_dir(p), "remove", p)
    } else {
        trace(|| Op::Remove(p.into()));
        must(std::fs::remove_file(p), "remove", p)
    }
}

/// Raised when stored bytes fail verification. Carried by unwinding (without a panic message) up to
/// the enclosing cell, so one damaged cell never hides the others and never yields wrong data.
pub struct Corrupt(pub String);
pub fn corrupt(m: String) -> ! { std::panic::resume_unwind(Box::new(Corrupt(m))) }
pub fn guard<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|e| match e.downcast::<Corrupt>() { Ok(c) => c.0, Err(e) => std::panic::resume_unwind(e) })
}

/// Pages of 4092 data bytes + 4 checksum bytes: any small range can be read and verified on its own.
pub const PAGE: usize = 4092;
pub fn sum(b: &[u8]) -> u32 { xxhash_rust::xxh3::xxh3_64(b) as u32 }
pub fn paged_len(n: u64) -> u64 { n + n.div_ceil(PAGE as u64) * 4 }
pub fn to_pages(b: &[u8]) -> Vec<u8> {
    let mut o = Vec::with_capacity(paged_len(b.len() as u64) as usize);
    for (i, p) in b.chunks(PAGE).enumerate() { o.extend_from_slice(p); o.extend_from_slice(&(sum(p) ^ i as u32).to_le_bytes()) }
    o
}
/// Verify whole pages starting at page number `first`; returns the data bytes.
pub fn from_pages(b: &[u8], first: usize) -> Option<Vec<u8>> {
    let mut o = Vec::with_capacity(b.len());
    for (i, p) in b.chunks(PAGE + 4).enumerate() {
        if p.len() < 5 { return None }
        let (d, s) = p.split_at(p.len() - 4);
        if (sum(d) ^ (first + i) as u32).to_le_bytes() != s { return None }
        o.extend_from_slice(d);
    }
    Some(o)
}
