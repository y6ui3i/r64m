//! The system calls that are handed to the host's kernel (ADR 0017, point 1), and the
//! processes (point 2). For a Linux host only.
//!
//! A call's number is x86-64's and is made arm64's; where arm64 has only the form
//! that takes a directory (`openat` for `open`), that form is used with "the working
//! directory". A pointer is `base + g`, and nothing is not a pointer; whether the
//! memory there may be read or written is the kernel's to find, since r64m's own
//! protection of it is the guest's (ADR 0008). Only that it lies in the guest's
//! reservation is seen to here. A structure laid out differently on the two is
//! written over: `stat` is the one so far.

use super::{open_flags, Sys, EFAULT, EINVAL, ENOSYS};
use crate::cpu::{Cpu, RSP};
use crate::mem::Mem;
use libc::c_long;
use std::ffi::CString;

const EACCES: u64 = 13;
const ENOEXEC: u64 = 8;
const ENOENT: u64 = 2;
const ENAMETOOLONG: u64 = 36;
const E2BIG: u64 = 7;
const AT_FDCWD: u64 = -100i64 as u64;

/// The host's own error of the call just made.
pub fn errno() -> u64 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(5) as u64
}

thread_local! {
    /// Whether the guest's call being answered is one that waits (`call`).
    static WAITS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// A sleep cut short that restart_syscall goes on with (R189): the kernel's
    /// restart block.
    static RESTART: std::cell::Cell<Option<Restart>> = const { std::cell::Cell::new(None) };
}

/// What answers for a call that is to be made again from its SYSCALL instruction,
/// the A register set already (R189): not an error of the kernel's.
pub const AGAIN: u64 = u64::MAX - 1;

/// A sleep of nanosleep or clock_nanosleep, cut short (R189).
#[derive(Clone, Copy)]
struct Restart {
    clock: i32,
    /// To an absolute time (TIMER_ABSTIME), as asked; else relative.
    absolute: bool,
    /// When it ends, in nanoseconds of `clock`.
    end: i128,
    /// Where the guest asked the time left to be written (relative only).
    rem: u64,
    /// The number a stop in it shows: the call's, or restart_syscall's once a
    /// stop has shown it cut short.
    shown: u64,
}

/// The time of a clock in nanoseconds, if the host has it.
fn now(clock: i32) -> Option<i128> {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    (unsafe { libc::clock_gettime(clock, &mut t) } == 0).then(|| t.tv_sec as i128 * 1_000_000_000 + t.tv_nsec as i128)
}

fn timespec_of(ns: i128) -> [u8; 16] {
    let ns = ns.max(0);
    let mut t = [0u8; 16];
    t[0..8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_le_bytes());
    t[8..16].copy_from_slice(&((ns % 1_000_000_000) as i64).to_le_bytes());
    t
}

/// nanosleep (`number` 35, on CLOCK_MONOTONIC) or clock_nanosleep (230), the
/// request at `req`, the time left at `rem` (R189). Cut short with no handler to
/// enter, it is started again as the kernel does, until the time it was to end:
/// a relative one by restart_syscall, one to an absolute time as it was; with
/// none to stop the thread either (a signal of r64m's own), unseen.
#[allow(clippy::too_many_arguments)]
fn sleep(c: &mut Cpu, m: &mut Mem, s: &Sys, number: u64, clock: i32, absolute: bool, req: u64, rem: u64) -> Result<u64, u64> {
    let mut t = [0u8; 16];
    m.read_bytes(req, &mut t).map_err(|_| EFAULT)?;
    let asked = i64::from_le_bytes(t[0..8].try_into().expect("eight")) as i128 * 1_000_000_000 + i64::from_le_bytes(t[8..16].try_into().expect("eight")) as i128;
    let rem = if absolute { 0 } else { rem };
    // What the guest had where the time left goes, put back if a signal of r64m's
    // own cut the sleep short: the kernel writes it only when the guest sees the cut.
    let mut had = [0u8; 16];
    let had = (rem != 0 && m.read_bytes(rem, &mut had).is_ok()).then_some(had);
    let start = if absolute { Some(0) } else { now(clock) };
    let result = if number == 35 {
        raw(libc::SYS_nanosleep, [p(m, req)?, p(m, rem)?, 0, 0, 0, 0])
    } else {
        raw(libc::SYS_clock_nanosleep, [clock as u64, if absolute { libc::TIMER_ABSTIME as u64 } else { 0 }, p(m, req)?, p(m, rem)?, 0, 0])
    };
    match (result, start) {
        (Err(e), Some(start)) if e == libc::EINTR as u64 => {
            let r = Restart { clock, absolute, end: start + asked, rem, shown: number };
            cut(c, m, s, r, number, had)
        }
        (result, _) => result,
    }
}

/// A sleep cut short (R189), the call shown at a stop as `shown`: what the guest is
/// to see.
fn cut(c: &mut Cpu, m: &mut Mem, s: &Sys, mut r: Restart, shown: u64, had: Option<[u8; 16]>) -> Result<u64, u64> {
    let left = |m: &mut Mem, r: &Restart| {
        if r.rem != 0 {
            let at = now(r.clock).unwrap_or(r.end);
            let _ = m.write_bytes(r.rem, &timespec_of(r.end - at));
        }
    };
    let put_back = |m: &mut Mem, r: &Restart| {
        if let Some(had) = had {
            let _ = m.write_bytes(r.rem, &had);
        }
    };
    match super::signal::after_cut(s) {
        // A handler to enter: EINTR, SA_RESTART or not, and the time left.
        super::signal::Cut::Handler => {
            left(m, &r);
            Err(libc::EINTR as u64)
        }
        // A stop to come (a tracer's), or a tracer's taking the thread unseen: the
        // thread goes back to its SYSCALL instruction, restart_syscall's number
        // in the A register or the call's own.
        super::signal::Cut::Stop(seen) => {
            if seen { left(m, &r) } else { put_back(m, &r) }
            if r.absolute {
                super::trace::cut_short_as(shown, super::trace::ERESTARTNOHAND, shown);
                c.reg[0] = shown;
            } else {
                super::trace::cut_short_as(shown, super::trace::ERESTART_RESTARTBLOCK, 219);
                c.reg[0] = 219;
                r.shown = if seen { 219 } else { shown };
                RESTART.set(Some(r));
            }
            Err(AGAIN)
        }
        // Nothing the guest sees: it sleeps on.
        super::signal::Cut::Nothing => {
            put_back(m, &r);
            slept_on(c, m, s, r, had)
        }
    }
}

/// A stop shows the thread in a sleep cut short unseen (by a tracer's SEIZE): the
/// guest sees the cut from here, and the time left is written then, as the
/// kernel writes it when it cuts a sleep short for a stop (R190).
pub fn sleep_seen(m: &mut Mem) {
    let Some(mut r) = RESTART.get() else { return };
    if r.shown == 219 {
        return;
    }
    if r.rem != 0 {
        let at = now(r.clock).unwrap_or(r.end);
        let _ = m.write_bytes(r.rem, &timespec_of(r.end - at));
    }
    r.shown = 219;
    RESTART.set(Some(r));
}

/// A sleep cut short, slept on to its end (R189).
fn slept_on(c: &mut Cpu, m: &mut Mem, s: &Sys, r: Restart, had: Option<[u8; 16]>) -> Result<u64, u64> {
    let result = if r.absolute {
        let t = timespec_of(r.end);
        raw(libc::SYS_clock_nanosleep, [r.clock as u64, libc::TIMER_ABSTIME as u64, t.as_ptr() as u64, 0, 0, 0])
    } else {
        let left = r.end - now(r.clock).unwrap_or(r.end);
        if left <= 0 {
            return Ok(0);
        }
        let t = timespec_of(left);
        raw(libc::SYS_clock_nanosleep, [r.clock as u64, 0, t.as_ptr() as u64, p(m, r.rem)?, 0, 0])
    };
    match result {
        // Cut short again, or not begun over a signal noted.
        Err(e) if e == libc::EINTR as u64 || e == NOT_MADE => cut(c, m, s, r, r.shown, had),
        result => result,
    }
}

/// What `raw` answers for a call that waits and was not made because a signal had
/// been noted for the thread since r64m last looked (R066): not an error of the
/// kernel's. The guest's call is begun again after the signal's handler.
pub const NOT_MADE: u64 = u64::MAX;

/// One call of the host's kernel by its own number.
fn raw(number: c_long, a: [u64; 6]) -> Result<u64, u64> {
    if WAITS.get() {
        return match unsafe { super::signal::call_unless_noted(super::signal::look_word(), number as u64, &a) } {
            super::signal::NOT_MADE => Err(NOT_MADE),
            n if (-4095..0).contains(&n) => Err(n.unsigned_abs()),
            n => Ok(n as u64),
        };
    }
    match unsafe { libc::syscall(number, a[0], a[1], a[2], a[3], a[4], a[5]) } {
        n if n < 0 => Err(errno()),
        n => Ok(n as u64),
    }
}

/// The host's address of a pointer of the guest's that needs no length: a string, or
/// a structure the kernel knows the size of. Nothing stays nothing.
fn p(m: &Mem, g: u64) -> Result<u64, u64> {
    match g {
        0 => Ok(0),
        g if g >= m.size() => Err(EFAULT),
        g => Ok(m.base() as u64 + g),
    }
}

/// The same for `len` bytes, all of which must lie in the reservation.
fn buf(m: &Mem, g: u64, len: u64) -> Result<u64, u64> {
    if len > m.size() || g > m.size() - len {
        return Err(EFAULT);
    }
    p(m, g)
}

/// A string of the guest's, copied out: for the calls r64m looks at itself.
fn string(m: &Mem, at: u64, most: usize) -> Result<Vec<u8>, u64> {
    let mut bytes = Vec::new();
    loop {
        match m.read_u8(at + bytes.len() as u64).map_err(|_| EFAULT)? {
            0 => return Ok(bytes),
            _ if bytes.len() >= most => return Err(if most <= 4096 { ENAMETOOLONG } else { E2BIG }),
            b => bytes.push(b),
        }
    }
}

/// The strings a list of pointers ended by nothing points at (`argv`, `envp`).
fn strings(m: &Mem, list: u64) -> Result<Vec<CString>, u64> {
    let mut all = Vec::new();
    if list == 0 {
        return Ok(all);
    }
    loop {
        match m.read_u64(list + 8 * all.len() as u64).map_err(|_| EFAULT)? {
            0 => return Ok(all),
            _ if all.len() >= 1 << 16 => return Err(E2BIG),
            at => all.push(CString::new(string(m, at, 1 << 17)?).expect("no zero inside")),
        }
    }
}

/// `stat`'s structure as x86-64 has it, written to the guest from the host's.
fn put_stat(m: &mut Mem, at: u64, st: &libc::stat) -> Result<u64, u64> {
    let mut b = [0u8; 144];
    let fields: [(usize, usize, u64); 16] = [
        (0, 8, st.st_dev),
        (8, 8, st.st_ino),
        (16, 8, st.st_nlink as u64),
        (24, 4, st.st_mode as u64),
        (28, 4, st.st_uid as u64),
        (32, 4, st.st_gid as u64),
        (40, 8, st.st_rdev),
        (48, 8, st.st_size as u64),
        (56, 8, st.st_blksize as u64),
        (64, 8, st.st_blocks as u64),
        (72, 8, st.st_atime as u64),
        (80, 8, st.st_atime_nsec as u64),
        (88, 8, st.st_mtime as u64),
        (96, 8, st.st_mtime_nsec as u64),
        (104, 8, st.st_ctime as u64),
        (112, 8, st.st_ctime_nsec as u64),
    ];
    for (at, n, v) in fields {
        b[at..at + n].copy_from_slice(&v.to_le_bytes()[..n]);
    }
    m.write_bytes(at, &b).map_err(|_| EFAULT)?;
    Ok(0)
}

fn stat_at(m: &mut Mem, dir: u64, path: u64, to: u64, flags: u64) -> Result<u64, u64> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir as i32, p(m, path)? as *const libc::c_char, &mut st, flags as i32) } != 0 {
        return Err(errno());
    }
    put_stat(m, to, &st)
}

/// `readv`, `writev` and their like: the guest's list of pieces made the host's.
fn vector(m: &Mem, number: c_long, fd: u64, list: u64, count: u64, offset: u64) -> Result<u64, u64> {
    if count > 1024 {
        return Err(EINVAL);
    }
    let mut pieces = Vec::with_capacity(count as usize);
    for i in 0..count {
        let at = m.read_u64(list + 16 * i).map_err(|_| EFAULT)?;
        let len = m.read_u64(list + 16 * i + 8).map_err(|_| EFAULT)?;
        pieces.push(libc::iovec { iov_base: buf(m, at, len)? as *mut libc::c_void, iov_len: len as usize });
    }
    raw(number, [fd, pieces.as_ptr() as u64, count, offset, 0, 0])
}

/// The `ioctl`s that are handed on: those of a terminal and of a descriptor whose
/// argument is nothing, a number, or a structure the two kernels lay out alike.
fn ioctl(m: &mut Mem, fd: u64, request: u64, arg: u64) -> Result<u64, u64> {
    // The kernel's command is an `unsigned int`: what is above it is not looked
    // at (R153: musl gives it as an `int`, and one with its top bit set, such as
    // TIOCGPTN's, came with 32 more bits set and was not known).
    let request = request & 0xffff_ffff;
    match request {
        // TCGETS, TCSETS, TCSETSW, TCSETSF, TIOCGPGRP, TIOCSPGRP, TIOCGWINSZ,
        // TIOCSWINSZ, FIONREAD, FIONBIO, FIOASYNC; and of a pseudo-terminal's first
        // side, TIOCGPTN and TIOCSPTLCK (its number, and its lock: `ptsname`,
        // `unlockpt`; apt makes one for dpkg: R065).
        0x5401..=0x5404 | 0x540f | 0x5410 | 0x5413 | 0x5414 | 0x541b | 0x5421 | 0x5452 | 0x8004_5430 | 0x4004_5431 => raw(libc::SYS_ioctl, [fd, request, p(m, arg)?, 0, 0, 0]),
        // FIONCLEX, FIOCLEX.
        0x5450 | 0x5451 => raw(libc::SYS_ioctl, [fd, request, 0, 0, 0, 0]),
        // A terminal's whose argument is a number or nothing (R153): TCSBRK,
        // TCXONC, TCFLSH, TIOCEXCL, TIOCNXCL, TIOCSCTTY, TIOCCONS, TIOCNOTTY,
        // TCSBRKP, TIOCSBRK, TIOCCBRK, TIOCVHANGUP.
        0x5409..=0x540e | 0x541d | 0x5422 | 0x5425 | 0x5427 | 0x5428 | 0x5437 => raw(libc::SYS_ioctl, [fd, request, arg, 0, 0, 0]),
        // TIOCGPTPEER: the other side opened, with the flags of `open`.
        0x5441 => raw(libc::SYS_ioctl, [fd, request, open_flags(arg, true), 0, 0, 0]),
        // A terminal's whose argument is a place for a number or a structure the
        // two lay out alike (R153): TCGETA to TCSETAF, TIOCOUTQ (SIOCOUTQ),
        // TIOCSTI, TIOCMGET to TIOCSSOFTCAR, TIOCPKT, TIOCSETD, TIOCGETD,
        // TIOCGSID, TIOCGLCKTRMIOS, TIOCSLCKTRMIOS, TIOCGPKT, TIOCGEXCL, TCGETS2 to
        // TCSETSF2; FIOQSIZE, FIBMAP, FIGETBSZ.
        0x5405..=0x5408 | 0x5411 | 0x5412 | 0x5415..=0x541a | 0x5420 | 0x5423 | 0x5424 | 0x5429 | 0x5456 | 0x5457 | 0x8004_5438 | 0x8004_5440
        | 0x802c_542a | 0x402c_542b..=0x402c_542d | 0x5460 | 1 | 2 => raw(libc::SYS_ioctl, [fd, request, p(m, arg)?, 0, 0, 0]),
        // The network's devices', of a `struct ifreq` with no pointer in it
        // (R153): SIOCATMARK, SIOCGSTAMP, SIOCGSTAMPNS, SIOCGIFNAME,
        // SIOCGIFFLAGS, SIOCSIFFLAGS, SIOCGIFADDR, SIOCGIFDSTADDR, SIOCGIFBRDADDR,
        // SIOCGIFNETMASK, SIOCGIFMETRIC, SIOCGIFMTU, SIOCGIFHWADDR, SIOCGIFINDEX,
        // SIOCGIFTXQLEN, SIOCGIFMAP.
        0x8905..=0x8907 | 0x8910 | 0x8913..=0x8915 | 0x8917 | 0x8919 | 0x891b | 0x891d | 0x8921 | 0x8927 | 0x8933 | 0x8942 | 0x8970 => {
            raw(libc::SYS_ioctl, [fd, request, p(m, arg)?, 0, 0, 0])
        }
        // SIOCGIFCONF: the list of devices into a buffer of the guest's, whose
        // place is in the structure: the structure is the host's, the buffer the
        // guest's, and its length written back.
        0x8912 => {
            let len = m.read_u32(arg).map_err(|_| EFAULT)?;
            let at = m.read_u64(arg + 8).map_err(|_| EFAULT)?;
            let host = if at == 0 { 0 } else { buf(m, at, len as u64)? };
            let mut conf = [len as u64, host];
            raw(libc::SYS_ioctl, [fd, request, conf.as_mut_ptr() as u64, 0, 0, 0])?;
            m.write_u32(arg, conf[0] as u32).map_err(|_| EFAULT)?;
            Ok(0)
        }
        _ => Err(super::ENOTTY),
    }
}

/// `fcntl` for copying a descriptor, for its flags and for locks. The flags of an
/// open file (`F_GETFL`, `F_SETFL`) are numbered differently on the two kernels in
/// four places.
fn fcntl(m: &Mem, fd: u64, cmd: u64, arg: u64) -> Result<u64, u64> {
    const F_GETFL: u64 = 3;
    const F_SETFL: u64 = 4;
    let arg = match cmd {
        // F_DUPFD, F_GETFD, F_SETFD, F_DUPFD_CLOEXEC, F_GETFL; F_SETOWN, F_GETOWN.
        0 | 1 | 2 | 1030 | F_GETFL | 8 | 9 => arg,
        F_SETFL => open_flags(arg, true),
        // F_SETSIG, F_GETSIG; F_SETLEASE, F_GETLEASE, F_NOTIFY; F_SETPIPE_SZ,
        // F_GETPIPE_SZ; F_ADD_SEALS, F_GET_SEALS (R135: found by `memfd_create`'s
        // seals, which the test asked and were refused): a number, or nothing.
        // F_DUPFD_QUERY and F_CREATED_QUERY (R153): a descriptor, or nothing.
        10 | 11 | 1024..=1028 | 1031..=1034 => arg,
        // F_GETLK, F_SETLK, F_SETLKW, and the three of locks that are an open
        // file's (F_OFD_GETLK and its kin): a structure that is the same on both.
        // F_SETOWN_EX, F_GETOWN_EX: two numbers. The four of hints about how
        // long what is written will live: a word.
        5..=7 | 36..=38 | 15 | 16 | 1035..=1038 => p(m, arg)?,
        _ => return Err(EINVAL),
    };
    let done = raw(libc::SYS_fcntl, [fd, cmd, arg, 0, 0, 0])?;
    Ok(if cmd == F_GETFL { open_flags(done, false) } else { done })
}

/// A file of the process's own in `/proc` that is to be the guest's, not r64m's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Own {
    /// The list of its mappings (R097).
    Maps,
    /// The auxiliary vector it was started with.
    Auxv,
    /// What the kernel says of it, with its signals the guest's (R154): blocked,
    /// ignored and caught are r64m's on the host.
    Status,
    /// Its arguments, from its own memory (R155).
    Cmdline,
    /// How much memory it has, the first number the guest's (R159).
    Statm,
    /// Its memory, at the guest's addresses (R155): the host's file, whose places
    /// r64m moves by the base.
    Mem,
    /// The machine's processors, as x86-64's and as r64m's CPUID says them (R155).
    CpuInfo,
    /// The kernel's architecture: x86_64 (R155).
    Arch,
}

/// Which of the process's own files in `/proc` a path is, if it is one: by `self`,
/// `thread-self` or the process's number, the process's or one of its threads'.
fn own_file(path: &[u8]) -> Option<Own> {
    match path {
        b"/proc/cpuinfo" => return Some(Own::CpuInfo),
        b"/proc/sys/kernel/arch" => return Some(Own::Arch),
        _ => {}
    }
    let rest = path.strip_prefix(b"/proc/").and_then(|rest| std::str::from_utf8(rest).ok())?;
    let mut parts = rest.split('/');
    let who = parts.next().unwrap_or("");
    if !(who == "self" || who == "thread-self" || who.parse::<u32>().is_ok_and(|n| n == std::process::id())) {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    let name = match rest.as_slice() {
        [name] => name,
        ["task", tid, name] if !tid.is_empty() && tid.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => return None,
    };
    match *name {
        "maps" => Some(Own::Maps),
        "auxv" => Some(Own::Auxv),
        "status" => Some(Own::Status),
        "cmdline" => Some(Own::Cmdline),
        "statm" => Some(Own::Statm),
        "mem" => Some(Own::Mem),
        _ => None,
    }
}

/// Whether a path is the file `name` in `/proc` of a process (or one of its
/// threads) this one traces for the guest (R186): the process's number.
fn tracee_file(path: &[u8], name: &str) -> Option<i32> {
    let rest = std::str::from_utf8(path.strip_prefix(b"/proc/")?).ok()?;
    let parts: Vec<&str> = rest.split('/').collect();
    let (who, last) = match parts.as_slice() {
        [who, last] => (*who, *last),
        [who, "task", tid, last] if tid.parse::<i32>().is_ok() => (*tid, *last),
        _ => return None,
    };
    let pid = who.parse::<i32>().ok()?;
    (last == name && super::trace::is_tracee(pid)).then_some(pid)
}

/// `open` and `openat`. The list of the process's own mappings (R097) and its
/// auxiliary vector are the guest's, not r64m's: written into a file of memory, and
/// that opened.
fn open(m: &mut Mem, s: &Sys, dir: u64, path: u64, flags: u64, mode: u64) -> Result<u64, u64> {
    let name = string(m, path, 4096)?;
    // A tracee's auxiliary vector (R186): its guest's, as a debugger finds where
    // the program and the vDSO are by it.
    if let Some(text) = tracee_file(&name, "auxv").and_then(super::trace::auxv_of) {
        return as_file(c"auxv", &text, flags);
    }
    let Some(own) = own_file(&name) else {
        let fd = raw(libc::SYS_openat, [dir, p(m, path)?, open_flags(flags, true), mode, 0, 0])?;
        // A tracee's memory (R186), at its guest's addresses as this one's is.
        if let Some(pid) = tracee_file(&name, "mem") {
            s.proc().mem_fds.insert(fd as i32, pid);
        }
        return Ok(fd);
    };
    if own == Own::Mem {
        let fd = raw(libc::SYS_openat, [dir, p(m, path)?, open_flags(flags, true), mode, 0, 0])?;
        s.proc().mem_fds.insert(fd as i32, 0);
        return Ok(fd);
    }
    let text = match own {
        Own::Maps => {
            m.sync();
            let heap = {
                let p = s.proc();
                (p.brk_start, p.brk)
            };
            let host = std::fs::read_to_string("/proc/self/maps").map_err(|e| e.raw_os_error().map_or(EFAULT, |n| n as u64))?;
            super::maps_text(m.regions(), &host, m.base() as u64, m.size(), heap, m.size() - super::PAGE - 1, &s.proc().names.clone()).into_bytes()
        }
        Own::Auxv => s.proc().auxv.clone(),
        Own::Cmdline => {
            let (from, to) = s.args_at;
            let mut bytes = vec![0u8; to.saturating_sub(from) as usize];
            m.read_bytes(from, &mut bytes).map(|()| bytes).unwrap_or_default()
        }
        Own::CpuInfo => cpuinfo().into_bytes(),
        Own::Statm => {
            let host = std::fs::read_to_string("/proc/self/statm").map_err(|e| e.raw_os_error().map_or(EFAULT, |n| n as u64))?;
            let (all, _) = super::guest_vm(m, 0, 0);
            let rest = host.split_once(' ').map_or("", |(_, rest)| rest);
            format!("{} {rest}", all / super::PAGE).into_bytes()
        }
        Own::Arch => b"x86_64\n".to_vec(),
        Own::Mem => unreachable!("opened above"),
        Own::Status => {
            let host = std::fs::read_to_string("/proc/thread-self/status").map_err(|e| e.raw_os_error().map_or(EFAULT, |n| n as u64))?;
            let actions = s.proc().actions;
            let set = |f: &dyn Fn(u64) -> bool| (1..=64u64).filter(|&n| f(actions[n as usize][0])).fold(0u64, |all, n| all | 1 << (n - 1));
            let (ignored, caught) = (set(&|h| h == 1), set(&|h| h > 1));
            let vm = super::guest_vm(m, 0, 0);
            host.lines()
                .map(|line| match line.split_once(':').map(|(k, _)| k) {
                    Some("SigBlk") => format!("SigBlk:\t{:016x}", s.blocked),
                    Some("SigIgn") => format!("SigIgn:\t{ignored:016x}"),
                    Some("SigCgt") => format!("SigCgt:\t{caught:016x}"),
                    // How much memory: the guest's (R159).
                    Some("VmSize") => format!("VmSize:\t{:>8} kB", vm.0 / 1024),
                    Some("VmData") => format!("VmData:\t{:>8} kB", vm.1 / 1024),
                    _ => line.to_string(),
                })
                .fold(String::new(), |all, line| all + &line + "\n")
                .into_bytes()
        }
    };
    let name = match own {
        Own::Maps => c"maps",
        Own::Auxv => c"auxv",
        Own::Status => c"status",
        Own::Cmdline => c"cmdline",
        Own::Statm => c"statm",
        Own::CpuInfo => c"cpuinfo",
        Own::Arch | Own::Mem => c"arch",
    };
    as_file(name, &text, flags)
}

/// A file of memory that holds `text`, opened at its start.
fn as_file(name: &std::ffi::CStr, text: &[u8], flags: u64) -> Result<u64, u64> {
    const CLOEXEC: u64 = 0o2000000;
    let fd = unsafe { libc::memfd_create(name.as_ptr(), if flags & CLOEXEC != 0 { libc::MFD_CLOEXEC } else { 0 }) };
    if fd < 0 {
        return Err(errno());
    }
    let wrote = unsafe { libc::write(fd, text.as_ptr() as *const libc::c_void, text.len()) };
    if wrote != text.len() as isize || unsafe { libc::lseek(fd, 0, libc::SEEK_SET) } != 0 {
        let e = errno();
        unsafe { libc::close(fd) };
        return Err(e);
    }
    Ok(fd as u64)
}

/// /proc/cpuinfo as x86-64's kernel says it of the CPU r64m's CPUID is (R155): one
/// block for each processor the host has online, with what CPUID says of it; the
/// flags by the kernel's names for CPUID's bits.
fn cpuinfo() -> String {
    use crate::cpu::cpuid_of;
    let (_, b, c, d) = cpuid_of(0, 0);
    let vendor: String = [b, d, c].iter().flat_map(|w| w.to_le_bytes()).map(char::from).collect();
    let (a1, _, c1, d1) = cpuid_of(1, 0);
    let base_family = a1 >> 8 & 15;
    let family = base_family + if base_family == 15 { a1 >> 20 & 255 } else { 0 };
    let model = (a1 >> 4 & 15) | if base_family == 6 || base_family == 15 { (a1 >> 16 & 15) << 4 } else { 0 };
    let highest = cpuid_of(0x8000_0000, 0).0;
    let brand: String = if highest >= 0x8000_0004 {
        (0..3u32).flat_map(|i| { let (a, b, c, d) = cpuid_of(0x8000_0002 + i, 0); [a, b, c, d] }).flat_map(|w| w.to_le_bytes()).take_while(|&b| b != 0).map(char::from).collect::<String>().trim().to_string()
    } else {
        String::new()
    };
    let (_, _, c81, d81) = if highest >= 0x8000_0001 { cpuid_of(0x8000_0001, 0) } else { (0, 0, 0, 0) };
    let (_, b7, c7, _) = cpuid_of(7, 0);
    let (xa, _, _, _) = cpuid_of(0xd, 1);
    // The kernel's names, word by word as it orders them.
    const EDX1: [&str; 32] = ["fpu", "vme", "de", "pse", "tsc", "msr", "pae", "mce", "cx8", "apic", "", "sep", "mtrr", "pge", "mca", "cmov", "pat", "pse36", "pn", "clflush", "", "dts", "acpi", "mmx", "fxsr", "sse", "sse2", "ss", "ht", "tm", "ia64", "pbe"];
    const EDX81: [(u32, &str); 5] = [(11, "syscall"), (20, "nx"), (26, "pdpe1gb"), (27, "rdtscp"), (29, "lm")];
    const ECX1: [&str; 32] = ["pni", "pclmulqdq", "dtes64", "monitor", "ds_cpl", "vmx", "smx", "est", "tm2", "ssse3", "cid", "sdbg", "fma", "cx16", "xtpr", "pdcm", "", "pcid", "dca", "sse4_1", "sse4_2", "x2apic", "movbe", "popcnt", "tsc_deadline_timer", "aes", "xsave", "", "avx", "f16c", "rdrand", "hypervisor"];
    const ECX81: [(u32, &str); 4] = [(0, "lahf_lm"), (5, "abm"), (6, "sse4a"), (8, "3dnowprefetch")];
    const EBX7: [(u32, &str); 14] = [(0, "fsgsbase"), (3, "bmi1"), (4, "hle"), (5, "avx2"), (7, "smep"), (8, "bmi2"), (9, "erms"), (10, "invpcid"), (11, "rtm"), (16, "avx512f"), (18, "rdseed"), (19, "adx"), (23, "clflushopt"), (29, "sha_ni")];
    const ECX7: [(u32, &str); 2] = [(9, "vaes"), (10, "vpclmulqdq")];
    const XSAVE1: [(u32, &str); 4] = [(0, "xsaveopt"), (1, "xsavec"), (2, "xgetbv1"), (3, "xsaves")];
    let mut flags: Vec<&str> = Vec::new();
    flags.extend((0..32).filter(|&i| d1 >> i & 1 != 0).map(|i| EDX1[i]).filter(|n| !n.is_empty()));
    flags.extend(EDX81.iter().filter(|(i, _)| d81 >> i & 1 != 0).map(|(_, n)| *n));
    flags.extend((0..32).filter(|&i| c1 >> i & 1 != 0).map(|i| ECX1[i]).filter(|n| !n.is_empty()));
    flags.extend(ECX81.iter().filter(|(i, _)| c81 >> i & 1 != 0).map(|(_, n)| *n));
    flags.extend(EBX7.iter().filter(|(i, _)| b7 >> i & 1 != 0).map(|(_, n)| *n));
    flags.extend(ECX7.iter().filter(|(i, _)| c7 >> i & 1 != 0).map(|(_, n)| *n));
    flags.extend(XSAVE1.iter().filter(|(i, _)| xa >> i & 1 != 0).map(|(_, n)| *n));
    let flags = flags.join(" ");
    let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1);
    let mut text = String::new();
    for i in 0..n {
        text += &format!(
            "processor\t: {i}\nvendor_id\t: {vendor}\ncpu family\t: {family}\nmodel\t\t: {model}\nmodel name\t: {brand}\nstepping\t: {}\n\
             physical id\t: 0\nsiblings\t: {n}\ncore id\t\t: {i}\ncpu cores\t: {n}\napicid\t\t: {i}\ninitial apicid\t: {i}\nfpu\t\t: yes\n\
             fpu_exception\t: yes\ncpuid level\t: {}\nwp\t\t: yes\nflags\t\t: {flags}\nclflush size\t: 64\ncache_alignment\t: 64\n\n",
            a1 & 15,
            cpuid_of(0, 0).0,
        );
    }
    text
}

/// `getrlimit`, `setrlimit` and `prlimit64` of RLIMIT_DATA (2) or RLIMIT_AS (9)
/// (R159): the new limits from `new` if it is given, the old to `old` if it is.
/// A soft limit above the hard is EINVAL; a hard limit raised, EPERM (r64m does
/// not ask whether the process may: a container's root may not).
fn guest_limit(m: &mut Mem, s: &mut Sys, resource: u64, new: u64, old: u64) -> Result<u64, u64> {
    let i = if resource == 2 { 0 } else { 1 };
    let was = s.proc().limits[i];
    if new != 0 {
        let (cur, max) = (m.read_u64(new).map_err(|_| EFAULT)?, m.read_u64(new + 8).map_err(|_| EFAULT)?);
        if cur > max {
            return Err(EINVAL);
        }
        if max > was.1 {
            return Err(1);
        }
        s.proc().limits[i] = (cur, max);
    }
    if old != 0 {
        m.write_u64(old, was.0).map_err(|_| EFAULT)?;
        m.write_u64(old + 8, was.1).map_err(|_| EFAULT)?;
    }
    Ok(0)
}

/// /proc/self/mem opened by the guest (R155): `read`, `write`, `pread64`,
/// `pwrite64` and `lseek` of it, at the guest's addresses. Where nothing of the
/// guest's is mapped, EIO, as the kernel says; what is written is forgotten by
/// the translations of it.
pub(super) fn proc_mem(m: &mut Mem, s: &mut Sys, number: u64, fd: u64, b: u64, d: u64, e: u64) -> Result<u64, u64> {
    const EIO: u64 = 5;
    let pid = s.proc().mem_fds.get(&(fd as i32)).copied().unwrap_or(0);
    // Another process's (a tracee's, R186): its base, size and mappings.
    let theirs = if pid != 0 { Some(super::trace::memory_of(pid).ok_or(EIO)?) } else { None };
    let (base, size) = match &theirs {
        Some(t) => (t.base, t.size),
        None => (m.base() as u64, m.size()),
    };
    if number == 8 {
        return match d {
            0 if b < size => raw(libc::SYS_lseek, [fd, base + b, 0, 0, 0, 0]).map(|at| at - base),
            1 => raw(libc::SYS_lseek, [fd, b, 1, 0, 0, 0]).map(|at| at.wrapping_sub(base)),
            _ => Err(EINVAL),
        };
    }
    let at = match number {
        17 | 18 => e,
        _ => raw(libc::SYS_lseek, [fd, 0, 1, 0, 0, 0])?.wrapping_sub(base),
    };
    // How much from `at` is mapped, page by page: the kernel reads and writes up to
    // the first page that is not, and says EIO if that is the first.
    if theirs.is_none() {
        m.sync();
    }
    let mapped = |page: u64| match &theirs {
        Some(t) => t.mapped_in(page * super::PAGE, page * super::PAGE + 1),
        None => m.mapped_in(page * super::PAGE, page * super::PAGE + 1),
    };
    let mut len = d;
    if d != 0 {
        if at.checked_add(d).is_none_or(|end| end > size) {
            return Err(EIO);
        }
        match (at / super::PAGE..(at + d).div_ceil(super::PAGE)).find(|&page| !mapped(page)) {
            Some(page) if page * super::PAGE <= at => return Err(EIO),
            Some(page) if theirs.is_some() => len = page * super::PAGE - at,
            Some(_) => return Err(EIO),
            None => {}
        }
    }
    let host = buf(m, b, len)?;
    let writes = matches!(number, 1 | 18);
    let done = raw(if writes { libc::SYS_pwrite64 } else { libc::SYS_pread64 }, [fd, host, len, base + at, 0, 0])?;
    if matches!(number, 0 | 1) {
        raw(libc::SYS_lseek, [fd, done, 1, 0, 0, 0])?;
    }
    if writes {
        match &theirs {
            Some(_) => super::trace::poked(pid, at, at + done),
            None => s.change(at, at + done),
        }
    }
    Ok(done)
}

/// What a link in `/proc` that names the running program says: the guest's program,
/// not r64m.
fn readlink(m: &mut Mem, s: &Sys, dir: u64, path: u64, to: u64, len: u64) -> Result<u64, u64> {
    let asked = string(m, path, 4096)?;
    // A tracee's program (R186), not the r64m it runs in.
    if let Some(name) = tracee_file(&asked, "exe").and_then(super::trace::program_of) {
        let n = name.len().min(len as usize);
        m.write_bytes(to, &name[..n]).map_err(|_| EFAULT)?;
        return Ok(n as u64);
    }
    if asked == b"/proc/self/exe" {
        let name = s.program.as_bytes();
        let n = name.len().min(len as usize);
        m.write_bytes(to, &name[..n]).map_err(|_| EFAULT)?;
        return Ok(n as u64);
    }
    raw(libc::SYS_readlinkat, [dir, p(m, path)?, buf(m, to, len)?, len, 0, 0])
}

// ---- sockets and waiting ----------------------------------------------------------------------

/// `sendmmsg` and `recvmmsg`: several messages by one call, each a header as
/// `sendmsg` has it followed by a word for how many bytes went. Done one after
/// another with the call for one; the answer is how many were done, or the first
/// one's error if none was. (A wait for the second and later ones is not cut
/// short by `recvmmsg`'s own time limit, which is not handed on: what uses it here
/// is a name lookup, which asks for as many answers as it sent questions.)
fn messages(m: &mut Mem, number: c_long, fd: u64, list: u64, count: u64, flags: u64) -> Result<u64, u64> {
    const WAIT_FOR_ONE: u64 = 0x10000;
    let mut done = 0;
    for i in 0..count.min(1024) {
        let header = list + 64 * i;
        // After the first, only what is there already (MSG_DONTWAIT), where the
        // caller asked to wait for one.
        let flags = if done > 0 && flags & WAIT_FOR_ONE != 0 { flags | 0x40 } else { flags };
        match message(m, number, fd, header, flags & !WAIT_FOR_ONE) {
            Ok(n) => m.write_u32(header + 56, n as u32).map_err(|_| EFAULT)?,
            Err(e) if done == 0 => return Err(e),
            Err(_) => break,
        }
        done += 1;
    }
    Ok(done)
}

/// `sendmsg` and `recvmsg`: the header holds pointers of the guest's (to an address,
/// to a list of pieces, to control data), so one of the host's is made beside it,
/// and what the kernel writes into the header is written back.
fn message(m: &mut Mem, number: c_long, fd: u64, header: u64, flags: u64) -> Result<u64, u64> {
    let word = |m: &Mem, at: u64| m.read_u64(header + at).map_err(|_| EFAULT);
    let (name, name_len) = (word(m, 0)?, word(m, 8)? & 0xffff_ffff);
    let (list, count) = (word(m, 16)?, word(m, 24)?);
    let (control, control_len) = (word(m, 32)?, word(m, 40)?);
    if count > 1024 {
        return Err(EINVAL);
    }
    let mut pieces = Vec::with_capacity(count as usize);
    for i in 0..count {
        let at = m.read_u64(list + 16 * i).map_err(|_| EFAULT)?;
        let len = m.read_u64(list + 16 * i + 8).map_err(|_| EFAULT)?;
        pieces.push([buf(m, at, len)?, len]);
    }
    // The kernel's own layout: seven words, two of them 32 bits wide.
    let mut host = [buf(m, name, name_len)?, name_len, pieces.as_ptr() as u64, count, buf(m, control, control_len)?, control_len, 0];
    let done = raw(number, [fd, host.as_mut_ptr() as u64, flags, 0, 0, 0])?;
    if number == libc::SYS_recvmsg {
        m.write_u32(header + 8, host[1] as u32).map_err(|_| EFAULT)?;
        m.write_u64(header + 40, host[5]).map_err(|_| EFAULT)?;
        m.write_u32(header + 48, host[6] as u32).map_err(|_| EFAULT)?;
    }
    Ok(done)
}

/// `epoll_ctl`: the event is 12 bytes on x86-64 (the kinds, then the word given
/// back, with nothing between) and 16 on arm64.
fn epoll_ctl(m: &Mem, epoll: u64, op: u64, fd: u64, event: u64) -> Result<u64, u64> {
    // Taking a descriptor out (EPOLL_CTL_DEL) names no event: the kernel does not
    // look at the pointer, and neither is it looked at here (R059).
    const EPOLL_CTL_DEL: u64 = 2;
    let event = if op == EPOLL_CTL_DEL { 0 } else { event };
    let mut host = [0u64; 2];
    if event != 0 {
        host = [m.read_u32(event).map_err(|_| EFAULT)? as u64, m.read_u64(event.wrapping_add(4)).map_err(|_| EFAULT)?];
    }
    raw(libc::SYS_epoll_ctl, [epoll, op, fd, if event == 0 { 0 } else { host.as_ptr() as u64 }, 0, 0])
}

/// `epoll_wait` and `epoll_pwait`: the events the kernel gives are written to the
/// guest in its 12 bytes each.
fn epoll_wait(m: &mut Mem, epoll: u64, events: u64, most: u64, timeout: u64, mask: u64, mask_size: u64) -> Result<u64, u64> {
    epoll_waited(m, libc::SYS_epoll_pwait, epoll, events, most, timeout, mask, mask_size)
}

/// `epoll_pwait2` (R137): the same, the time to wait a place where seconds and
/// nanoseconds are, or nothing for as long as it takes.
fn epoll_wait_nanoseconds(m: &mut Mem, epoll: u64, events: u64, most: u64, time: u64, mask: u64, mask_size: u64) -> Result<u64, u64> {
    let time = buf(m, time, if time == 0 { 0 } else { 16 })?;
    epoll_waited(m, 441, epoll, events, most, time, mask, mask_size)
}

#[allow(clippy::too_many_arguments)]
fn epoll_waited(m: &mut Mem, call: c_long, epoll: u64, events: u64, most: u64, timeout: u64, mask: u64, mask_size: u64) -> Result<u64, u64> {
    if most == 0 || most > 1 << 16 {
        return Err(EINVAL);
    }
    let mut host = vec![[0u64; 2]; most as usize];
    let n = raw(call, [epoll, host.as_mut_ptr() as u64, most, timeout, p(m, mask)?, mask_size])?;
    for (i, event) in host.iter().take(n as usize).enumerate() {
        let at = events + 12 * i as u64;
        m.write_u32(at, event[0] as u32).map_err(|_| EFAULT)?;
        m.write_u64(at + 4, event[1]).map_err(|_| EFAULT)?;
    }
    Ok(n)
}

/// `select` with its time in microseconds, by the newer call with nanoseconds; the
/// time left is written back as Linux writes it.
fn select(m: &mut Mem, a: [u64; 6]) -> Result<u64, u64> {
    let mut time = [0u64; 2];
    if a[4] != 0 {
        time = [m.read_u64(a[4]).map_err(|_| EFAULT)?, m.read_u64(a[4] + 8).map_err(|_| EFAULT)?.wrapping_mul(1000)];
    }
    let wait = if a[4] == 0 { 0 } else { time.as_mut_ptr() as u64 };
    let done = raw(libc::SYS_pselect6, [a[0], p(m, a[1])?, p(m, a[2])?, p(m, a[3])?, wait, 0])?;
    if a[4] != 0 {
        m.write_u64(a[4], time[0]).map_err(|_| EFAULT)?;
        m.write_u64(a[4] + 8, time[1] / 1000).map_err(|_| EFAULT)?;
    }
    Ok(done)
}

/// `pselect6`: its last argument points at a pointer of the guest's (the signals to
/// block meanwhile) and a size.
fn pselect(m: &Mem, a: [u64; 6]) -> Result<u64, u64> {
    let mut mask = [0u64; 2];
    if a[5] != 0 {
        mask = [p(m, m.read_u64(a[5]).map_err(|_| EFAULT)?)?, m.read_u64(a[5] + 8).map_err(|_| EFAULT)?];
    }
    let mask = if a[5] == 0 { 0 } else { mask.as_ptr() as u64 };
    raw(libc::SYS_pselect6, [a[0], p(m, a[1])?, p(m, a[2])?, p(m, a[3])?, p(m, a[4])?, mask])
}

/// `alarm`, which arm64 does not have: the real-time timer set once, in seconds;
/// what was left of the one before is the answer.
/// `semctl` (R132). What it is given fourth is a number, an address, or nothing, by
/// the command. What the kernel says of a set (IPC_STAT and its kin) is not laid
/// out the same on the two: after the 48 bytes of whose it is, x86-64 has a word
/// of nothing after each of the two times, and arm64 has the times side by side;
/// then both have how many semaphores and two words of nothing.
fn semctl(m: &mut Mem, a: [u64; 6]) -> Result<u64, u64> {
    const IPC_RMID: u64 = 0;
    const IPC_SET: u64 = 1;
    const IPC_STAT: u64 = 2;
    const IPC_INFO: u64 = 3;
    const GETPID: u64 = 11;
    const GETVAL: u64 = 12;
    const GETALL: u64 = 13;
    const GETNCNT: u64 = 14;
    const GETZCNT: u64 = 15;
    const SETVAL: u64 = 16;
    const SETALL: u64 = 17;
    const SEM_STAT: u64 = 18;
    const SEM_INFO: u64 = 19;
    const SEM_STAT_ANY: u64 = 20;
    let (set, which, command, fourth) = (a[0], a[1], a[2] & 0xffff_ffff, a[3]);
    let call = |fourth: u64| raw(libc::SYS_semctl, [set, which, command, fourth, 0, 0]);
    match command {
        IPC_RMID | GETPID | GETVAL | GETNCNT | GETZCNT => call(0),
        SETVAL => call(fourth & 0xffff_ffff),
        // The values of all of a set, 16 bits each: as many as the set has, which
        // the kernel knows and r64m asks.
        GETALL | SETALL => {
            let mut host = [0u64; 11];
            raw(libc::SYS_semctl, [set, 0, IPC_STAT, host.as_mut_ptr() as u64, 0, 0])?;
            buf(m, fourth, host[8].saturating_mul(2)).and_then(call)
        }
        // Ten numbers of 32 bits.
        IPC_INFO | SEM_INFO => buf(m, fourth, 40).and_then(call),
        IPC_STAT | SEM_STAT | SEM_STAT_ANY => {
            buf(m, fourth, 104)?;
            let mut host = [0u64; 11];
            let answer = call(host.as_mut_ptr() as u64)?;
            let guest = [host[0], host[1], host[2], host[3], host[4], host[5], host[6], 0, host[7], 0, host[8], 0, 0];
            for (i, word) in guest.into_iter().enumerate() {
                m.write_u64(fourth + 8 * i as u64, word).map_err(|_| EFAULT)?;
            }
            Ok(answer)
        }
        // Whose it is and its mode are taken from the first 48 bytes; the rest is
        // not read by the kernel.
        IPC_SET => {
            buf(m, fourth, 104)?;
            let mut host = [0u64; 11];
            for (i, word) in host.iter_mut().enumerate().take(6) {
                *word = m.read_u64(fourth + 8 * i as u64).map_err(|_| EFAULT)?;
            }
            call(host.as_mut_ptr() as u64)
        }
        _ => Err(EINVAL),
    }
}

fn alarm(seconds: u64) -> Result<u64, u64> {
    let new = [0u64, 0, seconds, 0];
    let mut old = [0u64; 4];
    raw(libc::SYS_setitimer, [0, new.as_ptr() as u64, old.as_mut_ptr() as u64, 0, 0, 0])?;
    Ok(old[2] + (old[3] != 0) as u64)
}

// ---- processes ---------------------------------------------------------------------------------

const CLONE_VM: u64 = 0x100;
const CLONE_VFORK: u64 = 0x4000;
const CLONE_PARENT_SETTID: u64 = 0x10_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x20_0000;
const CLONE_CHILD_SETTID: u64 = 0x100_0000;

/// A new process: the host's `fork` of r64m whole, its blocks with it. If the parent
/// is to wait until the child has started another program or ended (`vfork`), it
/// waits at a pipe whose other end the child holds until then.
#[allow(clippy::too_many_arguments)]
fn fork(c: &mut Cpu, m: &mut Mem, s: &mut Sys, flags: u64, stack: u64, parent_tid: u64, child_tid: u64, tls: u64) -> Result<u64, u64> {
    // Memory shared with a child that goes on beside, in the same group: a thread.
    if flags & CLONE_THREAD != 0 {
        return thread(c, m, s, flags, stack, parent_tid, child_tid, tls);
    }
    // Memory shared with a child of its own, as posix_spawn makes one (R161).
    #[cfg(target_arch = "aarch64")]
    if flags & CLONE_VM != 0 {
        return sharing_child(c, m, s, flags, stack, parent_tid, child_tid, tls);
    }
    // Traced from its start, if the tracer follows such children (R186).
    let event = new_event(flags);
    let follow = super::trace::follows(event);
    let mut wait = [-1i32; 2];
    if flags & CLONE_VFORK != 0 {
        // Closed by the kernel when a program is started; put high, out of the way
        // of the descriptors the program counts on.
        let mut low = [0i32; 2];
        if unsafe { libc::pipe2(low.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(errno());
        }
        for i in 0..2 {
            wait[i] = unsafe { libc::fcntl(low[i], libc::F_DUPFD_CLOEXEC, 1000) };
            unsafe { libc::close(low[i]) };
        }
    }
    // The child is a copy of this process with this thread alone in it. What another
    // thread held of r64m's own at that moment stays held in the child for ever:
    // nobody is there to let go of it. So everything of r64m's that a thread can
    // hold is held by this one while the copy is made, and let go in both (R064:
    // Go's `go build` stood so, one run in a hundred and sixty of eight at once:
    // its child waited for the list of regions, which a thread of the parent's was
    // changing as it was copied, and never started its program; the parent waits
    // for that). The C library does the same for its own locks.
    let pid = {
        let _process = s.proc();
        let _regions = m.held();
        // (Standard error too, which any thread may be in the middle of a line to.
        // Not standard output: the first thread holds that for as long as r64m
        // runs, and a second thread asking for it here would wait for ever: the
        // first form of this did, at Go's first child.)
        let _err = std::io::stderr().lock();
        // And the blocks made for the cache of translations, which the child forgets:
        // they are its parent's to write (R087).
        let mut kept = crate::jit::cache::held();
        // And the list of what this process traces for the guest (R190).
        let _tracees = super::trace::tracees_held();
        let pid = unsafe { libc::fork() };
        // In the child, before r64m allocates anything there (R169): the pages the
        // host left out (MADV_DONTFORK) reserved again.
        let holes = if pid == 0 { Some(m.close_holes(_regions.as_deref().map(|r| r.as_slice()))) } else { None };
        if let (0, Some(kept)) = (pid, kept.as_mut()) {
            kept.forget();
        }
        (pid, holes)
    };
    let (pid, holes) = pid;
    match pid {
        pid if pid < 0 => {
            let e = errno();
            unsafe { (libc::close(wait[0]), libc::close(wait[1])) };
            Err(e)
        }
        0 => {
            unsafe { libc::close(wait[0]) };
            if stack != 0 {
                c.reg[RSP] = stack;
            }
            if flags & CLONE_CHILD_SETTID != 0 {
                let _ = m.write_u32(child_tid, unsafe { libc::gettid() } as u32);
            }
            if flags & CLONE_CHILD_CLEARTID != 0 {
                s.clear_tid = child_tid;
            }
            // A child has no robust list until it says one (the kernel gives it
            // none), and its parent's threads are not in it.
            s.proc().robust.clear();
            // Nor is it traced, or a tracer of its parent's tracees (R140), unless
            // its parent's tracer follows it (R186).
            super::trace::forked(follow);
            if let Some(holes) = &holes {
                m.after_fork(holes);
            }
            // (Its first stop, if it is traced from its start, is after the call: the
            // kernel's child has no stop at the call's exit.)
            Ok(0)
        }
        pid => {
            if flags & CLONE_PARENT_SETTID != 0 {
                let _ = m.write_u32(parent_tid, pid as u32);
            }
            if follow.is_some() {
                c.reg[crate::cpu::RAX] = pid as u64;
                super::trace::made(c, m, s, event, pid, 56);
            }
            if wait[0] >= 0 {
                unsafe { libc::close(wait[1]) };
                let mut byte = 0u8;
                // Until every copy of the other end is closed.
                while unsafe { libc::read(wait[0], &mut byte as *mut u8 as *mut libc::c_void, 1) } < 0 && errno() == libc::EINTR as u64 {}
                unsafe { libc::close(wait[0]) };
            }
            Ok(pid as u64)
        }
    }
}

/// The event of ptrace a child made with `flags` is (R186): of `vfork`, of `fork`
/// (it ends with SIGCHLD to its parent), else of `clone`.
fn new_event(flags: u64) -> u32 {
    if flags & CLONE_VFORK != 0 {
        super::trace::EVENT_VFORK
    } else if flags & 0xff == libc::SIGCHLD as u64 {
        super::trace::EVENT_FORK
    } else {
        super::trace::EVENT_CLONE
    }
}

const CLONE_SETTLS: u64 = 0x8_0000;
const CLONE_THREAD: u64 = 0x1_0000;
const CLONE_FS: u64 = 0x200;
const CLONE_FILES: u64 = 0x400;

/// The host's `clone` (220) with `flags`, the child on the host's stack `stack`
/// with the thread pointer `tls` (CLONE_SETTLS) and told by `ctid`
/// (CLONE_CHILD_CLEARTID) when it starts a program or ends; the child calls
/// `entry(arg)`, which never returns. The parent gets the child's number (with
/// CLONE_VFORK, once the child has started a program or ended).
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn host_clone(flags: u64, stack: u64, ctid: *mut u32, entry: extern "C" fn(*mut libc::c_void) -> !, arg: *mut libc::c_void, tls: u64) -> i64 {
    core::arch::naked_asm!(
        "mov x9, x3",
        "mov x10, x4",
        "mov x4, x2",
        "mov x2, xzr",
        "mov x3, x5",
        "mov x8, #220",
        "svc #0",
        "cbz x0, 2f",
        "ret",
        "2: mov x29, xzr",
        "mov x30, xzr",
        "mov x0, x10",
        "blr x9",
        "brk #0",
    )
}

/// What a child of CLONE_VM starts from (R161).
#[cfg(target_arch = "aarch64")]
struct ChildStart {
    c: Cpu,
    view: Mem,
    its: Sys,
    body: fn(Cpu, Mem, Sys),
    set_tid: Option<u64>,
    vfork: bool,
    follow: Option<u64>,
}

/// The first thing a child of CLONE_VM runs, on its own stack of the host's, with
/// the thread-local storage of the thread of r64m's that lends it.
#[cfg(target_arch = "aarch64")]
extern "C" fn child_starts(arg: *mut libc::c_void) -> ! {
    let start = unsafe { Box::from_raw(arg as *mut ChildStart) };
    let ChildStart { c, mut view, its, body, set_tid, vfork, follow } = *start;
    // The host's signals as the guest's (the parent blocked them all for the clone).
    super::block_on_host(its.blocked);
    if let Some(at) = set_tid {
        let _ = view.write_u32(at, unsafe { libc::gettid() } as u32);
    }
    if vfork {
        super::trace::in_vfork_child();
    }
    if let Some(options) = follow {
        super::trace::begins_followed(options);
    }
    body(c, view, its);
    // (`body` ends the process itself: `Sys::alone`.)
    unsafe { libc::syscall(libc::SYS_exit_group, 0) };
    unreachable!("exit_group came back")
}

/// Where a thread that lends its thread-local storage to a child of CLONE_VM and
/// the thread that makes the child meet (R161, R186).
#[cfg(target_arch = "aarch64")]
#[repr(C)]
struct Lending {
    /// 1 once the lending thread uses its storage no more.
    ready: std::sync::atomic::AtomicU32,
    /// 1 until the child has started a program or ended (CLONE_CHILD_CLEARTID).
    gone: std::sync::atomic::AtomicU32,
    /// The lending thread's thread pointer.
    tls: std::sync::atomic::AtomicU64,
    /// Kept when the lending thread is done: the parent waits on `gone` too.
    kept: bool,
}

/// The lending thread: says it is ready and waits until the child is gone, with
/// nothing between that uses its thread-local storage (no call into the C library,
/// whose `errno` is there).
#[cfg(target_arch = "aarch64")]
unsafe fn lend_until_gone(l: *const Lending) {
    let ready = l as u64;
    let gone = ready + 4;
    unsafe {
        core::arch::asm!(
            "mov w9, #1",
            "stlr w9, [{ready}]",
            "mov x0, {ready}",
            "mov x1, #1",
            "mov x2, #1",
            "mov x8, #98",
            "svc #0",
            "2: ldar w9, [{gone}]",
            "cbz w9, 3f",
            "mov x0, {gone}",
            "mov x1, xzr",
            "mov x2, #1",
            "mov x3, xzr",
            "mov x8, #98",
            "svc #0",
            "b 2b",
            "3:",
            ready = in(reg) ready,
            gone = in(reg) gone,
            out("x0") _, out("x1") _, out("x2") _, out("x3") _, out("x8") _, out("x9") _,
        );
    }
}

/// A child of CLONE_VM without CLONE_THREAD (R161): a process of the host's that
/// shares the memory with r64m, as the guest's shares it with its parent, made by
/// the host's `clone` with CLONE_VM and what else of CLONE_VFORK, CLONE_FILES,
/// CLONE_FS and the end signal the guest asked for. It runs the guest from where
/// `clone` leaves a child, on a stack of the host's of its own, with the regions'
/// list shared as a thread's is and a copy of what r64m keeps of the process.
///
/// The host's thread-local storage it runs with is lent by a thread made for
/// that, which waits, with every signal blocked and nothing that touches its
/// storage, until the kernel clears the word it was given (CLONE_CHILD_CLEARTID:
/// the child has started a program or ended). The `clone` itself is made by the
/// guest's thread that asked (R186), with the lent storage (CLONE_SETTLS), so
/// that the child is that thread's as the kernel sees it: its tracer, if it asks
/// to be traced, is that thread, as a debugger's `vfork` expects. With
/// CLONE_VFORK the kernel holds that thread in `clone` until the child is gone.
#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments)]
fn sharing_child(c: &mut Cpu, m: &mut Mem, s: &mut Sys, flags: u64, stack: u64, parent_tid: u64, child_tid: u64, tls: u64) -> Result<u64, u64> {
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    let Some(body) = s.thread else { return Err(ENOSYS) };
    let mut child = c.clone();
    child.reg[crate::cpu::RAX] = 0;
    if stack != 0 {
        child.reg[RSP] = stack;
    }
    if flags & CLONE_SETTLS != 0 {
        child.fs_base = tls;
    }
    child.left_from = 0;
    let mut its = s.for_child();
    if flags & CLONE_CHILD_CLEARTID != 0 {
        its.clear_tid = child_tid;
    }
    its.proc().robust.clear();
    let view = m.view();
    m.thread_has_x86_order(ask_x86_order());
    const SIZE: usize = 8 << 20;
    let host_stack = unsafe { libc::mmap(std::ptr::null_mut(), SIZE, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE, -1, 0) };
    if host_stack == libc::MAP_FAILED {
        return Err(EAGAIN);
    }
    // Traced from its start, if the tracer follows such children (R186). The
    // event of a `vfork` is told before the parent waits: the host's `clone` is
    // then not told to wait, and the parent waits on the word as the lending
    // thread does.
    let event = new_event(flags);
    let follow = super::trace::follows(event);
    let waits = follow.is_some() && flags & CLONE_VFORK != 0;
    let lending: &'static Lending = Box::leak(Box::new(Lending { ready: AtomicU32::new(0), gone: AtomicU32::new(1), tls: AtomicU64::new(0), kept: waits }));
    let stack_at = host_stack as usize;
    let lender = std::thread::Builder::new().stack_size(64 << 10).spawn(move || {
        super::signal::host_mask(libc::SIG_SETMASK, !0);
        let tp: u64;
        unsafe { core::arch::asm!("mrs {}, tpidr_el0", out(reg) tp) };
        lending.tls.store(tp, Ordering::Release);
        unsafe { lend_until_gone(lending) };
        unsafe { libc::munmap(stack_at as *mut libc::c_void, SIZE) };
        if !lending.kept {
            drop(unsafe { Box::from_raw(lending as *const Lending as *mut Lending) });
        }
    });
    if lender.is_err() {
        unsafe { libc::munmap(host_stack, SIZE) };
        drop(unsafe { Box::from_raw(lending as *const Lending as *mut Lending) });
        return Err(EAGAIN);
    }
    while lending.ready.load(Ordering::Acquire) == 0 {
        unsafe { libc::syscall(libc::SYS_futex, lending.ready.as_ptr(), libc::FUTEX_WAIT, 0, 0usize) };
    }
    let start = Box::new(ChildStart { c: child, view, its, body, set_tid: (flags & CLONE_CHILD_SETTID != 0).then_some(child_tid), vfork: flags & CLONE_VFORK != 0, follow });
    let host_flags = CLONE_VM | CLONE_SETTLS | CLONE_CHILD_CLEARTID | flags & (CLONE_VFORK | CLONE_FILES | CLONE_FS | 0xff) & if waits { !CLONE_VFORK } else { !0 };
    let arg = Box::into_raw(start) as *mut libc::c_void;
    // The child starts with every signal blocked: it runs on storage that is not
    // this thread's until it has said the guest's.
    let mut was = 0u64;
    let all = !0u64;
    unsafe { libc::syscall(libc::SYS_rt_sigprocmask, libc::SIG_SETMASK, &all as *const u64, &mut was as *mut u64, 8usize) };
    let pid = unsafe { host_clone(host_flags, host_stack as u64 + SIZE as u64, lending.gone.as_ptr(), child_starts, arg, lending.tls.load(Ordering::Acquire)) };
    unsafe { libc::syscall(libc::SYS_rt_sigprocmask, libc::SIG_SETMASK, &was as *const u64, 0usize, 8usize) };
    if pid < 0 {
        drop(unsafe { Box::from_raw(arg as *mut ChildStart) });
        lending.gone.store(0, Ordering::Release);
        unsafe { libc::syscall(libc::SYS_futex, lending.gone.as_ptr(), libc::FUTEX_WAKE, 1, 0usize) };
        return Err(pid.unsigned_abs());
    }
    if flags & CLONE_PARENT_SETTID != 0 {
        let _ = m.write_u32(parent_tid, pid as u32);
    }
    if follow.is_some() {
        c.reg[crate::cpu::RAX] = pid as u64;
        super::trace::made(c, m, s, event, pid as i32, 56);
    }
    if waits {
        while lending.gone.load(Ordering::Acquire) != 0 {
            unsafe { libc::syscall(libc::SYS_futex, lending.gone.as_ptr(), libc::FUTEX_WAIT, 1, 0usize) };
        }
        super::trace::vfork_done(c, m, s, pid as i32);
    }
    Ok(pid as u64)
}
const EAGAIN: u64 = 11;

/// A new thread of the guest's: a thread of the host's that runs the guest from the
/// registers `clone` leaves a child with (nothing in RAX, the stack and the FS base
/// the guest chose), on the same memory, with blocks of its own (ADR 0019). Its id
/// is the host's.
#[allow(clippy::too_many_arguments)]
fn thread(c: &mut Cpu, m: &mut Mem, s: &mut Sys, flags: u64, stack: u64, parent_tid: u64, child_tid: u64, tls: u64) -> Result<u64, u64> {
    let Some(body) = s.thread else { return Err(ENOSYS) };
    let mut child = c.clone();
    child.reg[crate::cpu::RAX] = 0;
    child.reg[RSP] = stack;
    if flags & CLONE_SETTLS != 0 {
        child.fs_base = tls;
    }
    child.left_from = 0;
    let mut its = s.for_thread();
    if flags & CLONE_CHILD_CLEARTID != 0 {
        its.clear_tid = child_tid;
    }
    let mut view = m.view();
    // The memory is shared from here: the thread that shares it asks for the
    // processor's x86 order, and the new one will as it starts.
    m.thread_has_x86_order(ask_x86_order());
    let (tell, told) = std::sync::mpsc::channel();
    let set_tid = flags & CLONE_CHILD_SETTID != 0;
    let set_parent_tid = flags & CLONE_PARENT_SETTID != 0;
    // Traced from its start, if the tracer follows new threads (R186).
    let follow = super::trace::follows(super::trace::EVENT_CLONE);
    super::THREADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::thread::Builder::new()
        .spawn(move || {
            let tid = unsafe { libc::gettid() };
            view.thread_has_x86_order(ask_x86_order());
            if set_tid {
                let _ = view.write_u32(child_tid, tid as u32);
            }
            // The kernel writes the id where the parent asked before the new thread
            // runs at all: a C library keeps a thread's id there, and the thread
            // reads it for the first lock it takes (R052: written by the parent
            // after this thread had started, it was now and then still nothing; a
            // lock taken with it was not held, and its release was refused).
            if set_parent_tid {
                let _ = view.write_u32(parent_tid, tid as u32);
            }
            let _ = tell.send(tid);
            if let Some(options) = follow {
                super::trace::begins_followed(options);
            }
            body(child, view, its);
        })
        .map_err(|_| EAGAIN)?;
    let tid = told.recv().map_err(|_| EAGAIN)?;
    if follow.is_some() {
        c.reg[crate::cpu::RAX] = tid as u64;
        super::trace::made(c, m, s, super::trace::EVENT_CLONE, tid, 56);
    }
    Ok(tid as u64)
}

/// Asks the kernel to have the processor order this thread's memory as x86 does
/// (TSO); says whether it was given. Apple's processors can, and a kernel that lets a
/// thread ask takes the Asahi kernel's call (`PR_SET_MEM_MODEL`, 4D4D444Ch, with 1).
/// Shown to do what it says in R035. Anywhere else the answer is no, and loads and
/// stores are ordered by the instructions that make them (R034).
fn ask_x86_order() -> bool {
    if std::env::var_os("R64M_NO_X86_ORDER").is_some() {
        return false;
    }
    unsafe { libc::prctl(0x4d4d_444c, 1 as libc::c_ulong, 0 as libc::c_ulong, 0 as libc::c_ulong, 0 as libc::c_ulong) == 0 }
}

/// What the kernel does for a thread that ends, before the host's thread does: the
/// word the guest asked to have cleared is cleared and one who waits on it woken.
/// No signal is taken by the thread from here: none of the guest's can be delivered
/// to it any more, and the kernel will give those of the process to another.
pub fn thread_ends(m: &mut Mem, s: &Sys) {
    super::signal::host_mask(libc::SIG_SETMASK, !0);
    // Its robust list first, as the kernel has the order (R133).
    let tid = unsafe { libc::gettid() };
    let head = s.proc().robust.remove(&tid);
    if let Some(head) = head {
        robust_death(m, head, tid as u32);
    }
    if s.clear_tid != 0 && m.write_u32(s.clear_tid, 0).is_ok() {
        // FUTEX_WAKE, one waiter.
        let _ = raw(libc::SYS_futex, [m.base() as u64 + s.clear_tid, 1, 1, 0, 0, 0]);
    }
}

/// The same, for a traced thread, which then ends: the word cleared and its waiter
/// woken by the host's kernel (`set_tid_address`) as it ends.
pub fn thread_ends_at_once(m: &mut Mem, s: &Sys, code: i32) -> ! {
    super::signal::host_mask(libc::SIG_SETMASK, !0);
    let tid = unsafe { libc::gettid() };
    let head = s.proc().robust.remove(&tid);
    if let Some(head) = head {
        robust_death(m, head, tid as u32);
    }
    let word = if s.clear_tid != 0 && m.read_u32(s.clear_tid).is_ok() { m.base() as u64 + s.clear_tid } else { 0 };
    unsafe {
        libc::syscall(libc::SYS_set_tid_address, word);
        libc::syscall(libc::SYS_exit, code as libc::c_long);
    }
    unreachable!("a thread that has ended")
}

/// The process ends by its own doing: every thread's robust list is walked, as the
/// kernel walks each as each thread ends (R133). The other threads still run: what
/// they do to their lists meanwhile is not waited for, and the walk is of no more
/// entries than the kernel's.
pub fn process_ends(m: &mut Mem, s: &Sys) {
    let lists: Vec<(i32, u64)> = std::mem::take(&mut s.proc().robust).into_iter().collect();
    for (tid, head) in lists {
        robust_death(m, head, tid as u32);
    }
}

/// A thread's robust list, walked as the kernel walks it when the thread ends
/// (`exit_robust_list`). The head is three words: the first entry (the list is a
/// ring that ends at the head), how far from an entry its lock's word is, and an
/// entry the thread was taking or letting go of when it ended, which may not be in
/// the ring. An entry's lowest bit says its lock is one that passes priority on.
fn robust_death(m: &mut Mem, head: u64, tid: u32) {
    const MOST: usize = 2048;
    let (Ok(mut entry), Ok(offset), Ok(pending)) = (m.read_u64(head), m.read_u64(head.wrapping_add(8)), m.read_u64(head.wrapping_add(16))) else {
        return;
    };
    let mut walked = 0;
    while entry & !1 != head && walked < MOST {
        // The next is read before this one's lock is let go: its owner may free it.
        let next = m.read_u64(entry & !1);
        if entry != pending {
            lock_of_the_dead(m, (entry & !1).wrapping_add(offset), tid, entry & 1 != 0, false);
        }
        let Ok(next) = next else { break };
        entry = next;
        walked += 1;
    }
    if pending != 0 {
        lock_of_the_dead(m, (pending & !1).wrapping_add(offset), tid, pending & 1 != 0, true);
    }
}

/// One lock of a thread that has ended (`handle_futex_death`): if its word says the
/// thread owns it, the word is made to say that the owner died, keeping the bit
/// that says somebody waits, and one who waits is woken. (Of a lock that passes
/// priority on, the kernel's own state wakes the waiter as the host's thread ends.)
fn lock_of_the_dead(m: &mut Mem, at: u64, tid: u32, passes_priority: bool, pending: bool) {
    const WAITERS: u32 = 0x8000_0000;
    const OWNER_DIED: u32 = 0x4000_0000;
    const OWNER: u32 = 0x3fff_ffff;
    if at % 4 != 0 {
        return;
    }
    let wake = |m: &Mem| {
        // FUTEX_WAKE, one waiter, by a key that finds one in any process.
        let _ = raw(libc::SYS_futex, [m.base() as u64 + at, 1, 1, 0, 0, 0]);
    };
    loop {
        let Ok(word) = m.read_u32(at) else { return };
        // Ended between letting the word go and telling the one who waits.
        if pending && !passes_priority && word == 0 {
            wake(m);
            return;
        }
        if word & OWNER != tid {
            return;
        }
        match m.swap_if(at, 32, word as u64, (word & WAITERS | OWNER_DIED) as u64) {
            Ok(true) => {
                if !passes_priority && word & WAITERS != 0 {
                    wake(m);
                }
                return;
            }
            Ok(false) => {}
            Err(_) => return,
        }
    }
}

/// `mincore` (R134): for each of the guest's pages from `addr`, a byte whose lowest
/// bit says the page is in memory. The pages are the host's, and it is asked.
fn mincore(m: &mut Mem, addr: u64, len: u64, into: u64) -> Result<u64, u64> {
    let page = super::PAGE;
    if addr % page != 0 {
        return Err(EINVAL);
    }
    let pages = len.div_ceil(page);
    buf(m, into, pages)?;
    if m.check(into, pages, crate::mem::Access::Write).is_err() {
        return Err(EFAULT);
    }
    if pages == 0 {
        return Ok(0);
    }
    if m.check(addr, pages * page, crate::mem::Access::Read).is_err() {
        // Mapped, and not to be read, is in the kernel's eyes mapped all the same;
        // r64m's list has no other word for it here, and the kernel says ENOMEM
        // only of what is not mapped. What is mapped and closed is asked below.
        if !m.mapped_in(addr, addr + pages * page) {
            return Err(libc::ENOMEM as u64);
        }
    }
    // By the host's pages, which may be larger than the guest's: each of the
    // guest's pages is in memory if the host's page under it is.
    let host_page = m.host_page();
    let (first, last) = (addr & !(host_page - 1), (addr + pages * page).next_multiple_of(host_page));
    let mut host = vec![0u8; ((last - first) / host_page) as usize];
    raw(libc::SYS_mincore, [m.base() as u64 + first, last - first, host.as_mut_ptr() as u64, 0, 0, 0])?;
    let answer: Vec<u8> = (0..pages).map(|i| host[((addr + i * page - first) / host_page) as usize] & 1).collect();
    m.write_bytes(into, &answer).map_err(|_| EFAULT)?;
    Ok(0)
}

/// `utime` (seconds), `utimes` and `futimesat` (seconds and microseconds), as the
/// call arm64 has for all three (R135): the two times, or now for both where none
/// are given.
fn times(m: &Mem, n: u64, a: [u64; 6]) -> Result<u64, u64> {
    let (dir, path, times) = if n == 261 { (a[0], a[1], a[2]) } else { (AT_FDCWD, a[0], a[1]) };
    let mut ts = [0u64; 4];
    if times != 0 {
        for i in 0..2u64 {
            let (seconds, micro) = if n == 132 {
                (m.read_u64(times + 8 * i).map_err(|_| EFAULT)?, 0)
            } else {
                (m.read_u64(times + 16 * i).map_err(|_| EFAULT)?, m.read_u64(times + 16 * i + 8).map_err(|_| EFAULT)?)
            };
            if micro >= 1_000_000 {
                return Err(EINVAL);
            }
            ts[2 * i as usize] = seconds;
            ts[2 * i as usize + 1] = micro * 1000;
        }
    }
    raw(libc::SYS_utimensat, [dir, p(m, path)?, if times == 0 { 0 } else { ts.as_ptr() as u64 }, 0, 0, 0])
}

/// `getdents64` into the host's `room` bytes at `into`, but for the descriptor of
/// the shared cache in a listing of a process's descriptors (R184). A call that
/// read nothing else is made again, that the end is not said before it is reached.
fn getdents64(fd: u64, into: u64, room: u64) -> Result<u64, u64> {
    loop {
        let got = raw(libc::SYS_getdents64, [fd, into, room, 0, 0, 0])?;
        if got == 0 || crate::jit::cache::shared_fd().is_none() {
            return Ok(got);
        }
        let entries = unsafe { std::slice::from_raw_parts_mut(into as *mut u8, got as usize) };
        let left = hide_own(fd, entries);
        if left > 0 {
            return Ok(left as u64);
        }
    }
}

/// What is left of the entries (`getdents64`'s) of directory `fd` once the shared
/// cache's descriptor is taken out, if it is a listing of a process's descriptors
/// (`/proc/PID/fd`, `/proc/PID/task/TID/fd`): an entry named by a number whose link
/// is the region's (`/memfd:r64m`). How many bytes are left.
fn hide_own(fd: u64, entries: &mut [u8]) -> usize {
    let mut len = entries.len();
    let Ok(dir) = std::fs::read_link(format!("/proc/self/fd/{fd}")) else { return len };
    let Some(dir) = dir.to_str() else { return len };
    let number = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let parts: Vec<&str> = dir.split('/').collect();
    let listing = match parts.as_slice() {
        ["", "proc", pid, "fd"] => number(pid),
        ["", "proc", pid, "task", tid, "fd"] => number(pid) && number(tid),
        _ => false,
    };
    if !listing {
        return len;
    }
    let mut at = 0;
    while at + 19 < len {
        let reclen = u16::from_le_bytes([entries[at + 16], entries[at + 17]]) as usize;
        if reclen < 20 || at + reclen > len {
            break;
        }
        let name = &entries[at + 19..at + reclen];
        let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())];
        let ours = std::str::from_utf8(name).ok().filter(|n| number(n)).is_some_and(|n| {
            std::fs::read_link(format!("{dir}/{n}")).is_ok_and(|to| to.as_os_str().as_encoded_bytes().starts_with(b"/memfd:r64m"))
        });
        if ours {
            entries.copy_within(at + reclen..len, at);
            len -= reclen;
        } else {
            at += reclen;
        }
    }
    len
}

/// A call on the shared cache's descriptor `own` (R184), answered as if it were
/// not open; or one that would touch it, made around it. None for any other.
fn own_descriptor(n: u64, a: &[u64; 6], own: u64) -> Option<Result<u64, u64>> {
    match n {
        // The calls whose first argument is a descriptor that the guest could
        // make with it: read, write, close, fstat, lseek, ioctl, pread64, pwrite64,
        // readv, writev, dup, dup2, fcntl, flock, fsync, fdatasync, ftruncate,
        // getdents, fchdir, fchmod, fchown, fstatfs, fsetxattr, fgetxattr,
        // flistxattr, fremovexattr, getdents64, fallocate, dup3, preadv, pwritev,
        // syncfs, preadv2, pwritev2.
        0 | 1 | 3 | 5 | 8 | 16..=20 | 32 | 33 | 72..=75 | 77 | 78 | 81 | 91 | 93 | 138 | 190 | 193 | 196 | 199 | 217 | 285 | 292 | 295 | 296 | 306 | 327 | 328 if a[0] == own => Some(Err(libc::EBADF as u64)),
        // dup2 and dup3 onto its number: it is moved first.
        33 | 292 if a[1] == own => {
            crate::jit::cache::move_shared();
            None
        }
        // close_range over it: the rest of the range.
        436 if a[0] <= own && own <= a[1] => {
            if a[0] < own
                && let Err(e) = raw(libc::SYS_close_range, [a[0], own - 1, a[2], 0, 0, 0])
            {
                return Some(Err(e));
            }
            Some(if own < a[1] { raw(libc::SYS_close_range, [own + 1, a[1], a[2], 0, 0, 0]) } else { Ok(0) })
        }
        _ => None,
    }
}

/// The older `getdents` (R135): the directory's entries as the kernel gave them
/// before the newer call. An entry is as long in both forms; the older has the
/// name one byte earlier and the entry's kind as its last byte, where the newer
/// has the kind before the name. So the newer call fills the guest's room and each
/// entry is turned about where it lies.
fn getdents(m: &mut Mem, fd: u64, into: u64, room: u64) -> Result<u64, u64> {
    let host = buf(m, into, room)?;
    let got = getdents64(fd, host, room)?;
    let mut entries = vec![0u8; got as usize];
    m.read_bytes(into, &mut entries).map_err(|_| EFAULT)?;
    let mut at = 0;
    while at + 19 <= entries.len() {
        let len = u16::from_le_bytes([entries[at + 16], entries[at + 17]]) as usize;
        if len < 20 || at + len > entries.len() {
            break;
        }
        let kind = entries[at + 18];
        entries.copy_within(at + 19..at + len, at + 18);
        entries[at + len - 1] = kind;
        at += len;
    }
    m.write_bytes(into, &entries).map_err(|_| EFAULT)?;
    Ok(got)
}

/// `io_submit` (R138): each request's buffer, or its list of pieces, made the
/// host's while it is handed in (the kernel reads a request then, and keeps what it
/// needs), and put back after. The kernel is given the guest's own requests by
/// their host addresses, so that what it says of one later names it: by its host
/// address, made the guest's where it is read (`io_getevents`). Requests not to be
/// written in place, or not to be read, end the batch there, as the kernel's own
/// first failure does.
fn io_submit(m: &mut Mem, context: u64, count: u64, list: u64) -> Result<u64, u64> {
    const BAD: u64 = 0xffff_ffff_ffff_f000;
    if count as i64 <= 0 {
        return raw(libc::SYS_io_submit, [m.base() as u64 + context, count, 0, 0, 0, 0]);
    }
    let count = count.min(1 << 16);
    let mut pointers = Vec::with_capacity(count as usize);
    let mut put_back = Vec::new();
    let mut pieces: Vec<Vec<libc::iovec>> = Vec::new();
    for i in 0..count {
        let Ok(request) = m.read_u64(list + 8 * i) else { break };
        let (Ok(head), Ok(buffer), Ok(length)) = (m.read_u64(request + 16), m.read_u64(request + 24), m.read_u64(request + 32)) else { break };
        let host_buffer = match head & 0xffff {
            // PREAD, PWRITE.
            0 | 1 => buf(m, buffer, length).unwrap_or(BAD),
            // PREADV, PWRITEV: a list of pieces.
            7 | 8 => {
                let mut list = Vec::new();
                for j in 0..length.min(1024) {
                    let (Ok(at), Ok(len)) = (m.read_u64(buffer + 16 * j), m.read_u64(buffer + 16 * j + 8)) else { break };
                    list.push(libc::iovec { iov_base: buf(m, at, len).unwrap_or(BAD) as *mut libc::c_void, iov_len: len as usize });
                }
                let at = if list.len() as u64 == length.min(1024) { list.as_ptr() as u64 } else { BAD };
                pieces.push(list);
                at
            }
            _ => buffer,
        };
        if host_buffer != buffer && m.write_u64(request + 24, host_buffer).is_err() {
            break;
        }
        put_back.push((request, buffer));
        pointers.push(m.base() as u64 + request);
    }
    let done = if pointers.is_empty() { Err(EFAULT) } else { raw(libc::SYS_io_submit, [m.base() as u64 + context, pointers.len() as u64, pointers.as_ptr() as u64, 0, 0, 0]) };
    for (request, buffer) in put_back {
        let _ = m.write_u64(request + 24, buffer);
    }
    done
}

/// What the kernel says of a request (`io_event`): its word, the request by its
/// address, two results. The address it was given is the host's.
fn event_to_guest(m: &mut Mem, at: u64) {
    if let Ok(request) = m.read_u64(at + 8) {
        let base = m.base() as u64;
        if request >= base && request - base < m.size() {
            let _ = m.write_u64(at + 8, request - base);
        }
    }
}

/// `io_getevents` and `io_pgetevents` (R138).
fn io_getevents(m: &mut Mem, context: u64, least: u64, most: u64, events: u64, time: u64, mask: Option<(u64, u64)>) -> Result<u64, u64> {
    let into = buf(m, events, most.min(1 << 20).saturating_mul(32))?;
    let time = buf(m, time, if time == 0 { 0 } else { 16 })?;
    let host_mask = match mask {
        Some((set, size)) => Some([p(m, set)?, size]),
        None => None,
    };
    let got = match &host_mask {
        Some(host_mask) => raw(libc::SYS_io_pgetevents, [m.base() as u64 + context, least, most, into, time, host_mask.as_ptr() as u64])?,
        None => raw(libc::SYS_io_getevents, [m.base() as u64 + context, least, most, into, time, 0])?,
    };
    for i in 0..got {
        event_to_guest(m, events + 32 * i);
    }
    Ok(got)
}

/// `io_cancel` (R138): the request by its host address, as it was handed in.
fn io_cancel(m: &mut Mem, context: u64, request: u64, result: u64) -> Result<u64, u64> {
    let into = buf(m, result, 32)?;
    let got = raw(libc::SYS_io_cancel, [m.base() as u64 + context, p(m, request)?, into, 0, 0, 0])?;
    event_to_guest(m, result);
    Ok(got)
}

/// `wait4` (R140): a stop of a process r64m traces for the guest is what the guest
/// is to be told of it, or none and the wait goes on; another is as the host says.
fn wait4(m: &mut Mem, pid: u64, status: u64, options: u64, usage: u64) -> Result<u64, u64> {
    let usage = buf(m, usage, if usage == 0 { 0 } else { 144 })?;
    loop {
        let mut st: i32 = 0;
        let r = raw(libc::SYS_wait4, [pid, &mut st as *mut i32 as u64, options, usage, 0, 0])?;
        if r != 0 {
            let tid = r as i32;
            if st & 0xff == 0x7f {
                match super::trace::classify(tid, st) {
                    Some(told) => st = told,
                    None => continue,
                }
            } else {
                super::trace::gone(tid);
            }
            if status != 0 {
                m.write_u32(status, st as u32).map_err(|_| EFAULT)?;
            }
        }
        return Ok(r);
    }
}

/// `waitid` (R140): the same, for what it says of a stop of a tracee (CLD_TRAPPED).
fn waitid(m: &mut Mem, kind: u64, id: u64, info: u64, options: u64, usage: u64) -> Result<u64, u64> {
    let usage = buf(m, usage, if usage == 0 { 0 } else { 144 })?;
    loop {
        let mut si = [0u8; 128];
        let r = raw(libc::SYS_waitid, [kind, id, si.as_mut_ptr() as u64, options, usage, 0])?;
        let code = i32::from_le_bytes(si[8..12].try_into().expect("four"));
        let tid = i32::from_le_bytes(si[16..20].try_into().expect("four"));
        if code == 4 && tid != 0 {
            let status = i32::from_le_bytes(si[24..28].try_into().expect("four"));
            match super::trace::classify(tid, status << 8 | 0x7f) {
                Some(told) => si[24..28].copy_from_slice(&(told >> 8).to_le_bytes()),
                None => continue,
            }
        } else if matches!(code, 1..=3) {
            super::trace::gone(tid);
        }
        if info != 0 {
            m.write_bytes(info, &si).map_err(|_| EFAULT)?;
        }
        return Ok(r);
    }
}

/// `get_robust_list`: where a thread's list is and how long its head, for a thread
/// of this process (0: the one that asks). Of another process's it is not said: its
/// addresses are of that process's memory.
fn get_robust_list(m: &mut Mem, s: &Sys, thread: u64, head_at: u64, len_at: u64) -> Result<u64, u64> {
    let tid = if thread == 0 { unsafe { libc::gettid() } } else { thread as i32 };
    let head = match s.proc().robust.get(&tid) {
        Some(&head) => head,
        None if std::path::Path::new(&format!("/proc/self/task/{tid}")).exists() => 0,
        None => return Err(libc::ESRCH as u64),
    };
    m.write_u64(head_at, head).map_err(|_| EFAULT)?;
    m.write_u64(len_at, 24).map_err(|_| EFAULT)?;
    Ok(0)
}

/// Will this signal, sent by the process to itself, end it: nothing is asked to be
/// done about it, it is one that ends a process when nothing is, and the thread
/// that sends it has not blocked it? (Another thread may have it open when this one
/// has not: then the process ends too, and that is not seen here.)
fn ends_the_process(s: &Sys, signal: u64) -> bool {
    // Those that do nothing or stop when nothing is asked: SIGCHLD, SIGCONT,
    // SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU, SIGURG, SIGWINCH.
    const SPARED: u64 = 1 << 16 | 1 << 17 | 1 << 18 | 1 << 19 | 1 << 20 | 1 << 21 | 1 << 22 | 1 << 27;
    (1..=64).contains(&signal) && SPARED >> (signal - 1) & 1 == 0 && s.proc().actions[signal as usize][0] == 0 && (signal == 9 || s.blocked >> (signal - 1) & 1 == 0)
}

/// The thread is about to let these signals in. If one of them waits at the kernel
/// and will end the process, what r64m does for a process that ends is done first.
pub fn about_to_let_in(m: &mut Mem, s: &Sys, let_in: u64) {
    let mut waits = 0u64;
    unsafe { libc::syscall(libc::SYS_rt_sigpending, &mut waits as *mut u64, 8usize) };
    if (1..=64).any(|signal| (waits & let_in) >> (signal - 1) & 1 != 0 && ends_the_process(s, signal)) {
        process_ends(m, s);
    }
}

/// The end of the guest's first thread while others go on (see `sys::end_thread`).
pub fn end_thread(m: &mut Mem, s: &Sys, code: i32) -> ! {
    thread_ends(m, s);
    // The host's thread, and nothing after it of r64m's: no more of the guest's
    // memory is touched.
    unsafe { libc::syscall(libc::SYS_exit, code as libc::c_long) };
    unreachable!("a thread that has ended")
}

/// Another program in this process: r64m started again with it, by the host's
/// `execve`, with r64m's own options as they were. What the kernel would refuse is
/// refused here first, while there is still a program to tell.
fn execve(m: &Mem, s: &Sys, path: u64, argv: u64, envp: u64) -> Result<u64, u64> {
    let name = string(m, path, 4096)?;
    execve_of(m, s, name, argv, envp)
}

/// `execveat` (R136): the program by a name under a directory's descriptor, or by
/// its own descriptor where the name is empty and that is asked (AT_EMPTY_PATH).
/// The kernel's own name for what a descriptor holds is the path r64m is started
/// again with.
fn execveat(m: &Mem, s: &Sys, dir: u64, path: u64, argv: u64, envp: u64, flags: u64) -> Result<u64, u64> {
    const EMPTY_PATH: u64 = 0x1000;
    const NOFOLLOW: u64 = 0x100;
    if flags & !(EMPTY_PATH | NOFOLLOW) != 0 {
        return Err(EINVAL);
    }
    let name = string(m, path, 4096)?;
    let held = |fd: u64| -> Result<(), u64> { if unsafe { libc::fcntl(fd as i32, libc::F_GETFD) } < 0 { Err(libc::EBADF as u64) } else { Ok(()) } };
    let name = if name.first() == Some(&b'/') || (dir == AT_FDCWD && !name.is_empty()) {
        name
    } else if name.is_empty() {
        if flags & EMPTY_PATH == 0 {
            return Err(ENOENT);
        }
        held(dir)?;
        format!("/proc/self/fd/{}", dir as i32).into_bytes()
    } else {
        held(dir)?;
        let mut under = format!("/proc/self/fd/{}/", dir as i32).into_bytes();
        under.extend(name);
        under
    };
    execve_of(m, s, name, argv, envp)
}

fn execve_of(m: &Mem, s: &Sys, name: Vec<u8>, argv: u64, envp: u64) -> Result<u64, u64> {
    if name.is_empty() {
        return Err(ENOENT);
    }
    let file = CString::new(name).expect("no zero inside");
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::stat(file.as_ptr(), &mut st) } != 0 || unsafe { libc::access(file.as_ptr(), libc::X_OK) } != 0 {
        return Err(errno());
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(EACCES);
    }
    // A program is an ELF file or begins with "#!": a shell is told of anything else
    // and may run it itself.
    let mut magic = [0u8; 4];
    let fd = unsafe { libc::open(file.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(errno());
    }
    let got = unsafe { libc::read(fd, magic.as_mut_ptr() as *mut libc::c_void, 4) };
    unsafe { libc::close(fd) };
    if !(got == 4 && magic == *b"\x7fELF" || got >= 2 && magic[..2] == *b"#!") {
        return Err(ENOEXEC);
    }
    // A program named by a descriptor of this process that closes on exec
    // (`fexecve`, `execveat` with AT_EMPTY_PATH): the host's `execve` would close
    // it before the new r64m opened it, where the kernel holds the file first. The
    // new r64m is given a copy that stays open, and closes it before the program's
    // first instruction (R177). A script so named the kernel refuses: its
    // interpreter could not open it.
    let by = [&b"/proc/self/fd/"[..], b"/dev/fd/"].iter().find_map(|p| file.as_bytes().strip_prefix(*p));
    let by = by.and_then(|n| std::str::from_utf8(n).ok()?.parse::<i32>().ok());
    let mut copy = None;
    if let Some(fd) = by {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags >= 0 && flags & libc::FD_CLOEXEC != 0 {
            if magic[..2] == *b"#!" {
                return Err(ENOENT);
            }
            let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD, 1000) };
            if dup < 0 {
                return Err(errno());
            }
            copy = Some(dup);
        }
    }
    let file = match copy {
        Some(dup) => CString::new(format!("/proc/self/fd/{dup}")).expect("no zero inside"),
        None => file,
    };

    let given = strings(m, argv)?;
    let env = strings(m, envp)?;
    let mut args: Vec<CString> = vec![CString::new(s.exe.as_bytes()).map_err(|_| EINVAL)?];
    for option in &s.options {
        args.push(CString::new(option.as_bytes()).map_err(|_| EINVAL)?);
    }
    // A traced program stops after its `execve` (R140): the r64m it is started in
    // is told so.
    // With the tracer's options and whether it stops at calls (R186), which the
    // r64m started forgets otherwise.
    if super::trace::before_exec() {
        args.push(CString::new(format!("--traced={}", super::trace::carried())).map_err(|_| EINVAL)?);
    }
    // RLIMIT_DATA and RLIMIT_AS, which are r64m's to keep (R159), likewise.
    args.push(CString::new(format!("--limits={}", s.limits_text())).map_err(|_| EINVAL)?);
    // The guest's filters of calls go on into the program it starts (R139).
    if s.seccomp.on() {
        args.push(CString::new(format!("--seccomp={}", s.seccomp.to_text())).map_err(|_| EINVAL)?);
    }
    if let Some(dup) = copy {
        args.push(CString::new(format!("--close={dup}")).map_err(|_| EINVAL)?);
    }
    // The cache shared through the process tree goes on to the new r64m (R183): its
    // descriptor left open across this `execve` alone.
    let shared = crate::jit::cache::shared_fd();
    if let Some(fd) = shared {
        args.push(CString::new(format!("--shared={fd}")).map_err(|_| EINVAL)?);
    }
    // The name the program is given for itself need not be its path.
    args.push(c"--argv0".to_owned());
    args.push(given.first().cloned().unwrap_or_else(|| file.clone()));
    args.push(file);
    args.extend(given.into_iter().skip(1));
    let list = |all: &[CString]| -> Vec<*const libc::c_char> {
        all.iter().map(|a| a.as_ptr()).chain([std::ptr::null()]).collect()
    };
    let (args, env) = (list(&args), list(&env));
    // What this process added to the cache of translations, before it is gone.
    crate::jit::cache::save();
    if let Some(fd) = shared {
        unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
    }
    unsafe { libc::execve(args[0], args.as_ptr(), env.as_ptr()) };
    let e = errno();
    if let Some(fd) = shared {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    if let Some(dup) = copy {
        unsafe { libc::close(dup) };
    }
    Err(e)
}

// ---- the table ---------------------------------------------------------------------------------

/// Answers call `n` of x86-64's numbering if it is one handed to the host's kernel.
pub fn call(c: &mut Cpu, m: &mut Mem, s: &mut Sys, n: u64, a: [u64; 6]) -> Option<Result<u64, u64>> {
    // The calls that wait, each one call of the host's: read, poll, readv, select,
    // pause, nanosleep, connect, accept, recvfrom, recvmsg, wait4, rt_sigtimedwait,
    // rt_sigsuspend, futex, clock_nanosleep, epoll_wait, waitid, pselect6, ppoll,
    // epoll_pwait, accept4. They are not made over a signal noted since r64m looked.
    struct Waits;
    impl Drop for Waits {
        fn drop(&mut self) {
            WAITS.set(false);
        }
    }
    WAITS.set(matches!(n, 0 | 7 | 19 | 23 | 34 | 35 | 42 | 43 | 45 | 47 | 61 | 128 | 130 | 202 | 219 | 230 | 232 | 247 | 270 | 271 | 281 | 288));
    let _waits = Waits;
    // A call whose arguments mean the same to both kernels, with those among the
    // first that are pointers named by a mask (bit 0: the first argument).
    let same = |m: &Mem, number: libc::c_long, pointers: u8| -> Result<u64, u64> {
        let mut host = a;
        for (i, arg) in host.iter_mut().enumerate() {
            if pointers >> i & 1 != 0 {
                *arg = p(m, *arg)?;
            }
        }
        raw(number, host)
    };
    // The descriptor of the cache shared through the process tree is r64m's (R184).
    if let Some(own) = crate::jit::cache::shared_fd()
        && let Some(done) = own_descriptor(n, &a, own as u64)
    {
        return Some(done);
    }
    Some(match n {
        // ---- files
        0 => buf(m, a[1], a[2]).and_then(|to| raw(libc::SYS_read, [a[0], to, a[2], 0, 0, 0])),
        2 => open(m, s, AT_FDCWD, a[0], a[1], a[2]),
        3 => same(m, libc::SYS_close, 0),
        4 => stat_at(m, AT_FDCWD, a[0], a[1], 0),
        5 => {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(a[0] as i32, &mut st) } != 0 { Err(errno()) } else { put_stat(m, a[1], &st) }
        }
        6 => stat_at(m, AT_FDCWD, a[0], a[1], libc::AT_SYMLINK_NOFOLLOW as u64),
        7 => {
            // poll: the time to wait in milliseconds, or for ever if negative.
            let ms = a[2] as i32;
            let wait = libc::timespec { tv_sec: (ms / 1000) as _, tv_nsec: (ms % 1000 * 1_000_000) as _ };
            let wait = if ms < 0 { 0 } else { &wait as *const libc::timespec as u64 };
            buf(m, a[0], a[1].saturating_mul(8)).and_then(|fds| raw(libc::SYS_ppoll, [fds, a[1], wait, 0, 0, 0]))
        }
        8 => same(m, libc::SYS_lseek, 0),
        17 => buf(m, a[1], a[2]).and_then(|to| raw(libc::SYS_pread64, [a[0], to, a[2], a[3], 0, 0])),
        18 => buf(m, a[1], a[2]).and_then(|from| raw(libc::SYS_pwrite64, [a[0], from, a[2], a[3], 0, 0])),
        19 => vector(m, libc::SYS_readv, a[0], a[1], a[2], 0),
        21 => p(m, a[0]).and_then(|path| raw(libc::SYS_faccessat, [AT_FDCWD, path, a[1], 0, 0, 0])),
        22 => buf(m, a[0], 8).and_then(|fds| raw(libc::SYS_pipe2, [fds, 0, 0, 0, 0, 0])),
        32 => same(m, libc::SYS_dup, 0),
        33 => {
            // dup2 of a descriptor onto itself says whether it is open; dup3 refuses.
            if a[0] == a[1] {
                raw(libc::SYS_fcntl, [a[0], 1, 0, 0, 0, 0]).map(|_| a[1])
            } else {
                raw(libc::SYS_dup3, [a[0], a[1], 0, 0, 0, 0])
            }
        }
        40 => same(m, libc::SYS_sendfile, 1 << 2),
        72 => fcntl(m, a[0], a[1], a[2]),
        73 => same(m, libc::SYS_flock, 0),
        74 => same(m, libc::SYS_fsync, 0),
        221 => same(m, libc::SYS_fadvise64, 0),
        75 => same(m, libc::SYS_fdatasync, 0),
        76 => p(m, a[0]).and_then(|path| raw(libc::SYS_truncate, [path, a[1], 0, 0, 0, 0])),
        77 => same(m, libc::SYS_ftruncate, 0),
        79 => buf(m, a[0], a[1]).and_then(|to| raw(libc::SYS_getcwd, [to, a[1], 0, 0, 0, 0])),
        80 => same(m, libc::SYS_chdir, 1),
        81 => same(m, libc::SYS_fchdir, 0),
        82 => p(m, a[0]).and_then(|from| p(m, a[1]).and_then(|to| raw(libc::SYS_renameat, [AT_FDCWD, from, AT_FDCWD, to, 0, 0]))),
        83 => p(m, a[0]).and_then(|path| raw(libc::SYS_mkdirat, [AT_FDCWD, path, a[1], 0, 0, 0])),
        84 => p(m, a[0]).and_then(|path| raw(libc::SYS_unlinkat, [AT_FDCWD, path, libc::AT_REMOVEDIR as u64, 0, 0, 0])),
        86 => p(m, a[0]).and_then(|from| p(m, a[1]).and_then(|to| raw(libc::SYS_linkat, [AT_FDCWD, from, AT_FDCWD, to, 0, 0]))),
        87 => p(m, a[0]).and_then(|path| raw(libc::SYS_unlinkat, [AT_FDCWD, path, 0, 0, 0, 0])),
        88 => p(m, a[0]).and_then(|target| p(m, a[1]).and_then(|link| raw(libc::SYS_symlinkat, [target, AT_FDCWD, link, 0, 0, 0]))),
        89 => readlink(m, s, AT_FDCWD, a[0], a[1], a[2]),
        90 => p(m, a[0]).and_then(|path| raw(libc::SYS_fchmodat, [AT_FDCWD, path, a[1], 0, 0, 0])),
        91 => same(m, libc::SYS_fchmod, 0),
        92 => p(m, a[0]).and_then(|path| raw(libc::SYS_fchownat, [AT_FDCWD, path, a[1], a[2], 0, 0])),
        93 => same(m, libc::SYS_fchown, 0),
        // lchown: the link itself, not what it names (dpkg sets the owner of every
        // symbolic link it unpacks so: R065).
        94 => p(m, a[0]).and_then(|path| raw(libc::SYS_fchownat, [AT_FDCWD, path, a[1], a[2], libc::AT_SYMLINK_NOFOLLOW as u64, 0])),
        95 => same(m, libc::SYS_umask, 0),
        137 => same(m, libc::SYS_statfs, 0b11),
        138 => same(m, libc::SYS_fstatfs, 0b10),
        217 => buf(m, a[1], a[2]).and_then(|to| getdents64(a[0], to, a[2])),
        257 => open(m, s, a[0], a[1], a[2], a[3]),
        258 => same(m, libc::SYS_mkdirat, 0b10),
        260 => same(m, libc::SYS_fchownat, 0b10),
        262 => stat_at(m, a[0], a[1], a[2], a[3]),
        263 => same(m, libc::SYS_unlinkat, 0b10),
        264 => same(m, libc::SYS_renameat, 0b1010),
        265 => same(m, libc::SYS_linkat, 0b1010),
        266 => same(m, libc::SYS_symlinkat, 0b101),
        267 => readlink(m, s, a[0], a[1], a[2], a[3]),
        268 => same(m, libc::SYS_fchmodat, 0b10),
        269 => same(m, libc::SYS_faccessat, 0b10),
        280 => same(m, libc::SYS_utimensat, 0b110),
        // The calls of files that arm64 has only in their newer forms (R135): each
        // is its newer kin with what the older one left unsaid.
        // creat: open, to write, made if it is not there and emptied if it is.
        85 => open(m, s, AT_FDCWD, a[0], 0o1101, a[1]),
        // utime (seconds), utimes and futimesat (seconds and microseconds): the
        // two times, or now for both where none are given.
        132 | 235 | 261 => times(m, n, a),
        133 => p(m, a[0]).and_then(|path| raw(libc::SYS_mknodat, [AT_FDCWD, path, a[1], a[2], 0, 0])),
        259 => same(m, libc::SYS_mknodat, 0b10),
        78 => getdents(m, a[0], a[1], a[2]),
        // And those that are the same on both.
        187 => same(m, libc::SYS_readahead, 0),
        162 => same(m, libc::SYS_sync, 0),
        306 => same(m, libc::SYS_syncfs, 0),
        // Extended attributes: of a path, of a link itself, of a descriptor.
        188 => same(m, libc::SYS_setxattr, 0b111),
        189 => same(m, libc::SYS_lsetxattr, 0b111),
        190 => same(m, libc::SYS_fsetxattr, 0b110),
        191 => same(m, libc::SYS_getxattr, 0b111),
        192 => same(m, libc::SYS_lgetxattr, 0b111),
        193 => same(m, libc::SYS_fgetxattr, 0b110),
        194 => same(m, libc::SYS_listxattr, 0b11),
        195 => same(m, libc::SYS_llistxattr, 0b11),
        196 => same(m, libc::SYS_flistxattr, 0b10),
        197 => same(m, libc::SYS_removexattr, 0b11),
        198 => same(m, libc::SYS_lremovexattr, 0b11),
        199 => same(m, libc::SYS_fremovexattr, 0b10),
        253 => raw(libc::SYS_inotify_init1, [0; 6]),
        294 => same(m, libc::SYS_inotify_init1, 0),
        254 => same(m, libc::SYS_inotify_add_watch, 0b10),
        255 => same(m, libc::SYS_inotify_rm_watch, 0),
        275 => same(m, libc::SYS_splice, 0b1010),
        276 => same(m, libc::SYS_tee, 0),
        278 => vector(m, libc::SYS_vmsplice, a[0], a[1], a[2], a[3]),
        319 => same(m, libc::SYS_memfd_create, 0b1),
        326 => same(m, libc::SYS_copy_file_range, 0b1010),
        327 | 328 => {
            if a[2] > 1024 {
                return Some(Err(EINVAL));
            }
            let mut pieces = Vec::with_capacity(a[2] as usize);
            for i in 0..a[2] {
                let (at, len) = (m.read_u64(a[1] + 16 * i), m.read_u64(a[1] + 16 * i + 8));
                let (Ok(at), Ok(len)) = (at, len) else { return Some(Err(EFAULT)) };
                match buf(m, at, len) {
                    Ok(host) => pieces.push(libc::iovec { iov_base: host as *mut libc::c_void, iov_len: len as usize }),
                    Err(e) => return Some(Err(e)),
                }
            }
            raw(if n == 327 { libc::SYS_preadv2 } else { libc::SYS_pwritev2 }, [a[0], pieces.as_ptr() as u64, a[2], a[3], a[4], a[5]])
        }
        436 => same(m, libc::SYS_close_range, 0),
        // openat2: how to open is three words, the first the flags, which the two
        // kernels number differently in four places.
        437 => {
            if a[3] < 24 {
                return Some(Err(EINVAL));
            }
            let mut how = vec![0u8; a[3].min(4096) as usize];
            if m.read_bytes(a[2], &mut how).is_err() {
                return Some(Err(EFAULT));
            }
            let flags = u64::from_le_bytes(how[..8].try_into().expect("eight"));
            how[..8].copy_from_slice(&open_flags(flags, true).to_le_bytes());
            p(m, a[1]).and_then(|path| raw(libc::SYS_openat2, [a[0], path, how.as_ptr() as u64, how.len() as u64, 0, 0]))
        }
        452 => same(m, 452, 0b10),
        285 => same(m, libc::SYS_fallocate, 0),
        292 => raw(libc::SYS_dup3, [a[0], a[1], open_flags(a[2], true), 0, 0, 0]),
        293 => buf(m, a[0], 8).and_then(|fds| raw(libc::SYS_pipe2, [fds, open_flags(a[1], true), 0, 0, 0, 0])),
        295 => vector(m, libc::SYS_preadv, a[0], a[1], a[2], a[3]),
        296 => vector(m, libc::SYS_pwritev, a[0], a[1], a[2], a[3]),
        316 => same(m, libc::SYS_renameat2, 0b1010),
        332 => same(m, libc::SYS_statx, 0b1_0010),
        439 => same(m, libc::SYS_faccessat2, 0b10),
        16 => ioctl(m, a[0], a[1], a[2]),
        271 => {
            if a[3] != 0 {
                s.waited_with = m.read_u64(a[3]).ok();
            }
            same(m, libc::SYS_ppoll, 0b1101)
        }

        // ---- sockets, and waiting for several things at once
        23 => select(m, a),
        41 => same(m, libc::SYS_socket, 0),
        42 => same(m, libc::SYS_connect, 0b10),
        43 => same(m, libc::SYS_accept, 0b110),
        44 => buf(m, a[1], a[2]).and_then(|from| p(m, a[4]).and_then(|to| raw(libc::SYS_sendto, [a[0], from, a[2], a[3], to, a[5]]))),
        45 => same(m, libc::SYS_recvfrom, 0b11_0010),
        46 => message(m, libc::SYS_sendmsg, a[0], a[1], a[2]),
        307 => messages(m, libc::SYS_sendmsg, a[0], a[1], a[2], a[3]),
        299 => messages(m, libc::SYS_recvmsg, a[0], a[1], a[2], a[3]),
        47 => message(m, libc::SYS_recvmsg, a[0], a[1], a[2]),
        48 => same(m, libc::SYS_shutdown, 0),
        49 => same(m, libc::SYS_bind, 0b10),
        50 => same(m, libc::SYS_listen, 0),
        51 => same(m, libc::SYS_getsockname, 0b110),
        52 => same(m, libc::SYS_getpeername, 0b110),
        53 => same(m, libc::SYS_socketpair, 0b1000),
        54 => same(m, libc::SYS_setsockopt, 0b1000),
        55 => same(m, libc::SYS_getsockopt, 0b1_1000),
        213 => raw(libc::SYS_epoll_create1, [0; 6]),
        232 => epoll_wait(m, a[0], a[1], a[2], a[3], 0, 8),
        // (With a set of signals blocked while it waits, as `epoll_pwait` has.)
        441 => {
            if a[4] != 0 {
                s.waited_with = m.read_u64(a[4]).ok();
            }
            epoll_wait_nanoseconds(m, a[0], a[1], a[2], a[3], a[4], a[5])
        }
        // The kernel's asynchronous I/O (R138): a context is made and ended where
        // the guest's memory is kept (`sys.rs`); a request names the guest's
        // memory, which is made the host's as it is handed in.
        209 => io_submit(m, a[0], a[1], a[2]),
        208 => io_getevents(m, a[0], a[1], a[2], a[3], a[4], None),
        333 => {
            let mask = if a[5] == 0 {
                None
            } else {
                let (Ok(set), Ok(size)) = (m.read_u64(a[5]), m.read_u64(a[5] + 8)) else { return Some(Err(EFAULT)) };
                if set != 0 {
                    s.waited_with = m.read_u64(set).ok();
                }
                Some((set, size))
            };
            io_getevents(m, a[0], a[1], a[2], a[3], a[4], mask)
        }
        210 => io_cancel(m, a[0], a[1], a[2]),
        251 => same(m, libc::SYS_ioprio_set, 0),
        252 => same(m, libc::SYS_ioprio_get, 0),
        // Landlock: what is given is laid out the same on both. A process that
        // restricts itself restricts r64m with it, which is the process: a program
        // it may not read, r64m may not start (said, R138).
        444 => same(m, 444, 0b1),
        445 => same(m, 445, 0b100),
        446 => same(m, 446, 0),
        447 => same(m, 447, 0),
        448 => same(m, 448, 0),
        // remap_file_pages: the kernel's own, on the host's pages under the guest's
        // (the host's are as large where it is allowed: `Mem::adopt`'s rule).
        216 => p(m, a[0]).and_then(|at| raw(libc::SYS_remap_file_pages, [at, a[1], a[2], a[3], a[4], 0])),
        // The newer calls of mounting, as `mount` is: handed on.
        428 => same(m, 428, 0b10),
        429 => same(m, 429, 0b1010),
        430 => same(m, 430, 0b1),
        431 => same(m, 431, 0b1100),
        432 => same(m, 432, 0),
        433 => same(m, 433, 0b10),
        442 => same(m, 442, 0b1010),
        438 => same(m, 438, 0),
        // The memory of where a policy's home is: of the guest's addresses.
        450 => buf(m, a[0], a[1]).and_then(|at| raw(450, [at, a[1], a[2], a[3], 0, 0])),
        // process_madvise names another process's memory by its own addresses, as
        // process_vm_readv does: refused as that is (EPERM), which is also what a
        // container says.
        440 => Err(libc::EPERM as u64),
        // What x86-64 alone still has, from before: a container refuses each
        // (asked of hal, R138), and arm64's kernel has none of them.
        134 | 136 | 139 | 156 | 174 | 177 | 178 | 180..=185 | 236 => Err(libc::EPERM as u64),
        // And those that are not there at all on x86-64's kernel either: the
        // segments of 32-bit code, and epoll's first calls.
        205 | 211 | 214 | 215 => Err(ENOSYS),
        // POSIX timers (R137): the kernel's own. The signal a timer sends is the
        // host's to this process or to the thread named, and reaches the guest as
        // any signal does, with what the kernel says of it (that it is a
        // timer's, which, and its value), laid out the same on both.
        222 => same(m, libc::SYS_timer_create, 0b110),
        223 => same(m, libc::SYS_timer_settime, 0b1100),
        224 => same(m, libc::SYS_timer_gettime, 0b10),
        225 => same(m, libc::SYS_timer_getoverrun, 0),
        226 => same(m, libc::SYS_timer_delete, 0),
        227 => same(m, libc::SYS_clock_settime, 0b10),
        // The clock's adjustment, read or set: laid out the same on both.
        159 => same(m, libc::SYS_adjtimex, 0b1),
        305 => same(m, libc::SYS_clock_adjtime, 0b10),
        // POSIX message queues: the kernel's own.
        240 => p(m, a[0]).and_then(|name| p(m, a[3]).and_then(|about| raw(libc::SYS_mq_open, [name, open_flags(a[1], true), a[2], about, 0, 0]))),
        241 => same(m, libc::SYS_mq_unlink, 0b1),
        242 => same(m, libc::SYS_mq_timedsend, 0b10010),
        243 => same(m, libc::SYS_mq_timedreceive, 0b11010),
        244 => same(m, libc::SYS_mq_notify, 0b10),
        245 => same(m, libc::SYS_mq_getsetattr, 0b110),
        // futex_waitv: several words waited on at once. Each is told as three
        // words, the second the address.
        449 => {
            if a[1] == 0 || a[1] > 128 {
                return Some(Err(EINVAL));
            }
            let mut words = Vec::with_capacity(a[1] as usize);
            for i in 0..a[1] {
                let at = a[0] + 24 * i;
                let (Ok(value), Ok(address), Ok(rest)) = (m.read_u64(at), m.read_u64(at + 8), m.read_u64(at + 16)) else { return Some(Err(EFAULT)) };
                match buf(m, address, 4) {
                    Ok(host) => words.push([value, host, rest]),
                    Err(e) => return Some(Err(e)),
                }
            }
            p(m, a[3]).and_then(|until| raw(449, [words.as_ptr() as u64, a[1], a[2], until, a[4], 0]))
        }
        // The table of segments of the process's own (modify_ldt): read, there is
        // none; the default one, read, is as many zeros as asked, to 128 bytes; to
        // write one is for code of 16 and 32 bits, which r64m does not run. The
        // kernel answers as an int made unsigned (R167): an error comes back as
        // 32 bits, not as a negative number.
        154 => Ok(match a[0] {
            0 => 0,
            2 => {
                let n = a[2].min(128);
                match m.write_bytes(a[1], &vec![0; n as usize]) {
                    Ok(()) => n,
                    Err(_) => EFAULT.wrapping_neg() as u32 as u64,
                }
            }
            _ => ENOSYS.wrapping_neg() as u32 as u64,
        }),
        303 => same(m, libc::SYS_name_to_handle_at, 0b1110),
        // What reaches into the kernel or the machine itself, refused as a container
        // of Docker's refuses it whatever it is given (R137: asked of hal, each
        // one): bpf, perf_event_open, userfaultfd, io_uring's three, syslog, the
        // kernel's modules, swap, reboot, acct, kexec, the kernel's keys, quotas,
        // vhangup, the ports of the machine, lookup_dcookie, kcmp, the moving of
        // pages between nodes, fanotify, open_by_handle_at, the setting of the
        // time and of the host's names, pivot_root. r64m is for containers
        // (ADR 0017), and says what one says.
        321 | 298 | 323 | 425..=427 | 103 | 175 | 176 | 313 | 167 | 168 | 169 | 163 | 246 | 320 | 248..=250 | 179 | 443 | 153 | 172 | 173 | 212 | 312 | 279 | 256 | 300 | 301
        | 304 | 164 | 170 | 171 | 155 => Err(libc::EPERM as u64),
        // Not there, on purpose, and said so without a word: rseq (the kernel would
        // be given addresses of the guest's code to go back to, which mean nothing
        // to it; a C library goes on without); clone3 (a container says the same,
        // so that `clone` is taken, which is there).
        334 | 435 => Err(ENOSYS),
        233 => epoll_ctl(m, a[0], a[1], a[2], a[3]),
        270 => {
            // (The set is behind the pointer the last argument points at.)
            if a[5] != 0 {
                s.waited_with = m.read_u64(a[5]).ok().filter(|&at| at != 0).and_then(|at| m.read_u64(at).ok());
            }
            pselect(m, a)
        }
        281 => {
            if a[4] != 0 {
                s.waited_with = m.read_u64(a[4]).ok();
            }
            epoll_wait(m, a[0], a[1], a[2], a[3], a[4], a[5])
        }
        283 => same(m, libc::SYS_timerfd_create, 0),
        284 => raw(libc::SYS_eventfd2, [a[0], 0, 0, 0, 0, 0]),
        286 => same(m, libc::SYS_timerfd_settime, 0b1100),
        287 => same(m, libc::SYS_timerfd_gettime, 0b10),
        288 => same(m, libc::SYS_accept4, 0b110),
        // signalfd, signalfd4: the signals the guest has blocked are blocked on the
        // host too (`block_on_host`), so they wait where the descriptor finds them.
        282 => p(m, a[1]).and_then(|set| raw(libc::SYS_signalfd4, [a[0], set, a[2], 0, 0, 0])),
        289 => p(m, a[1]).and_then(|set| raw(libc::SYS_signalfd4, [a[0], set, a[2], a[3], 0, 0])),
        290 => same(m, libc::SYS_eventfd2, 0),
        291 => same(m, libc::SYS_epoll_create1, 0),

        // pause, which arm64 does not have: a wait for nothing, until a signal.
        34 => raw(libc::SYS_ppoll, [0; 6]),
        // rt_sigsuspend: with this set blocked (but not the two r64m needs), until a
        // signal; the kernel puts the set back.
        130 => m.read_u64(a[0]).map_err(|_| EFAULT).and_then(|set| {
            s.waited_with = Some(set);
            let host = set & !(1 << 6 | 1 << 10 | 1 << 8 | 1 << 18);
            raw(libc::SYS_rt_sigsuspend, [&host as *const u64 as u64, 8, 0, 0, 0, 0])
        }),

        // ---- timers, and the few things a process sets about itself
        36 => same(m, libc::SYS_getitimer, 0b10),
        37 => alarm(a[0]),
        38 => same(m, libc::SYS_setitimer, 0b110),
        // prctl: the thread's name (a pointer), and the settings that are numbers.
        157 if matches!(a[0], 15 | 16) => same(m, libc::SYS_prctl, 0b10),
        157 if matches!(a[0], 1 | 3 | 4 | 38 | 39) => same(m, libc::SYS_prctl, 0),
        324 => same(m, libc::SYS_membarrier, 0),

        // ---- time, and what the machine is
        35 => sleep(c, m, s, 35, libc::CLOCK_MONOTONIC, false, a[0], a[1]),
        63 => buf(m, a[0], 390).and_then(|to| {
            raw(libc::SYS_uname, [to, 0, 0, 0, 0, 0])?;
            // The machine is the guest's, whatever the host is: the fifth of six
            // names of 65 bytes.
            m.write_bytes(a[0] + 4 * 65, b"x86_64\0").map_err(|_| EFAULT)?;
            Ok(0)
        }),
        96 => same(m, libc::SYS_gettimeofday, 0b11),
        // (A JVM that is refused this goes to the old fixed page of calls for it,
        // which no process of r64m's has: R047.)
        309 => same(m, libc::SYS_getcpu, 0b11),
        // RLIMIT_DATA and RLIMIT_AS are r64m's to keep for the guest (R159).
        97 | 160 if matches!(a[0], 2 | 9) => guest_limit(m, s, a[0], if n == 160 { a[1] } else { 0 }, if n == 97 { a[1] } else { 0 }),
        302 if matches!(a[1], 2 | 9) && (a[0] == 0 || a[0] == unsafe { libc::getpid() } as u64) => guest_limit(m, s, a[1], a[2], a[3]),
        97 => p(m, a[1]).and_then(|to| raw(libc::SYS_prlimit64, [0, a[0], 0, to, 0, 0])),
        98 => same(m, libc::SYS_getrusage, 0b10),
        99 => same(m, libc::SYS_sysinfo, 1),
        100 => same(m, libc::SYS_times, 1),
        160 => p(m, a[1]).and_then(|new| raw(libc::SYS_prlimit64, [0, a[0], new, 0, 0, 0])),
        201 => {
            let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut now) };
            if a[0] != 0 && m.write_u64(a[0], now.tv_sec as u64).is_err() { Err(EFAULT) } else { Ok(now.tv_sec as u64) }
        }
        204 => same(m, libc::SYS_sched_getaffinity, 0b100),
        // The rest of scheduling and priority (R134): the kernel's own, a guest's
        // thread being one of the host's. What they are given is laid out the same
        // on both.
        203 => same(m, libc::SYS_sched_setaffinity, 0b100),
        142 => same(m, libc::SYS_sched_setparam, 0b10),
        143 => same(m, libc::SYS_sched_getparam, 0b10),
        144 => same(m, libc::SYS_sched_setscheduler, 0b100),
        145 => same(m, libc::SYS_sched_getscheduler, 0),
        146 => same(m, libc::SYS_sched_get_priority_max, 0),
        147 => same(m, libc::SYS_sched_get_priority_min, 0),
        148 => same(m, libc::SYS_sched_rr_get_interval, 0b10),
        140 => same(m, libc::SYS_getpriority, 0),
        141 => same(m, libc::SYS_setpriority, 0),
        314 => same(m, libc::SYS_sched_setattr, 0b10),
        315 => same(m, libc::SYS_sched_getattr, 0b10),
        // Memory kept in (R134). A range is the host's own pages, and the kernel
        // keeps them or says it may not; what the guest has not mapped is not
        // there to keep, whatever the host has under it.
        149 | 150 | 325 => {
            let page = super::PAGE;
            let (start, end) = (a[0] & !(page - 1), a[0].saturating_add(a[1]).saturating_add(page - 1) & !(page - 1));
            if n == 325 && a[2] & !1 != 0 {
                Err(EINVAL)
            } else if end == start {
                Ok(0)
            } else if m.check(start, end - start, crate::mem::Access::Read).is_err() {
                Err(libc::ENOMEM as u64)
            } else {
                let at = m.base() as u64 + start;
                match n {
                    149 => raw(libc::SYS_mlock, [at, end - start, 0, 0, 0, 0]),
                    150 => raw(libc::SYS_munlock, [at, end - start, 0, 0, 0, 0]),
                    _ => raw(libc::SYS_mlock2, [at, end - start, a[2], 0, 0, 0]),
                }
            }
        }
        // All of it, now and to come: the flags are looked at as the kernel looks
        // at them, and nothing more is done. To ask the host would be to keep in
        // all of r64m with the guest, its blocks and its reservation, and to count
        // that against what the guest may keep.
        151 => match a[0] {
            1 | 2 | 3 | 5 | 6 | 7 => Ok(0),
            _ => Err(EINVAL),
        },
        152 => Ok(0),
        27 => mincore(m, a[0], a[1], a[2]),
        // Where memory is to come from (the policy of NUMA): the kernel's, with
        // the addresses handed over.
        238 => same(m, libc::SYS_set_mempolicy, 0b10),
        239 if a[4] & 2 != 0 => buf(m, a[3], 1).and_then(|at| p(m, a[0]).and_then(|mode| p(m, a[1]).and_then(|nodes| raw(libc::SYS_get_mempolicy, [mode, nodes, a[2], at, a[4], 0])))),
        239 => same(m, libc::SYS_get_mempolicy, 0b11),
        237 => buf(m, a[0], a[1]).and_then(|at| p(m, a[3]).and_then(|nodes| raw(libc::SYS_mbind, [at, a[1], a[2], nodes, a[4], a[5]]))),
        // Protection keys: the processor r64m says it is has none. Without a key
        // it is `mprotect`, which is where the guest's memory is kept; a key is
        // none that was given; and none is to be had.
        329 if a[3] as i32 != -1 => Err(EINVAL),
        330 => Err(libc::ENOSPC as u64),
        331 => Err(EINVAL),
        24 => same(m, libc::SYS_sched_yield, 0),
        228 => same(m, libc::SYS_clock_gettime, 0b10),
        229 => same(m, libc::SYS_clock_getres, 0b10),
        230 => sleep(c, m, s, 230, a[0] as i32, a[1] & libc::TIMER_ABSTIME as u64 != 0, a[2], a[3]),
        302 => same(m, libc::SYS_prlimit64, 0b1100),
        318 => buf(m, a[0], a[1]).and_then(|to| raw(libc::SYS_getrandom, [to, a[1], a[2], 0, 0, 0])),
        // madvise: advice, which need not be taken, but for "this is not needed"
        // (4), which is a promise that the pages read as nothing afterwards:
        // allocators count on it. The pages are the host's (ADR 0008).
        28 if a[2] == 4 => buf(m, a[0], a[1]).and_then(|at| raw(libc::SYS_madvise, [at, a[1], 4, 0, 0, 0])),
        // What fork does with the pages (R152): the host's, as the pages are; a page
        // not to be given to a child is noted, that the child's list says so.
        28 if matches!(a[2], 10 | 11 | 18 | 19) => buf(m, a[0], a[1]).and_then(|at| raw(libc::SYS_madvise, [at, a[1], a[2], 0, 0, 0])).inspect(|_| {
            if a[2] == 10 {
                crate::mem::note_dont_fork();
            }
        }),
        28 => Ok(0),
        // System V shared memory: made and asked about here (the structure is the
        // same on both); attached and detached where the guest's memory is kept.
        277 => raw(libc::SYS_sync_file_range, a),
        29 => raw(libc::SYS_shmget, a),
        // shmctl: removing a segment, locking and unlocking it (IPC_RMID, SHM_LOCK,
        // SHM_UNLOCK) have nothing to say or be told: the third is not looked at.
        31 if matches!(a[1], 0 | 11 | 12) => raw(libc::SYS_shmctl, [a[0], a[1], 0, 0, 0, 0]),
        31 => p(m, a[2]).and_then(|about| raw(libc::SYS_shmctl, [a[0], a[1], about, 0, 0, 0])),
        // System V's semaphores (R132). A set is the kernel's, as a segment is: what
        // a process took with SEM_UNDO is given back by the kernel when the process
        // ends, a guest's process being one of the host's. The operations are three
        // words of 16 bits each on both.
        64 => raw(libc::SYS_semget, a),
        65 => buf(m, a[1], a[2].saturating_mul(6)).and_then(|ops| raw(libc::SYS_semop, [a[0], ops, a[2], 0, 0, 0])),
        220 => buf(m, a[1], a[2].saturating_mul(6)).and_then(|ops| buf(m, a[3], if a[3] == 0 { 0 } else { 16 }).and_then(|limit| raw(libc::SYS_semtimedop, [a[0], ops, a[2], limit, 0, 0]))),
        66 => semctl(m, a),
        // And its message queues: a message is a word for its type and then its
        // bytes, and what the kernel says of a queue is laid out the same on both.
        68 => raw(libc::SYS_msgget, a),
        69 => buf(m, a[1], a[2].saturating_add(8)).and_then(|message| raw(libc::SYS_msgsnd, [a[0], message, a[2], a[3], 0, 0])),
        70 => buf(m, a[1], a[2].saturating_add(8)).and_then(|message| raw(libc::SYS_msgrcv, [a[0], message, a[2], a[3], a[4], 0])),
        71 => p(m, a[2]).and_then(|about| raw(libc::SYS_msgctl, [a[0], a[1], about, 0, 0, 0])),
        // msync: the pages are the host's, and where they are a file's the host
        // knows which.
        26 => buf(m, a[0], a[1]).and_then(|at| raw(libc::SYS_msync, [at, a[1], a[2], 0, 0, 0])),

        // futex: the word waited on is the guest's memory, which is the host's (ADR
        // 0008), so the kernel's own futex on `base + g` is the guest's. The fourth
        // argument is a time to wait for the calls that wait (WAIT, LOCK_PI,
        // WAIT_BITSET, WAIT_REQUEUE_PI, LOCK_PI2) and a number for the others. The
        // fifth is a second word only for the calls that move or wake waiters of two
        // (REQUEUE, CMP_REQUEUE, WAKE_OP, WAIT_REQUEUE_PI, CMP_REQUEUE_PI); for the
        // others it is whatever the register held, and is not looked at (R056: taken
        // for an address always, a WAKE was refused when the register held a number
        // that is no address of the guest's; the C library does not look at what
        // WAKE answers, and whoever waited was left asleep: the JVM hung so at its
        // end, one run in twenty of eight at once).
        202 => (|| {
            let op = a[1] & 0x7f;
            let fourth = if matches!(op, 0 | 6 | 9 | 11 | 13) { p(m, a[3])? } else { a[3] };
            let fifth = if matches!(op, 3 | 4 | 5 | 11 | 12) { p(m, a[4])? } else { 0 };
            raw(libc::SYS_futex, [p(m, a[0])?, a[1], a[2], fourth, fifth, a[5]])
        })(),

        // prctl: what is asked of the process or the thread by a number alone goes to
        // the host's kernel as it is, r64m being that process and thread; a thread's
        // name is read and written through the guest's memory. Anything else (a
        // filter of calls, a change of what memory means) is refused as a kernel
        // without it would: nothing of r64m's own is handed to the guest to change.
        157 => match a[0] {
            // PR_SET_PDEATHSIG, PR_GET_DUMPABLE, PR_SET_DUMPABLE, PR_GET_KEEPCAPS,
            // PR_SET_KEEPCAPS, PR_GET_TIMERSLACK, PR_SET_TIMERSLACK,
            // PR_SET_NO_NEW_PRIVS, PR_GET_NO_NEW_PRIVS, PR_SET_CHILD_SUBREAPER.
            1 | 3 | 4 | 7 | 8 | 29 | 30 | 36 | 38 | 39 => raw(libc::SYS_prctl, [a[0], a[1], a[2], a[3], a[4], 0]),
            // PR_GET_PDEATHSIG and PR_GET_CHILD_SUBREAPER answer through a pointer to
            // a number; PR_SET_NAME and PR_GET_NAME take sixteen bytes.
            2 | 37 => buf(m, a[1], 4).and_then(|to| raw(libc::SYS_prctl, [a[0], to, 0, 0, 0, 0])),
            15 | 16 => buf(m, a[1], 16).and_then(|name| raw(libc::SYS_prctl, [a[0], name, 0, 0, 0, 0])),
            // PR_GET_TIMING, PR_SET_TIMING, PR_CAPBSET_READ, PR_CAPBSET_DROP,
            // PR_SET_THP_DISABLE, PR_GET_THP_DISABLE: numbers (R153).
            13 | 14 | 23 | 24 | 41 | 42 => raw(libc::SYS_prctl, [a[0], a[1], a[2], a[3], a[4], 0]),
            // PR_SET_PTRACER: who may trace this process where the host's Yama asks
            // (R187: `gdb -p` on the CI, whose Ubuntu has it, attached to nothing).
            // The guest's numbers of processes are the host's.
            0x5961_6d61 => raw(libc::SYS_prctl, [a[0], a[1], a[2], a[3], a[4], 0]),
            // PR_GET_TID_ADDRESS: the guest's, which r64m keeps (R153).
            40 => m.write_u64(a[1], s.clear_tid).map(|()| 0).map_err(|_| EFAULT),
            // PR_GET_TSC, PR_SET_TSC: x86's, and r64m's to keep (R153). (That RDTSC
            // then faults is not written.)
            25 => m.write_u32(a[1], s.proc().tsc).map(|()| 0).map_err(|_| EFAULT),
            26 if matches!(a[1], 1 | 2) => {
                s.proc().tsc = a[1] as u32;
                Ok(0)
            }
            26 => Err(EINVAL),
            // PR_SET_VMA: a name for anonymous memory, kept by r64m (the host's
            // kernel may have none) and said by `/proc/self/maps` (R153). As the
            // kernel takes it: on a page, mapped, a name of fewer than 80 bytes that
            // may be printed and has none of \ ` $ [ ].
            0x5356_4d41 if a[1] != 0 || a[2] % super::PAGE != 0 => Err(EINVAL),
            0x5356_4d41 => (|| {
                let name = if a[4] == 0 {
                    None
                } else {
                    let name = string(m, a[4], 80).map_err(|e| if e == EFAULT { EFAULT } else { EINVAL })?;
                    if name.len() >= 80 || name.iter().any(|&b| !(0x20..0x7f).contains(&b) || b"\\`$[]".contains(&b)) {
                        return Err(EINVAL);
                    }
                    Some(String::from_utf8_lossy(&name).into_owned())
                };
                let end = a[2].checked_add(a[3].next_multiple_of(super::PAGE)).ok_or(EINVAL)?;
                m.sync();
                if (a[2]..end).step_by(super::PAGE as usize).any(|page| !m.mapped_in(page, page + 1)) {
                    return Err(super::ENOMEM);
                }
                let p = &mut s.proc();
                super::name_memory(p, a[2], end, name);
                Ok(0)
            })(),
            // PR_GET_AUXV: the guest's vector (R153).
            0x4155_5856 if a[3] != 0 || a[4] != 0 => Err(EINVAL),
            0x4155_5856 => {
                let auxv = s.proc().auxv.clone();
                let n = auxv.len().min(a[2] as usize);
                m.write_bytes(a[1], &auxv[..n]).map(|()| auxv.len() as u64).map_err(|_| EFAULT)
            }
            // PR_GET_SECCOMP, PR_SET_SECCOMP: the guest's filters are r64m's (R139).
            21 => Ok(super::seccomp_mode(s)),
            22 => match a[1] {
                1 => super::seccomp_call(m, s, 0, 0, 0),
                2 => super::seccomp_call(m, s, 1, 0, a[2]),
                _ => Err(EINVAL),
            },
            _ => Err(EINVAL),
        },

        // ---- who the process is
        39 => same(m, libc::SYS_getpid, 0),
        102 => same(m, libc::SYS_getuid, 0),
        104 => same(m, libc::SYS_getgid, 0),
        105 => same(m, libc::SYS_setuid, 0),
        106 => same(m, libc::SYS_setgid, 0),
        107 => same(m, libc::SYS_geteuid, 0),
        108 => same(m, libc::SYS_getegid, 0),
        109 => same(m, libc::SYS_setpgid, 0),
        110 => same(m, libc::SYS_getppid, 0),
        111 => raw(libc::SYS_getpgid, [0; 6]),
        112 => same(m, libc::SYS_setsid, 0),
        115 => same(m, libc::SYS_getgroups, 0b10),
        116 => same(m, libc::SYS_setgroups, 0b10),
        117 => same(m, libc::SYS_setresuid, 0),
        118 => same(m, libc::SYS_getresuid, 0b111),
        119 => same(m, libc::SYS_setresgid, 0),
        120 => same(m, libc::SYS_getresgid, 0b111),
        121 => same(m, libc::SYS_getpgid, 0),
        124 => same(m, libc::SYS_getsid, 0),
        186 => same(m, libc::SYS_gettid, 0),

        // ---- processes
        56 => fork(c, m, s, a[0], a[1], a[2], a[3], a[4]),
        // As the kernel has them: with SIGCHLD, which makes them a tracer's fork and
        // vfork events, not clone's (R187: musl's fork is 57).
        57 => fork(c, m, s, libc::SIGCHLD as u64, 0, 0, 0, 0),
        58 => fork(c, m, s, CLONE_VM | CLONE_VFORK | libc::SIGCHLD as u64, 0, 0, 0, 0),
        59 => execve(m, s, a[0], a[1], a[2]),
        322 => execveat(m, s, a[0], a[1], a[2], a[3], a[4]),
        // Who the process is and what it may do (R136): the kernel's own, the
        // guest's process being one of the host's.
        113 => same(m, libc::SYS_setreuid, 0),
        114 => same(m, libc::SYS_setregid, 0),
        122 => same(m, libc::SYS_setfsuid, 0),
        123 => same(m, libc::SYS_setfsgid, 0),
        125 => same(m, libc::SYS_capget, 0b11),
        126 => same(m, libc::SYS_capset, 0b11),
        135 => same(m, libc::SYS_personality, 0),
        161 => same(m, libc::SYS_chroot, 0b1),
        272 => same(m, libc::SYS_unshare, 0),
        308 => same(m, libc::SYS_setns, 0),
        165 => same(m, libc::SYS_mount, 0b10111),
        166 => same(m, libc::SYS_umount2, 0b1),
        // A signal with what it carries, which is laid out the same on both.
        129 => same(m, libc::SYS_rt_sigqueueinfo, 0b100),
        297 => same(m, libc::SYS_rt_tgsigqueueinfo, 0b1000),
        434 => same(m, libc::SYS_pidfd_open, 0),
        424 => same(m, libc::SYS_pidfd_send_signal, 0b100),
        // The memory of a process, read and written by another: of this process's
        // own, both lists are the guest's. Another process's addresses are of its
        // own memory, which lies elsewhere in its host's than this one's does:
        // not known from here, and refused as one that may not be looked into.
        310 | 311 => {
            if a[0] != unsafe { libc::getpid() } as u64 {
                return Some(if std::path::Path::new(&format!("/proc/{}", a[0] as i32)).exists() { Err(libc::EPERM as u64) } else { Err(libc::ESRCH as u64) });
            }
            let list = |at: u64, count: u64| -> Result<Vec<libc::iovec>, u64> {
                if count > 1024 {
                    return Err(EINVAL);
                }
                let mut pieces = Vec::with_capacity(count as usize);
                for i in 0..count {
                    let base = m.read_u64(at + 16 * i).map_err(|_| EFAULT)?;
                    let len = m.read_u64(at + 16 * i + 8).map_err(|_| EFAULT)?;
                    pieces.push(libc::iovec { iov_base: buf(m, base, len)? as *mut libc::c_void, iov_len: len as usize });
                }
                Ok(pieces)
            };
            match (list(a[1], a[2]), list(a[3], a[4])) {
                (Ok(local), Ok(remote)) => raw(if n == 310 { libc::SYS_process_vm_readv } else { libc::SYS_process_vm_writev }, [a[0], local.as_ptr() as u64, a[2], remote.as_ptr() as u64, a[4], a[5]]),
                (Err(e), _) | (_, Err(e)) => Err(e),
            }
        }
        // restart_syscall is the kernel's own, for a call a signal broke off: a
        // sleep's (R189). Asked for with none broken off, it says so.
        219 => match RESTART.take() {
            Some(r) => slept_on(c, m, s, r, None),
            None => Err(libc::EINTR as u64),
        },
        61 => wait4(m, a[0], a[1], a[2], a[3]),
        // A signal the process sends itself that will end it (`abort` does): its
        // threads' robust lists are walked first, since nothing of r64m runs after
        // (R133).
        62 | 200 | 234 => {
            let me = unsafe { libc::getpid() } as u64;
            let (to_me, signal) = match n {
                62 => (a[0] == me || a[0] == 0, a[1]),
                200 => (std::path::Path::new(&format!("/proc/self/task/{}", a[0] as i32)).exists(), a[1]),
                _ => (a[0] == me, a[2]),
            };
            if to_me && ends_the_process(s, signal) {
                process_ends(m, s);
            }
            raw(match n { 62 => libc::SYS_kill, 200 => libc::SYS_tkill, _ => libc::SYS_tgkill }, a)
        }
        // set_robust_list: the head is three words (R133).
        273 if a[1] != 24 => Err(EINVAL),
        273 => {
            s.proc().robust.insert(unsafe { libc::gettid() }, a[0]);
            Ok(0)
        }
        274 => get_robust_list(m, s, a[0], a[1], a[2]),
        // rt_sigpending: what the kernel holds back, and what r64m has noted and not
        // yet delivered because the guest blocks it.
        127 => same(m, libc::SYS_rt_sigpending, 1).and_then(|done| {
            let noted = super::signal::noted() & s.blocked;
            let held = m.read_u64(a[0]).map_err(|_| EFAULT)?;
            m.write_u64(a[0], held | noted).map_err(|_| EFAULT)?;
            Ok(done)
        }),
        // rt_sigtimedwait (`sigwait`, `sigwaitinfo`, `sigtimedwait`): one of the set
        // is taken without a handler being entered. The set is blocked by whoever
        // asks rightly, so the host's kernel holds such a signal back and the same
        // call there takes it; one that r64m's own handler noted in the moment
        // before it was blocked is taken first. What the kernel says of a signal is
        // laid out the same on both.
        128 => (|| {
            let set = m.read_u64(a[0]).map_err(|_| EFAULT)?;
            let (signal, about) = match super::signal::take_noted(set) {
                Some(taken) => taken,
                None => {
                    let mut about = [0u8; 128];
                    let signal = raw(libc::SYS_rt_sigtimedwait, [&set as *const u64 as u64, about.as_mut_ptr() as u64, p(m, a[2])?, 8, 0, 0])?;
                    (signal, about)
                }
            };
            if a[1] != 0 {
                m.write_bytes(a[1], &about).map_err(|_| EFAULT)?;
            }
            // A real-time signal taken: the next of it let in on the host (R154).
            super::block_on_host(s.blocked);
            Ok(signal)
        })(),
        247 => waitid(m, a[0], a[1], a[2], a[3], a[4]),
        _ => return None,
    })
}

/// Whether SIGPIPE was ignored when the process was started. Rust's runtime sets it
/// to be ignored before `main`, for its own programs' sake; the guest is to have
/// what its parent gave it (R065: a program writing to a pipe nobody reads any more
/// was told EPIPE and went on, where it is ended by the signal: `yes | head -1`
/// said "Broken pipe" and `yes` ended with 1, not 141). So it is noted before the
/// runtime starts, by a function the C library calls first.
static PIPE_WAS_IGNORED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[used]
#[unsafe(link_section = ".init_array")]
static NOTES_THE_PIPE: extern "C" fn() = {
    extern "C" fn note() {
        unsafe {
            let mut was: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut was) == 0 {
                PIPE_WAS_IGNORED.store(was.sa_sigaction == libc::SIG_IGN, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
    note
};

/// Which of the descriptors 0, 1 and 2 the process was started without. Rust's
/// runtime opens /dev/null in their place before `main`, for its own programs'
/// sake; the guest is to find them closed, as its parent left them (R175: Python's
/// tests start it so, and it then makes no `sys.stdin` and ends as it is told). So
/// they are noted before the runtime starts, as SIGPIPE is above.
static CLOSED_AT_START: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

#[used]
#[unsafe(link_section = ".init_array")]
static NOTES_THE_CLOSED: extern "C" fn() = {
    extern "C" fn note() {
        let mut closed = 0;
        for fd in 0..3 {
            if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
                closed |= 1 << fd;
            }
        }
        CLOSED_AT_START.store(closed, std::sync::atomic::Ordering::Relaxed);
    }
    note
};

/// The descriptors the runtime opened in place of closed ones, closed again: right
/// before the guest's first instruction, when r64m has opened what it keeps.
pub fn close_what_was_closed() {
    let closed = CLOSED_AT_START.load(std::sync::atomic::Ordering::Relaxed);
    for fd in 0..3 {
        if closed & 1 << fd != 0 {
            unsafe { libc::close(fd) };
        }
    }
}

/// What the process was given that a program started by `execve` keeps and r64m
/// must know of: the signals that are ignored, and those that are blocked.
pub fn inherited(s: &mut Sys) {
    unsafe {
        if !PIPE_WAS_IGNORED.load(std::sync::atomic::Ordering::Relaxed) {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut set);
        for signal in 1..=64 {
            if libc::sigismember(&set, signal) == 1 {
                s.blocked |= 1 << (signal - 1);
            }
            let mut was: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut was) == 0 && was.sa_sigaction == libc::SIG_IGN {
                s.proc().actions[signal as usize][0] = 1;
            }
        }
    }
}
