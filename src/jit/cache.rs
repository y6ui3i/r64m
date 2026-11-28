//! Translations kept from one process to the next (ADR 0021, R084).
//!
//! With `R64M_CACHE=dir` (handed on to children as r64m's option `--cache`), a
//! process reads one file at its start: the one for its program file and r64m's own
//! build. It holds blocks as the translator gave them (`Built`), each with the
//! guest's bytes it was made from. A kept block is used only if those bytes are the
//! guest's now, byte for byte. The blocks a process made that the file did not have
//! are added as it ends or execs: a new file is written and renamed over the old.
//!
//! A file: `MAGIC`, how many blocks, where the index begins; the entries, in any
//! order; then the index, a (key, offset) for each block in the order of the keys.
//! The index is last so that a process can write its new entries into its new file
//! as it makes them, before the index is known (R091); the old file's entries go
//! after them, as they lay (R087).

use super::translate::Built;
use crate::mem::Mem;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

const MAGIC: &[u8; 8] = b"r64mtc04";
/// The header: `MAGIC`, how many blocks, where the index begins.
const HEAD: usize = 24;
/// How much of the new entries is held before it is written to the new file (R091).
const ROOM: usize = 256 << 10;
/// A new file left this long by a process that did not end (it was killed) is
/// removed by the next process to save (R091).
const LEFT: std::time::Duration = std::time::Duration::from_secs(600);

/// The cache of this process: where its file is, and what the file held when the
/// process began (mapped, never written; a rename by another leaves it as it was).
struct Kept {
    file: PathBuf,
    /// The file's bytes, or none if there was no file yet.
    bytes: &'static [u8],
    /// How many blocks the file holds.
    n: usize,
}

static KEPT: OnceLock<Kept> = OnceLock::new();

/// The blocks made in this process that the file did not have. Their entries go
/// into `buf`, one after another as they will lie in the file, and each time it is
/// full into the process's new file, just after its header (R091: held in fresh
/// memory to the end, they cost the kernel its faulting, zeroing and unmapping).
pub(crate) struct New {
    buf: Vec<u8>,
    /// How many bytes of entries are in the new file already.
    written: usize,
    /// The new file, once anything is written to it. It is opened for each write and
    /// closed again: r64m holds no descriptor that the guest could close or take.
    tmp: Option<PathBuf>,
    /// The new file could not be written: nothing more is kept in this process.
    broken: bool,
    /// Each block's key and where its entry begins among the new entries, in the
    /// order made.
    index: Vec<(u64, usize)>,
    /// The pieces of the block being kept, the same room each time (R089).
    pieces: Vec<(u64, u64)>,
}

impl New {
    const fn none() -> New {
        New { buf: Vec::new(), written: 0, tmp: None, broken: false, index: Vec::new(), pieces: Vec::new() }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl New {
    /// A child of a fork forgets its parent's new blocks and its new file: the
    /// parent writes them.
    pub(crate) fn forget(&mut self) {
        *self = New::none();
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
    KEPT.get().is_some()
}

fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x100_0000_01b3);
    }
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
    let file = dir.join(format!("{h:016x}"));
    let bytes = map(&file).filter(|b| whole(b).is_some()).unwrap_or(&[]);
    let _ = KEPT.set(Kept { file, bytes, n: whole(bytes).unwrap_or(0) });
}

/// How many blocks a file's bytes hold, if they are a whole file of this format:
/// its index where the header says, and nothing after it.
fn whole(b: &[u8]) -> Option<usize> {
    if b.get(..8)? != MAGIC {
        return None;
    }
    let (n, index) = (u64_at(b, 8)? as usize, u64_at(b, 16)? as usize);
    (index >= HEAD && n.checked_mul(16)?.checked_add(index)? == b.len()).then_some(n)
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
    let k = KEPT.get()?;
    find_in(k.bytes, k.n, key, m)
}

/// The same, in a file's bytes `b` that hold `n` blocks.
pub(crate) fn find_in(b: &[u8], n: usize, key: u64, m: &Mem) -> Option<Built> {
    let index = u64_at(b, 16)? as usize;
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let at = index + 16 * mid;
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
/// and the counts of pieces, words, starts, pads and lookups; each piece (where, how
/// long, its bytes); the words, starts, pads and lookups.
pub(crate) fn read(e: &[u8], m: &Mem) -> Option<Built> {
    let (end, seen_lo, seen_hi) = (u64_at(e, 0)?, u64_at(e, 8)?, u64_at(e, 16)?);
    let (body, nr, nw, ns, np, nl) = (u32_at(e, 24)?, u32_at(e, 28)? as usize, u32_at(e, 32)? as usize, u32_at(e, 36)? as usize, u32_at(e, 40)? as usize, u32_at(e, 44)? as usize);
    let mut at = 48;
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
    let seen = (seen_lo <= seen_hi).then_some((seen_lo, seen_hi));
    Some(Built { words, starts, end, seen, read: Vec::new(), pads, lookups, counted: None, body })
}

/// Keeps a block just made at `rip`, to be written out as the process ends.
/// Nothing if no cache is in use or its bytes cannot be read.
pub fn keep(key: u64, rip: u64, b: &Built, m: &Mem) {
    let Some(k) = KEPT.get() else { return };
    if b.counted.is_some() {
        return;
    }
    if let Ok(mut new) = NEW.lock() {
        let new = &mut *new;
        if new.broken {
            return;
        }
        let at = new.written + new.buf.len();
        if put(&mut new.buf, &mut new.pieces, rip, b, m) {
            new.index.push((key, at));
            if new.buf.len() >= ROOM {
                flush(new, &k.file);
            }
        }
    }
}

/// What `new` holds of its entries written to its new file, made (by the name of
/// `file`, this process's and a time's, `O_EXCL`) with room for a header if there is
/// none yet. If it cannot be written, the new file is removed and nothing more is
/// kept.
fn flush(new: &mut New, file: &Path) {
    if new.buf.is_empty() || new.broken {
        return;
    }
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let written = (|| {
        let mut f = match &new.tmp {
            Some(tmp) => std::fs::OpenOptions::new().append(true).open(tmp)?,
            None => {
                let when = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
                let tmp = file.with_extension(format!("{}.{when}", std::process::id()));
                let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
                new.tmp = Some(tmp);
                f.write_all(&[0; HEAD])?;
                f
            }
        };
        f.write_all(&new.buf)
    })();
    match written {
        Ok(()) => {
            new.written += new.buf.len();
            new.buf.clear();
        }
        Err(_) => {
            if let Some(tmp) = new.tmp.take() {
                let _ = std::fs::remove_file(tmp);
            }
            *new = New { broken: true, ..New::none() };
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
    e.reserve(48 + guest + 4 * nw + 12 * nsp + 4 * nl);
    let (lo, hi) = b.seen.unwrap_or((1, 0));
    let mut head = [0u8; 48];
    for (i, v) in [b.end, lo, hi].into_iter().enumerate() {
        head[8 * i..8 * i + 8].copy_from_slice(&v.to_le_bytes());
    }
    for (i, v) in [b.body, pieces.len() as u32, nw as u32, b.starts.len() as u32, b.pads.len() as u32, nl as u32].into_iter().enumerate() {
        head[24 + 4 * i..28 + 4 * i].copy_from_slice(&v.to_le_bytes());
    }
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
    true
}

/// Writes out what this process added (as it ends or execs): the new entries
/// already in its new file, the file's blocks after them and the index, and the new
/// file renamed over the old. A block another process wrote meanwhile may be lost
/// (the last rename wins): it is made again, never wrong. Not written for a few
/// blocks more: unless the new are a sixty-fourth of what the file holds, they are
/// made again next time instead (R087).
pub fn save() {
    let Some(k) = KEPT.get() else { return };
    let mut new = match NEW.lock() {
        Ok(mut new) => std::mem::replace(&mut *new, New::none()),
        Err(_) => return,
    };
    let worth = !new.index.is_empty() && new.index.len() * 64 >= k.n;
    if worth {
        flush(&mut new, &k.file);
    }
    let Some(tmp) = new.tmp.take() else { return };
    if !worth || new.broken || finish(&k.file, k.bytes, k.n, &new, &tmp).is_none() {
        let _ = std::fs::remove_file(&tmp);
    }
    sweep(&k.file);
}

/// The new file `tmp` (its header's room, then `new`'s entries) made whole with the
/// old file `b` (holding `n`) and renamed over `file`. Where an entry of the old
/// file's is dropped, the entries kept are written to another file instead, and
/// `tmp` is left to be removed.
fn finish(file: &Path, b: &[u8], n: usize, new: &New, tmp: &Path) -> Option<()> {
    use std::os::unix::fs::FileExt;
    let (all, whole) = plan(b, n, &new.index)?;
    if whole {
        let (old, index) = (old_entries(b, n)?, index_whole(&all, new.written)?);
        let f = std::fs::OpenOptions::new().write(true).open(tmp).ok()?;
        let at = (HEAD + new.written) as u64;
        f.write_all_at(old, at).ok()?;
        f.write_all_at(&index, at + old.len() as u64).ok()?;
        f.write_all_at(&header(all.len(), HEAD + new.written + old.len()), 0).ok()?;
        drop(f);
        return std::fs::rename(tmp, file).ok();
    }
    let mapped = map(tmp)?;
    let data = mapped.get(HEAD..HEAD + new.written)?;
    let (parts, index) = compact(b, n, &all, data)?;
    let other = tmp.with_extension(format!("{}.x", tmp.extension()?.to_str()?));
    let written = std::fs::File::create(&other).and_then(|f| {
        use std::io::Write;
        let mut f = std::io::BufWriter::with_capacity(1 << 20, f);
        f.write_all(&header(all.len(), HEAD + parts.iter().map(|p| p.len()).sum::<usize>()))?;
        for part in &parts {
            f.write_all(part)?;
        }
        f.write_all(&index)?;
        f.flush()
    });
    unsafe { libc::munmap(mapped.as_ptr() as *mut libc::c_void, mapped.len()) };
    if written.is_err() || std::fs::rename(&other, file).is_err() {
        let _ = std::fs::remove_file(&other);
    }
    None
}

/// Removes new files that processes killed before they saved left behind, any
/// program's (R091: a server stopped by a signal never saves): by their names (a
/// file's, sixteen hex digits, then a dot) and their age.
fn sweep(file: &Path) {
    let Some(dir) = file.parent() else { return };
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let left = |n: &str| n.len() > 17 && n.as_bytes()[16] == b'.' && n[..16].bytes().all(|b| b.is_ascii_hexdigit());
    for e in entries.flatten() {
        if e.file_name().to_str().is_some_and(left) && e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > LEFT)) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn header(n: usize, index: usize) -> [u8; HEAD] {
    let mut h = [0u8; HEAD];
    h[..8].copy_from_slice(MAGIC);
    h[8..16].copy_from_slice(&(n as u64).to_le_bytes());
    h[16..].copy_from_slice(&(index as u64).to_le_bytes());
    h
}

/// The old file's entries, as they lie between its header and its index.
fn old_entries(b: &[u8], n: usize) -> Option<&[u8]> {
    if n == 0 {
        return Some(&[]);
    }
    b.get(HEAD..u64_at(b, 16)? as usize)
}

/// How long the entry at the start of `e` is.
fn entry_len(e: &[u8]) -> Option<usize> {
    let (nr, nw, ns, np, nl) = (u32_at(e, 28)? as usize, u32_at(e, 32)? as usize, u32_at(e, 36)? as usize, u32_at(e, 40)? as usize, u32_at(e, 44)? as usize);
    let mut at = 48;
    for _ in 0..nr {
        at += 12 + u32_at(e, at + 8)? as usize;
    }
    let len = at + 4 * nw + 12 * (ns + np) + 4 * nl;
    (len <= e.len()).then_some(len)
}

/// The blocks of the file `b` (holding `n`) and the new ones (`new`: key, where
/// among the new entries), in the order of the keys, each once: (key, which, where
/// among its own entries), which 0 for a new one and 1 for the file's. For a key in
/// both, the new entry: it was made because the file's did not fit the guest's bytes
/// (R087). And whether none was dropped. None if `b` is not whole.
fn plan(b: &[u8], n: usize, new: &[(u64, usize)]) -> Option<(Vec<(u64, u8, usize)>, bool)> {
    let index = if n == 0 { 0 } else { u64_at(b, 16)? as usize };
    let mut all: Vec<(u64, u8, usize)> = Vec::with_capacity(n + new.len());
    for i in 0..n {
        let at = index + 16 * i;
        let off = (u64_at(b, at + 8)? as usize).checked_sub(HEAD)?;
        all.push((u64_at(b, at)?, 1, off));
    }
    all.extend(new.iter().map(|&(key, at)| (key, 0, at)));
    // Stable: of a key twice, the new entry, and of two new ones the first made.
    all.sort_by_key(|&(key, which, _)| (key, which));
    let had = all.len();
    all.dedup_by_key(|&mut (key, _, _)| key);
    let whole = all.len() == had;
    Some((all, whole))
}

/// The index of a file of the new entries (`len` bytes of them) and then the old
/// file's, as they lay.
fn index_whole(all: &[(u64, u8, usize)], len: usize) -> Option<Vec<u8>> {
    let mut index = Vec::with_capacity(16 * all.len());
    for &(key, which, at) in all {
        let here = HEAD + if which == 1 { len } else { 0 } + at;
        index.extend_from_slice(&key.to_le_bytes());
        index.extend_from_slice(&(here as u64).to_le_bytes());
    }
    Some(index)
}

/// The entries kept, each on its own in the order of the keys, and their index:
/// what nothing points to is not kept (R087).
fn compact<'a>(b: &'a [u8], n: usize, all: &[(u64, u8, usize)], new: &'a [u8]) -> Option<(Vec<&'a [u8]>, Vec<u8>)> {
    let old = old_entries(b, n)?;
    let (mut parts, mut index) = (Vec::with_capacity(all.len()), Vec::with_capacity(16 * all.len()));
    let mut off = HEAD;
    for &(key, which, at) in all {
        let e = (if which == 1 { old } else { new }).get(at..)?;
        let len = entry_len(e)?;
        parts.push(&e[..len]);
        index.extend_from_slice(&key.to_le_bytes());
        index.extend_from_slice(&(off as u64).to_le_bytes());
        off += len;
    }
    Some((parts, index))
}

/// The file that `save` would write from the file `b` (holding `n`) and the new
/// entries `new`, in memory.
#[cfg(test)]
pub(crate) fn merged(b: &[u8], n: usize, new: &[(u64, Vec<u8>)]) -> Option<Vec<u8>> {
    let (mut data, mut at) = (Vec::new(), Vec::new());
    for (key, e) in new {
        at.push((*key, data.len()));
        data.extend_from_slice(e);
    }
    let (all, none_dropped) = plan(b, n, &at)?;
    let (parts, index) = if none_dropped { (vec![&data[..], old_entries(b, n)?], index_whole(&all, data.len())?) } else { compact(b, n, &all, &data)? };
    let len: usize = parts.iter().map(|p| p.len()).sum();
    let file = [&header(all.len(), HEAD + len)[..], &parts.concat(), &index].concat();
    assert_eq!(whole(&file), Some(all.len()));
    Some(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `finish` on disk, with the new entries in the new file as `flush` leaves them:
    /// a first file, a second process adding to it, and one whose entry replaces
    /// one of the file's (written on its own).
    #[test]
    fn the_new_file_is_made_whole_where_it_lies() {
        let dir = std::env::temp_dir().join(format!("r64m-cache-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("0123456789abcdef");
        // Entries need only be of the shape `entry_len` reads: no pieces, `words` words.
        let entry = |words: u32, fill: u8| {
            let mut e = vec![0u8; 48];
            e[32..36].copy_from_slice(&words.to_le_bytes());
            e.extend(std::iter::repeat_n(fill, 4 * words as usize));
            e
        };
        let saved = |b: &[u8], n: usize, new: &[(u64, Vec<u8>)]| {
            let mut each = New::none();
            for (key, e) in new {
                each.index.push((*key, each.buf.len()));
                each.buf.extend_from_slice(e);
            }
            flush(&mut each, &file);
            let made = each.tmp.take().unwrap();
            if finish(&file, b, n, &each, &made).is_none() {
                std::fs::remove_file(&made).unwrap();
            }
            let back = std::fs::read(&file).unwrap();
            assert_eq!(back, merged(b, n, new).unwrap(), "as merged says");
            back
        };
        let first = saved(&[], 0, &[(8, entry(2, 1)), (4, entry(1, 2))]);
        assert_eq!(whole(&first), Some(2));
        let second = saved(&first, 2, &[(12, entry(3, 3))]);
        assert_eq!(whole(&second), Some(3));
        let third = saved(&second, 3, &[(8, entry(1, 4))]);
        assert_eq!(whole(&third), Some(3));
        assert_eq!(third.len(), second.len() - entry(2, 1).len() + entry(1, 4).len(), "the replaced entry's bytes gone");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no new file left");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
