//! Translations kept from one process to the next (ADR 0021, R084).
//!
//! With `R64M_CACHE=dir` (handed on to children as r64m's option `--cache`), a
//! process reads one file at its start: the one for its program file and r64m's own
//! build. It holds blocks as the translator gave them (`Built`), each with the
//! guest's bytes it was made from. A kept block is used only if those bytes are the
//! guest's now, byte for byte. The blocks a process made that the file did not have
//! are added as it ends or execs: a new file is written and renamed over the old.
//!
//! A file: `MAGIC`, how many blocks; the index, a (key, offset) for each block in
//! the order of the keys; then the entries, in any order (R087: the old ones as
//! they lay, the new ones after them).

use super::translate::{Built, Run};
use crate::mem::Mem;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

const MAGIC: &[u8; 8] = b"r64mtc04";

/// The cache of this process: where its file is, and what the file held when the
/// process began (mapped, never written; a rename by another leaves it as it was).
struct Kept {
    file: PathBuf,
    /// The file's bytes, or none if there was no file yet.
    bytes: &'static [u8],
    /// How many blocks the file holds; its index follows the header.
    n: usize,
}

static KEPT: OnceLock<Kept> = OnceLock::new();
/// The blocks made in this process that the file did not have, written out as they
/// will be in the file, one after another into one buffer (R087).
pub(crate) struct New {
    data: Vec<u8>,
    /// Each block's key and where its entry begins in `data`, in the order made.
    index: Vec<(u64, usize)>,
    /// The pieces of the block being kept, the same room each time (R089).
    pieces: Vec<(u64, u64)>,
}

impl New {
    const fn none() -> New {
        New { data: Vec::new(), index: Vec::new(), pieces: Vec::new() }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl New {
    /// A child of a fork forgets its parent's new blocks: the parent writes them.
    pub(crate) fn forget(&mut self) {
        self.data = Vec::new();
        self.index = Vec::new();
    }
}

static NEW: Mutex<New> = Mutex::new(New::none());

/// The new blocks, held over a fork, that no other thread holds them as the child
/// is copied (R064's way to a child that waits for ever; R087).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn held() -> Option<MutexGuard<'static, New>> {
    NEW.lock().ok()
}

/// The key of a block: its address, and how it was made (ADR 0021, point 3).
pub fn key(rip: u64, ordered: bool) -> u64 {
    let counted = crate::cpu::COUNT.load(std::sync::atomic::Ordering::Relaxed);
    rip << 2 | (ordered as u64) << 1 | counted as u64
}

/// Whether a cache is in use in this process.
pub fn on() -> bool {
    KEPT.get().is_some() || SHARED.get().is_some_and(|s| s.keeps)
}

fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x100_0000_01b3);
    }
}

/// What a cache's blocks are made by: r64m's own build (its file's identity and
/// version), and the CPU it is (R123).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn build() -> Option<u64> {
    let me = identity(Path::new("/proc/self/exe")).or_else(|| std::env::current_exe().ok().and_then(|p| identity(&p)))?;
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for v in &me {
        fnv(&mut h, &v.to_le_bytes());
    }
    fnv(&mut h, env!("CARGO_PKG_VERSION").as_bytes());
    if crate::cpu::v1() {
        fnv(&mut h, b"v1");
    }
    if crate::cpu::haswell() {
        fnv(&mut h, b"haswell");
    }
    if super::translate::strict() {
        fnv(&mut h, b"strict");
    }
    Some(h)
}

fn identity(path: &Path) -> Option<[u64; 4]> {
    use std::os::unix::fs::MetadataExt;
    let s = std::fs::metadata(path).ok()?;
    Some([s.dev(), s.ino(), s.size(), (s.mtime() as u64).wrapping_mul(1_000_000_000).wrapping_add(s.mtime_nsec() as u64)])
}

/// Opens the cache in `dir` for `program`. Nothing if the directory is not the
/// user's own or may be written by others (ADR 0021, point 5): r64m says so once.
pub fn open(dir: &Path, program: &Path) {
    use std::os::unix::fs::MetadataExt;
    let Ok(d) = std::fs::metadata(dir) else {
        eprintln!("r64m: the cache {}: not to be had; not used", dir.display());
        return;
    };
    if !d.is_dir() || d.uid() != unsafe { libc::geteuid() } || d.mode() & 0o022 != 0 {
        eprintln!("r64m: the cache {}: not a directory of this user's that only they may write; not used", dir.display());
        return;
    }
    let (Some(prog), Some(me)) = (identity(program), identity(Path::new("/proc/self/exe")).or_else(|| std::env::current_exe().ok().and_then(|p| identity(&p)))) else {
        return;
    };
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for v in prog.iter().chain(&me) {
        fnv(&mut h, &v.to_le_bytes());
    }
    fnv(&mut h, env!("CARGO_PKG_VERSION").as_bytes());
    // Blocks made for the older CPU are its own: it has no instruction behind VEX
    // to translate (R123).
    if crate::cpu::v1() {
        fnv(&mut h, b"v1");
    }
    if crate::cpu::haswell() {
        fnv(&mut h, b"haswell");
    }
    // And blocks made with the checks of addresses are their own (ADR 0024).
    if super::translate::strict() {
        fnv(&mut h, b"strict");
    }
    let file = dir.join(format!("{h:016x}"));
    let bytes = map(&file).filter(|b| b.len() >= 16 && &b[..8] == MAGIC);
    let n = bytes.map_or(0, |b| u64::from_le_bytes(b[8..16].try_into().unwrap()) as usize);
    let bytes = match bytes {
        Some(b) if b.len() >= 16 + 16 * n => b,
        _ => &[][..],
    };
    let _ = KEPT.set(Kept { file, bytes, n: if bytes.is_empty() { 0 } else { n } });
}

/// The file's bytes, mapped for reading for the life of the process.
fn map(file: &Path) -> Option<&'static [u8]> {
    use std::os::unix::io::AsRawFd;
    let f = std::fs::File::open(file).ok()?;
    let len = f.metadata().ok()?.len() as usize;
    if len == 0 {
        return None;
    }
    let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, f.as_raw_fd(), 0) };
    (p != libc::MAP_FAILED).then(|| unsafe { std::slice::from_raw_parts(p as *const u8, len) })
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}
fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The block kept for `key`, if there is one and the guest's bytes are what it was
/// made from.
pub fn find(key: u64, m: &Mem) -> Option<Built> {
    if let Some(s) = SHARED.get() {
        return if s.keeps { s.find(key, m) } else { None };
    }
    let k = KEPT.get()?;
    find_in(k.bytes, k.n, key, m)
}

/// The same, in a file's bytes `b` that hold `n` blocks.
pub(crate) fn find_in(b: &[u8], n: usize, key: u64, m: &Mem) -> Option<Built> {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let at = 16 + 16 * mid;
        let here = u64_at(b, at)?;
        if here == key {
            let off = u64_at(b, at + 8)? as usize;
            return read(b.get(off..)?, m);
        }
        if here < key {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    None
}

/// The pieces of the guest's code a block was made from, into `out`: its own
/// instructions and each one read past them (`Built::read`), in order, those that
/// touch made one. Nothing is allocated once `out` has room (R089).
fn pieces(rip: u64, b: &Built, out: &mut Vec<(u64, u64)>) {
    out.clear();
    out.push((rip, b.end));
    if b.read.is_empty() {
        return;
    }
    out.extend_from_slice(&b.read);
    out.sort_unstable();
    let mut last = 0;
    for i in 1..out.len() {
        let (from, to) = out[i];
        if from <= out[last].1 {
            out[last].1 = out[last].1.max(to);
        } else {
            last += 1;
            out[last] = (from, to);
        }
    }
    out.truncate(last + 1);
}

/// An entry: end, seen (two words, the first above the second if none), then body
/// and the counts of pieces, words, starts, pads and lookups, and where the far
/// part begins, and the count of runs (R301); each piece (where, how long, its
/// bytes); the words, starts, pads, lookups and runs.
pub(crate) fn read(e: &[u8], m: &Mem) -> Option<Built> {
    let (end, seen_lo, seen_hi) = (u64_at(e, 0)?, u64_at(e, 8)?, u64_at(e, 16)?);
    let (body, nr, nw, ns, np, nl) = (u32_at(e, 24)?, u32_at(e, 28)? as usize, u32_at(e, 32)? as usize, u32_at(e, 36)? as usize, u32_at(e, 40)? as usize, u32_at(e, 44)? as usize);
    let far = u32_at(e, 48)?;
    let nrun = u32_at(e, 52)? as usize;
    if far as usize > nw {
        return None;
    }
    let mut at = 56;
    let mut now = Vec::new();
    for _ in 0..nr {
        let (from, len) = (u64_at(e, at)?, u32_at(e, at + 8)? as usize);
        at += 12;
        let kept = e.get(at..at + len)?;
        now.resize(len, 0);
        m.read_bytes(from, &mut now).ok()?;
        if now != kept {
            return None;
        }
        at += len;
    }
    let mut words = Vec::with_capacity(nw);
    for i in 0..nw {
        words.push(u32_at(e, at + 4 * i)?);
    }
    at += 4 * nw;
    let mut starts = Vec::with_capacity(ns);
    for i in 0..ns {
        starts.push((u32_at(e, at + 12 * i)?, u64_at(e, at + 12 * i + 4)?));
    }
    at += 12 * ns;
    let mut pads = Vec::with_capacity(np);
    for i in 0..np {
        pads.push((u32_at(e, at + 12 * i)?, u64_at(e, at + 12 * i + 4)?));
    }
    at += 12 * np;
    let mut lookups = Vec::with_capacity(nl);
    for i in 0..nl {
        lookups.push(u32_at(e, at + 4 * i)?);
    }
    at += 4 * nl;
    let mut runs = Vec::with_capacity(nrun);
    for i in 0..nrun {
        let w: &[u8; 10] = e.get(at + 10 * i..at + 10 * i + 10)?.try_into().ok()?;
        let of = |i: usize| u16::from_le_bytes([w[2 * i], w[2 * i + 1]]);
        runs.push(Run { first: of(0), many: of(1), general: of(2), low: of(3), record: of(4) != 0 });
    }
    let seen = (seen_lo <= seen_hi).then_some((seen_lo, seen_hi));
    Some(Built { words, starts, end, seen, read: Vec::new(), pads, lookups, counted: None, body, far, runs })
}

/// Keeps a block just made at `rip`, to be written out as the process ends.
/// Nothing if no cache is in use or its bytes cannot be read.
pub fn keep(key: u64, rip: u64, b: &Built, m: &Mem) {
    if !on() || b.counted.is_some() {
        return;
    }
    if let Some(s) = SHARED.get() {
        if !s.keeps {
            return;
        }
        if let Ok(mut new) = NEW.lock() {
            let new = &mut *new;
            new.data.clear();
            new.data.extend_from_slice(&s.program.to_le_bytes());
            new.data.extend_from_slice(&key.to_le_bytes());
            if put(&mut new.data, &mut new.pieces, rip, b, m) {
                s.insert(s.tag(key), &new.data);
            }
            new.data.clear();
        }
        return;
    }
    if let Ok(mut new) = NEW.lock() {
        let new = &mut *new;
        let at = new.data.len();
        if put(&mut new.data, &mut new.pieces, rip, b, m) {
            new.index.push((key, at));
        }
    }
}

/// A block's entry, as `read` takes it. None if its bytes cannot be read.
#[cfg(test)]
pub(crate) fn entry(rip: u64, b: &Built, m: &Mem) -> Option<Vec<u8>> {
    let mut e = Vec::new();
    put(&mut e, &mut Vec::new(), rip, b, m).then_some(e)
}

/// A block's entry written at the end of `e`; false, and `e` as it was, if its
/// bytes cannot be read. `pieces` is room for the pieces. Its length is known
/// before it is written, so `e` grows once, and each list goes in by one loop
/// (R089: written a word at a time, keeping was 650 ns a block).
fn put(e: &mut Vec<u8>, pieces: &mut Vec<(u64, u64)>, rip: u64, b: &Built, m: &Mem) -> bool {
    let begun = e.len();
    self::pieces(rip, b, pieces);
    let guest: usize = pieces.iter().map(|&(from, to)| 12 + (to - from) as usize).sum();
    let (nw, nsp, nl) = (b.words.len(), b.starts.len() + b.pads.len(), b.lookups.len());
    e.reserve(56 + guest + 4 * nw + 12 * nsp + 4 * nl + 10 * b.runs.len());
    let (lo, hi) = b.seen.unwrap_or((1, 0));
    let mut head = [0u8; 56];
    for (i, v) in [b.end, lo, hi].into_iter().enumerate() {
        head[8 * i..8 * i + 8].copy_from_slice(&v.to_le_bytes());
    }
    for (i, v) in [b.body, pieces.len() as u32, nw as u32, b.starts.len() as u32, b.pads.len() as u32, nl as u32].into_iter().enumerate() {
        head[24 + 4 * i..28 + 4 * i].copy_from_slice(&v.to_le_bytes());
    }
    head[48..52].copy_from_slice(&b.far.to_le_bytes());
    head[52..].copy_from_slice(&(b.runs.len() as u32).to_le_bytes());
    e.extend_from_slice(&head);
    for &(from, to) in pieces.iter() {
        let len = (to - from) as usize;
        let mut at = [0u8; 12];
        at[..8].copy_from_slice(&from.to_le_bytes());
        at[8..].copy_from_slice(&(len as u32).to_le_bytes());
        e.extend_from_slice(&at);
        let at = e.len();
        e.resize(at + len, 0);
        if m.read_bytes(from, &mut e[at..]).is_err() {
            e.truncate(begun);
            return false;
        }
    }
    let at = e.len();
    e.resize(at + 4 * nw, 0);
    for (d, w) in e[at..].chunks_exact_mut(4).zip(&b.words) {
        d.copy_from_slice(&w.to_le_bytes());
    }
    let at = e.len();
    e.resize(at + 12 * nsp, 0);
    for (d, (w, a)) in e[at..].chunks_exact_mut(12).zip(b.starts.iter().chain(&b.pads)) {
        d[..4].copy_from_slice(&w.to_le_bytes());
        d[4..].copy_from_slice(&a.to_le_bytes());
    }
    let at = e.len();
    e.resize(at + 4 * nl, 0);
    for (d, l) in e[at..].chunks_exact_mut(4).zip(&b.lookups) {
        d.copy_from_slice(&l.to_le_bytes());
    }
    for r in &b.runs {
        for v in [r.first, r.many, r.general, r.low, r.record as u16] {
            e.extend_from_slice(&v.to_le_bytes());
        }
    }
    true
}

/// Writes out what this process added (as it ends or execs): the file's blocks and
/// the new ones, in a new file renamed over the old. A block another process wrote
/// meanwhile may be lost (the last rename wins): it is made again, never wrong. Not
/// written again for a few blocks more: unless the new are a sixty-fourth of what the
/// file holds, they are made again next time instead (R087).
pub fn save() {
    let Some(k) = KEPT.get() else { return };
    let new = match NEW.lock() {
        Ok(mut new) => std::mem::replace(&mut *new, New::none()),
        Err(_) => return,
    };
    if new.index.is_empty() || new.index.len() * 64 < k.n {
        return;
    }
    let Some((head, parts)) = layout(k.bytes, k.n, &new) else { return };
    let tmp = k.file.with_extension(format!("{}", std::process::id()));
    let written = std::fs::File::create(&tmp).and_then(|f| {
        use std::io::Write;
        let mut f = std::io::BufWriter::with_capacity(1 << 20, f);
        f.write_all(&head)?;
        for part in parts {
            f.write_all(part)?;
        }
        f.flush()
    });
    if written.is_err() || std::fs::rename(&tmp, &k.file).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// How long the entry at the start of `e` is.
fn entry_len(e: &[u8]) -> Option<usize> {
    let (nr, nw, ns, np, nl) = (u32_at(e, 28)? as usize, u32_at(e, 32)? as usize, u32_at(e, 36)? as usize, u32_at(e, 40)? as usize, u32_at(e, 44)? as usize);
    let nrun = u32_at(e, 52)? as usize;
    let mut at = 56;
    for _ in 0..nr {
        at += 12 + u32_at(e, at + 8)? as usize;
    }
    let len = at + 4 * nw + 12 * (ns + np) + 4 * nl + 10 * nrun;
    (len <= e.len()).then_some(len)
}

/// A file of the blocks of the file `b` (holding `n`) and the new ones: its header
/// and index, and the pieces of data to follow it. For a key in both, the new
/// entry: it was made because the file's did not fit the guest's bytes (R087).
/// Mostly the file's data as it lies then the new data, nothing copied; where an
/// entry of the file's is dropped, each entry kept is written on its own, so that
/// what nothing points to is not kept. None if `b` is not whole.
fn layout<'a>(b: &'a [u8], n: usize, new: &'a New) -> Option<(Vec<u8>, Vec<&'a [u8]>)> {
    let start = 16 + 16 * n;
    let old = if n == 0 { &[][..] } else { b.get(start..)? };
    // (key, which: 0 new, 1 the file's, where its entry is in its own data)
    let mut all: Vec<(u64, u8, usize)> = Vec::with_capacity(n + new.index.len());
    for i in 0..n {
        let at = 16 + 16 * i;
        let off = (u64_at(b, at + 8)? as usize).checked_sub(start)?;
        all.push((u64_at(b, at)?, 1, off));
    }
    all.extend(new.index.iter().map(|&(key, at)| (key, 0, at)));
    // Stable: of a key twice, the new entry, and of two new ones the first made.
    all.sort_by_key(|&(key, which, _)| (key, which));
    let had = all.len();
    all.dedup_by_key(|&mut (key, _, _)| key);
    let whole = all.len() == had;
    let data = (16 + 16 * all.len()) as u64;
    let mut head = Vec::with_capacity(16 + 16 * all.len());
    head.extend_from_slice(MAGIC);
    head.extend_from_slice(&(all.len() as u64).to_le_bytes());
    let mut parts = Vec::new();
    let mut off = data;
    for &(key, which, at) in &all {
        let from = if which == 1 { old } else { &new.data[..] };
        let here = if whole {
            data + if which == 1 { 0 } else { old.len() as u64 } + at as u64
        } else {
            let e = from.get(at..)?;
            let len = entry_len(e)?;
            parts.push(&e[..len]);
            off += len as u64;
            off - len as u64
        };
        head.extend_from_slice(&key.to_le_bytes());
        head.extend_from_slice(&here.to_le_bytes());
    }
    if whole {
        parts = vec![old, &new.data[..]];
    }
    Some((head, parts))
}

#[cfg(test)]
pub(crate) fn merged(b: &[u8], n: usize, new: &[(u64, Vec<u8>)]) -> Option<Vec<u8>> {
    let mut each = New::none();
    for (key, e) in new {
        each.index.push((*key, each.data.len()));
        each.data.extend_from_slice(e);
    }
    let (head, parts) = layout(b, n, &each)?;
    Some([&[&head[..]][..], &parts].concat().concat())
}

// ---- the cache shared through the process tree (ADR 0021, point 1 (c); R183) ----

/// The region: a header, a table of `SLOTS` places, then the entries, each written
/// once at the end of what is used. A place is the hash of a block's key (never
/// nothing) and where its entry is in the region; an entry is the program's hash
/// and the block's key, then the block as `put` writes it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const SHARED_MAGIC: u64 = u64::from_le_bytes(*b"r64msh01");
const SHARED_SIZE: usize = 1 << 30;
const SLOTS: usize = 1 << 20;
/// The programs the tree has run, in the header: each its hash and how many times
/// it has begun.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const PROGRAMS_AT: usize = 32;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const PROGRAMS: usize = (4096 - PROGRAMS_AT) / 16;
const TABLE_AT: usize = 4096;
const DATA_AT: usize = TABLE_AT + 16 * SLOTS;
/// How many places are looked at for a key before it is given up.
const PROBES: usize = 64;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct Shared {
    base: *mut u8,
    /// The descriptor, handed to an r64m that `execve` starts (moved if the guest
    /// asks for its number: R184).
    fd: std::sync::atomic::AtomicI32,
    /// The hash of the program's file (its identity), part of each block's key.
    program: u64,
    /// Whether this process looks for blocks and keeps those it makes: not in the
    /// tree's first run of its program, which has none to find, and whose blocks
    /// would cost a program run once (as most are) for nothing (R183).
    keeps: bool,
}

unsafe impl Sync for Shared {}
unsafe impl Send for Shared {}

static SHARED: OnceLock<Shared> = OnceLock::new();

impl Shared {
    fn word(&self, at: usize) -> &std::sync::atomic::AtomicU64 {
        unsafe { &*(self.base.add(at) as *const std::sync::atomic::AtomicU64) }
    }

    /// How many times the tree began this program before this process: one added.
    /// Where the list of programs is full, taken for more than once.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn runs_before(&self) -> u64 {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let mut i = self.program as usize % PROGRAMS;
        for _ in 0..PROGRAMS {
            let at = PROGRAMS_AT + 16 * i;
            match self.word(at).compare_exchange(0, self.program, AcqRel, Acquire) {
                Ok(_) => return self.word(at + 8).fetch_add(1, AcqRel),
                Err(k) if k == self.program => return self.word(at + 8).fetch_add(1, AcqRel),
                Err(_) => i = (i + 1) % PROGRAMS,
            }
        }
        1
    }

    fn tag(&self, key: u64) -> u64 {
        let mut h = self.program ^ 0x9e37_79b9_7f4a_7c15;
        fnv(&mut h, &key.to_le_bytes());
        h | 1
    }

    fn find(&self, key: u64, m: &Mem) -> Option<Built> {
        use std::sync::atomic::Ordering::Acquire;
        let tag = self.tag(key);
        let used = (self.word(16).load(Acquire) as usize).min(SHARED_SIZE);
        let all = unsafe { std::slice::from_raw_parts(self.base as *const u8, used) };
        let mut i = tag as usize & (SLOTS - 1);
        for _ in 0..PROBES {
            let t = self.word(TABLE_AT + 16 * i).load(Acquire);
            if t == 0 {
                return None;
            }
            if t == tag {
                let off = self.word(TABLE_AT + 16 * i + 8).load(Acquire) as usize;
                if off >= DATA_AT {
                    let e = all.get(off..)?;
                    if u64_at(e, 0) == Some(self.program) && u64_at(e, 8) == Some(key) {
                        if let Some(b) = read(&e[16..], m) {
                            return Some(b);
                        }
                    }
                }
            }
            i = (i + 1) & (SLOTS - 1);
        }
        None
    }

    /// Puts entry `e` in: written where an atomic addition gives room, then a place
    /// claimed for it. Nothing if the region or the places looked at are full.
    fn insert(&self, tag: u64, e: &[u8]) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, Release};
        let len = (e.len() + 7) & !7;
        let off = self.word(16).fetch_add(len as u64, AcqRel) as usize;
        if off < DATA_AT || off + len > SHARED_SIZE {
            return;
        }
        unsafe { std::ptr::copy_nonoverlapping(e.as_ptr(), self.base.add(off), e.len()) };
        let mut i = tag as usize & (SLOTS - 1);
        for _ in 0..PROBES {
            let place = self.word(TABLE_AT + 16 * i);
            let won = match place.compare_exchange(0, tag, AcqRel, Acquire) {
                Ok(_) => true,
                Err(_) => false,
            };
            if won {
                self.word(TABLE_AT + 16 * i + 8).store(off as u64, Release);
                return;
            }
            i = (i + 1) & (SLOTS - 1);
        }
    }
}

/// The descriptor of the shared region, if one is in use: for `execve` to hand on.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn shared_fd() -> Option<i32> {
    SHARED.get().map(|s| s.fd.load(std::sync::atomic::Ordering::Relaxed))
}

/// A copy of descriptor `fd` where the guest's are not (R184), closing on exec, or
/// -1: the soft limit of descriptors, where the hard one is above it and it is not
/// large (raised for the one call), so that it is above every number the guest may
/// have; else `at_least` or above (1000 at the least) where the soft limit is above
/// that.
#[cfg(target_os = "linux")]
fn out_of_the_way(fd: i32, at_least: i32) -> i32 {
    let at_least = at_least.max(1000);
    let mut r: libc::rlimit = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) } != 0 {
        return -1;
    }
    let soft = r.rlim_cur;
    if r.rlim_max > soft && soft < 1 << 16 && soft >= at_least as u64 {
        let raised = libc::rlimit { rlim_cur: soft + 1, rlim_max: r.rlim_max };
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
            let n = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, soft as libc::c_int) };
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &r) };
            if n >= 0 {
                return n;
            }
        }
    }
    if soft > at_least as u64 { unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, at_least) } } else { -1 }
}

/// The guest asks for the shared region's number (`dup2`, `dup3`): it is moved
/// out of the way first (R184).
#[cfg(target_os = "linux")]
pub fn move_shared() {
    let Some(s) = SHARED.get() else { return };
    let old = s.fd.load(std::sync::atomic::Ordering::Relaxed);
    let new = out_of_the_way(old, old + 1);
    if new >= 0 {
        s.fd.store(new, std::sync::atomic::Ordering::Relaxed);
        unsafe { libc::close(old) };
    }
}

/// Opens the region shared through the process tree for `program`: the one named by
/// descriptor `fd` (made by an r64m above this one), or a new one if there is none or
/// it was made by another build of r64m.
#[cfg(target_os = "linux")]
pub fn open_shared(fd: Option<i32>, program: &Path) {
    let (Some(prog), Some(build)) = (identity(program), build()) else { return };
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for v in &prog {
        fnv(&mut h, &v.to_le_bytes());
    }
    let h = h | 1;
    let map = |fd: i32| {
        let p = unsafe { libc::mmap(std::ptr::null_mut(), SHARED_SIZE, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0) };
        (p != libc::MAP_FAILED).then_some(p as *mut u8)
    };
    let given = fd.and_then(|fd| {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 || st.st_size as usize != SHARED_SIZE {
            return None;
        }
        let base = map(fd)?;
        let s = Shared { base, fd: fd.into(), program: h, keeps: false };
        if s.word(0).load(std::sync::atomic::Ordering::Acquire) == SHARED_MAGIC && s.word(8).load(std::sync::atomic::Ordering::Acquire) == build {
            Some(s)
        } else {
            unsafe { libc::munmap(base as *mut libc::c_void, SHARED_SIZE) };
            None
        }
    });
    // The descriptor was left open across `execve` for this r64m: closed on the next
    // one again. (If it is not used, `main` closes it.)
    if let (Some(fd), true) = (fd, given.is_some()) {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let s = given.or_else(|| {
        let made = unsafe { libc::memfd_create(c"r64m".as_ptr(), libc::MFD_CLOEXEC) };
        if made < 0 {
            return None;
        }
        // Out of the way of the numbers a program takes for itself, or none.
        let fd = out_of_the_way(made, 1000);
        unsafe { libc::close(made) };
        if fd < 0 {
            return None;
        }
        if unsafe { libc::ftruncate(fd, SHARED_SIZE as libc::off_t) } != 0 {
            unsafe { libc::close(fd) };
            return None;
        }
        let Some(base) = map(fd) else {
            unsafe { libc::close(fd) };
            return None;
        };
        let s = Shared { base, fd: fd.into(), program: h, keeps: false };
        s.word(16).store(DATA_AT as u64, std::sync::atomic::Ordering::Relaxed);
        s.word(8).store(build, std::sync::atomic::Ordering::Relaxed);
        s.word(0).store(SHARED_MAGIC, std::sync::atomic::Ordering::Release);
        Some(s)
    });
    if let Some(mut s) = s {
        s.keeps = s.runs_before() > 0;
        let _ = SHARED.set(s);
    }
}
