//! The system calls of a program (ADR 0017).
//!
//! Memory is r64m's own (ADR 0008): `brk`, `mmap`, `munmap` and `mprotect` are
//! answered from the guest's reservation and written into its list of regions. So are
//! the few calls that are about the CPU (`arch_prctl`) or the process as r64m keeps it.
//! On a Linux host everything else that is known is handed to the host's kernel: the
//! guest's descriptors are r64m's, a pointer is `base + g`, and an error comes back as
//! the kernel gave it (the numbers are the same on x86-64 and arm64). On any other
//! host r64m keeps what a program without a kernel needs: `write` to the standard
//! output and error, and the exits.
//!
//! A call that is not known is answered ENOSYS and named once on the standard error.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::close_what_was_closed;
#[cfg(target_os = "linux")]
pub mod signal;
pub mod seccomp;
#[cfg(target_os = "linux")]
pub mod trace;

use crate::cpu::{Cpu, RAX, RDI, RDX, RSI};
use crate::elf::INTERP_AT;
#[cfg(target_os = "linux")]
use crate::mem::Access;
use crate::mem::{MapError, Mem, PAGE};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
#[cfg(not(target_os = "linux"))]
use std::io::Write;

#[cfg(not(target_os = "linux"))]
const EBADF: u64 = 9;
const ENOMEM: u64 = 12;
#[cfg(target_os = "linux")]
const EINTR: u64 = 4;
const EFAULT: u64 = 14;
const EINVAL: u64 = 22;
#[cfg(target_os = "linux")]
const ENOTTY: u64 = 25;
const ENOSYS: u64 = 38;

const R10: usize = 10;
const R8: usize = 8;
const R9: usize = 9;

/// Where what the program writes goes.
#[derive(PartialEq, Eq)]
pub enum Output {
    /// To r64m's own standard output and error.
    Host,
    /// Nowhere, as under the oracle that takes the traces: a trace has the output to
    /// itself.
    Nowhere,
}

/// What r64m keeps of the process for its system calls, the same for every thread
/// of it: held by one thread at a time, and never across a call that waits. A
/// child that shares the memory has a copy of its own (R161).
#[derive(Clone)]
pub struct Proc {
    /// Where the program's own memory after its segments ends (`brk`), and where it
    /// began.
    brk: u64,
    brk_start: u64,
    /// Under here a mapping without an address of its own is put, in the highest
    /// free room: they go downwards from under the interpreter, as Linux's do, and
    /// room that was unmapped is used again (R095).
    mmap_top: u64,
    /// What the program asked to be done at each signal (`rt_sigaction`): the
    /// handler, the flags, the restorer and the mask, as it gave them. Kept and given
    /// back; no handler is called until signals are delivered (ADR 0019, point 2).
    actions: [[u64; 4]; 65],
    /// The calls that were named as not known.
    named: BTreeSet<u64>,
    /// The System V segments attached (`shmat`): where, and how long each is.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    segments: std::collections::BTreeMap<u64, u64>,
    /// The filters a thread gave to every thread at once (SECCOMP_FILTER_FLAG_TSYNC,
    /// R139): each thread takes them at its next call.
    seccomp_given: Option<seccomp::Seccomp>,
    /// Each thread's robust list (`set_robust_list`, R133): by the thread's number,
    /// where the list's head is in the guest's memory. The kernel walks a thread's
    /// list when the thread ends; the list is of the guest's addresses, which the
    /// host's kernel cannot follow, so r64m walks it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    robust: std::collections::BTreeMap<i32, u64>,
    /// The kernel's rings of asynchronous I/O (`io_setup`, R138), moved into the
    /// guest's memory: where each is, which is its context's number to the guest,
    /// and how long.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    rings: std::collections::BTreeMap<u64, u64>,
    /// The auxiliary vector the program was started with, as the kernel keeps it
    /// for `/proc/self/auxv`: the stack's own words may be written over.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    auxv: Vec<u8>,
    /// The names PR_SET_VMA gave anonymous memory (R153): from each start, the end
    /// and the name. r64m's own, as the host's kernel may have none.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    names: std::collections::BTreeMap<u64, (u64, String)>,
    /// The descriptors of /proc/self/mem the guest has open (R155), and of a
    /// tracee's /proc/PID/mem (R186: the process's number, else 0): their places
    /// are the guest's addresses, the base added.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    mem_fds: std::collections::BTreeMap<i32, i32>,
    /// RLIMIT_DATA's and RLIMIT_AS's soft and hard limits (R159): r64m's to keep
    /// for the guest, as on the host they would hold r64m's own memory.
    pub(crate) limits: [(u64, u64); 2],
    /// PR_SET_TSC's mode (R153): 1, RDTSC allowed; 2, said to fault.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    tsc: u32,
}

/// How a thread or the process ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// `exit`: this thread, with this code (the process's, if it is the last).
    Thread(i32),
    /// `exit_group`: every thread.
    Group(i32),
}

/// What r64m keeps for one thread's system calls, and its hold on the process's.
pub struct Sys {
    pub out: Output,
    proc: Arc<Mutex<Proc>>,
    /// Where a zero is to be written, and whoever waits there woken, when the thread
    /// ends (`set_tid_address`, `clone`).
    pub clear_tid: u64,
    /// The signals the thread has blocked, as it sees them. The host's own mask is
    /// this without the two a fault in generated code arrives by.
    blocked: u64,
    /// The stack the thread gave for handlers that ask for another (`sigaltstack`):
    /// where it begins and how large it is; no size if there is none.
    alt_stack: (u64, u64),
    /// The set of blocked signals the call just answered waited with, if it had one
    /// of its own for its duration: what arrived is then delivered by it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    waited_with: Option<u64>,
    /// For `execve`, which is r64m started again: where r64m itself is, and the
    /// options it was given. And the program's own path, which is what a program
    /// that asks who it is must be told.
    pub exe: String,
    pub options: Vec<String>,
    pub program: String,
    /// Where the program's arguments lie in its memory, from the first to past
    /// the last's end: what /proc/self/cmdline says, read from there (R155).
    pub args_at: (u64, u64),
    /// What a new thread of the guest's is to run: r64m's own loop, given by `main`,
    /// with the thread's registers, its handle on the memory and its `Sys`.
    pub thread: Option<fn(Cpu, Mem, Sys)>,
    /// The thread's filters of calls (R139), and the number of the filters given to
    /// every thread at once that it has taken.
    pub seccomp: seccomp::Seccomp,
    seccomp_seen: u64,
    /// The guest's pages whose mapping or protection a call has just changed: blocks
    /// made from them are to be forgotten before the program goes on (ADR 0016).
    pub changed: Option<(u64, u64)>,
    /// The thread is the only one of a process of the host's that shares the
    /// memory with r64m (a child of CLONE_VM, R161): it ends that process itself,
    /// past what r64m does when it leaves, whose buffers and caches are the
    /// parent's too.
    pub alone: bool,
}

impl Sys {
    /// For a program whose segments end at `brk`.
    pub fn new(out: Output, brk: u64) -> Sys {
        // A gap under the interpreter, as much as a stack: nothing of the two meets.
        let mmap_top = INTERP_AT - (256 << 20);
        let proc = Proc { brk, brk_start: brk, mmap_top, actions: [[0; 4]; 65], named: BTreeSet::new(), segments: Default::default(), robust: Default::default(), rings: Default::default(), seccomp_given: None, auxv: Vec::new(), names: Default::default(), mem_fds: Default::default(), limits: [host_limit(libc::RLIMIT_DATA as i32), host_limit(libc::RLIMIT_AS as i32)], tsc: 1 };
        #[allow(unused_mut)]
        let mut s = Sys {
            out,
            proc: Arc::new(Mutex::new(proc)),
            clear_tid: 0,
            blocked: 0,
            alt_stack: (0, 0),
            waited_with: None,
            exe: String::new(),
            options: Vec::new(),
            program: String::new(),
            args_at: (0, 0),
            thread: None,
            alone: false,
            seccomp: Default::default(),
            seccomp_seen: 0,
            changed: None,
        };
        #[cfg(target_os = "linux")]
        linux::inherited(&mut s);
        s
    }

    /// The same process's, for a new thread: what is the thread's own begins as its
    /// maker's is.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn for_thread(&self) -> Sys {
        Sys {
            out: if self.out == Output::Host { Output::Host } else { Output::Nowhere },
            proc: self.proc.clone(),
            clear_tid: 0,
            blocked: self.blocked,
            alt_stack: (0, 0),
            waited_with: None,
            exe: self.exe.clone(),
            options: self.options.clone(),
            program: self.program.clone(),
            args_at: self.args_at,
            thread: self.thread,
            alone: false,
            seccomp: self.seccomp.clone(),
            seccomp_seen: self.seccomp_seen,
            changed: None,
        }
    }

    /// For the one thread of a child of CLONE_VM (R161): as a thread's, but with a
    /// copy of what r64m keeps of the process, which is the child's own.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn for_child(&self) -> Sys {
        let mut its = self.for_thread();
        let copy = self.proc().clone();
        its.proc = Arc::new(Mutex::new(copy));
        its.alone = true;
        its
    }

    /// RLIMIT_DATA's and RLIMIT_AS's limits as the program that started this one
    /// had them (R159), carried by `--limits=`.
    pub fn set_limits(&self, text: &str) -> bool {
        let n: Vec<u64> = text.split(',').filter_map(|v| v.parse().ok()).collect();
        if n.len() != 4 {
            return false;
        }
        self.proc().limits = [(n[0], n[1]), (n[2], n[3])];
        true
    }

    /// The same, said for `--limits=`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn limits_text(&self) -> String {
        let [(a, b), (c, d)] = self.proc().limits;
        format!("{a},{b},{c},{d}")
    }

    /// The auxiliary vector the program was started with (see [`Proc::auxv`]).
    pub fn set_auxv(&self, bytes: Vec<u8>) {
        self.proc().auxv = bytes;
    }

    /// The process's part, held until what comes back is dropped.
    fn proc(&self) -> std::sync::MutexGuard<'_, Proc> {
        self.proc.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn change(&mut self, start: u64, end: u64) {
        self.changed = Some(match self.changed {
            Some((a, b)) => (a.min(start), b.max(end)),
            None => (start, end),
        });
    }
}

/// How many threads the guest has started.
static THREADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Has the guest ever started a thread?
pub fn threads_started() -> bool {
    THREADS.load(std::sync::atomic::Ordering::Relaxed) != 0
}

/// The guest's first thread ends (`exit`) while others go on: the word it asked to
/// have cleared is cleared and whoever waits on it woken, as the kernel does for a
/// thread of its own, and then the host's thread ends, by the kernel's call: the
/// process's code, when its last thread has ended, is this one's. (What the thread
/// held of r64m's stays: once in a process.)
pub fn end_thread(m: &mut Mem, s: &Sys, code: i32) -> ! {
    #[cfg(target_os = "linux")]
    linux::end_thread(m, s, code);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (m, s);
        std::process::exit(code)
    }
}

/// A thread of the guest's other than its first ends: the same clearing and waking,
/// and then the caller returns from the thread's function, so that what the thread
/// held is given back: its blocks and their code, its handle on the memory, the
/// host's stack (R051: a server whose pool of threads comes and goes kept all of
/// it, 1.4 MB for every thread that had ended, until no piece of code was left).
pub fn thread_ends(m: &mut Mem, s: &Sys, code: i32) {
    #[cfg(target_os = "linux")]
    {
        // But a traced thread ends at once, what it held kept, the word cleared
        // and its waiter woken by the host's kernel as the thread ends, the
        // kernel's way (R187: under load, by the JIT, the thread that joined it
        // ended its process before this one was gone, and gdb took the first
        // thread, gone, for one that had ended alone).
        if trace::traced() {
            linux::thread_ends_at_once(m, s, code);
        }
        linux::thread_ends(m, s);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (m, s, code);
}

/// The process of a child of CLONE_VM ends (R161): by the host's `exit_group`, and
/// nothing of r64m's leaving, whose buffers and caches are the parent's too.
pub fn end_alone(code: i32) -> ! {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::syscall(libc::SYS_exit_group, code);
    }
    std::process::exit(code)
}

/// This thread's signals are noted in `c` from now (see `signal::attend`).
pub fn attend(c: &mut Cpu) {
    #[cfg(target_os = "linux")]
    signal::attend(c);
    #[cfg(not(target_os = "linux"))]
    let _ = c;
}

/// Is the thread to stop after each instruction, for its tracer (R140)?
pub fn stepping() -> bool {
    #[cfg(target_os = "linux")]
    return trace::stepping() || trace::watching();
    #[cfg(not(target_os = "linux"))]
    false
}

/// A new thread's first stop, if it is traced from its start (R186).
pub fn begun(c: &mut Cpu, m: &mut Mem, s: &mut Sys) {
    #[cfg(target_os = "linux")]
    trace::begun(c, m, s);
    #[cfg(not(target_os = "linux"))]
    let _ = (c, m, s);
}

/// The stop after a single step (R140), and what the debug registers watch,
/// after an instruction or a call (R186).
pub fn stepped(c: &mut Cpu, m: &mut Mem, s: &mut Sys, call: bool) {
    #[cfg(target_os = "linux")]
    {
        let hit = trace::watching() && trace::after_instruction(c, m, s, call);
        if trace::stepping() && !hit {
            trace::step_stop(c, m, s);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (c, m, s, call);
}

/// The stop after a traced `execve` (R140), with what the r64m before it said of
/// its tracer (R186).
pub fn exec_stop(c: &mut Cpu, m: &mut Mem, s: &mut Sys, carried: &str) {
    #[cfg(target_os = "linux")]
    trace::exec_stop(c, m, s, carried);
    #[cfg(not(target_os = "linux"))]
    let _ = (c, m, s, carried);
}

/// How many times a thread has given its filters to every thread (`TSYNC`).
static SECCOMP_GIVEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What the guest's filters say of a call (R139): `None` if it is to be made;
/// else what `call` is to answer, the call not made.
fn filtered(c: &mut Cpu, m: &mut Mem, s: &mut Sys, number: u64, args: [u64; 6]) -> Option<Option<Exit>> {
    use seccomp::*;
    let given = SECCOMP_GIVEN.load(std::sync::atomic::Ordering::Acquire);
    if given != s.seccomp_seen {
        let filters = s.proc().seccomp_given.clone();
        if let Some(filters) = filters {
            s.seccomp = filters;
        }
        s.seccomp_seen = given;
    }
    if s.seccomp.strict {
        // read, write, exit, rt_sigreturn: anything else ends the process.
        if matches!(number, 0 | 1 | 15 | 60) {
            return None;
        }
        process_ends(m, s);
        killed_by(libc::SIGKILL);
    }
    if s.seccomp.filters.is_empty() {
        return None;
    }
    let answer = s.seccomp.answer(&data(number, c.rip, args));
    let datum = answer & 0xffff;
    match answer & 0xffff_0000 {
        RET_ALLOW | RET_LOG => None,
        RET_ERRNO => {
            c.reg[RAX] = (datum.min(4095) as u64).wrapping_neg();
            Some(None)
        }
        // Nobody is told: neither a tracer nor a listener of the filter's (not
        // written: R139). The kernel's answer then.
        RET_TRACE | RET_USER_NOTIF => {
            c.reg[RAX] = ENOSYS.wrapping_neg();
            Some(None)
        }
        // SIGSYS, which says which call and from where; the registers as they were
        // (the A register holds the call's number again).
        RET_TRAP => {
            #[cfg(target_os = "linux")]
            if !signal::seccomp_trap(c, m, s, number, datum) {
                process_ends(m, s);
                killed_by(libc::SIGSYS);
            }
            Some(None)
        }
        // The thread, unless it is the last; then, and for an action there is not,
        // the process, by SIGSYS.
        RET_KILL_THREAD if live_threads() > 1 => Some(Some(Exit::Thread(0))),
        _ => {
            process_ends(m, s);
            killed_by(libc::SIGSYS);
        }
    }
}

/// How many threads the process has, as the kernel counts them.
fn live_threads() -> usize {
    std::fs::read_dir("/proc/self/task").map_or(1, |d| d.count())
}

/// The process ends as `signal` ends one.
fn killed_by(signal: i32) -> ! {
    #[cfg(target_os = "linux")]
    signal::die_of(signal);
    #[cfg(not(target_os = "linux"))]
    std::process::exit(128 + signal)
}

/// `seccomp` (R139), and `prctl`'s two of it.
pub(crate) fn seccomp_call(m: &mut Mem, s: &mut Sys, op: u64, flags: u64, args: u64) -> Result<u64, u64> {
    use seccomp::*;
    // The mode the host's kernel has the process in: a container's filter puts it
    // in the mode of filters before the guest has any.
    let host_mode = host_seccomp_mode;
    match op {
        // The strict mode: only where no filter is, the host's included.
        0 => {
            if flags != 0 || args != 0 || host_mode() != 0 || s.seccomp.on() {
                return Err(EINVAL);
            }
            s.seccomp.strict = true;
            Ok(0)
        }
        1 => {
            const TSYNC: u64 = 1;
            const NEW_LISTENER: u64 = 8;
            const TSYNC_ESRCH: u64 = 16;
            if flags & !0x3f != 0 || flags & (TSYNC | NEW_LISTENER) == TSYNC | NEW_LISTENER && flags & TSYNC_ESRCH == 0 {
                return Err(EINVAL);
            }
            let len = m.read_u16(args).map_err(|_| EFAULT)? as usize;
            let at = m.read_u64(args + 8).map_err(|_| EFAULT)?;
            if len == 0 || len > 4096 {
                return Err(EINVAL);
            }
            // As the kernel asks: no new privileges, or the right to administer the
            // system.
            if !no_new_privileges() && !may_administer() {
                return Err(libc::EACCES as u64);
            }
            let mut bytes = vec![0u8; 8 * len];
            m.read_bytes(at, &mut bytes).map_err(|_| EFAULT)?;
            let filter: Vec<Insn> = bytes
                .chunks(8)
                .map(|b| Insn { code: u16::from_le_bytes([b[0], b[1]]), jt: b[2], jf: b[3], k: u32::from_le_bytes([b[4], b[5], b[6], b[7]]) })
                .collect();
            if !check(&filter) || s.seccomp.strict {
                return Err(EINVAL);
            }
            // A descriptor for a listener of USER_NOTIF: not written (R139).
            if flags & NEW_LISTENER != 0 {
                return Err(ENOSYS);
            }
            s.seccomp.add(filter)?;
            if flags & TSYNC != 0 {
                let mut p = s.proc();
                p.seccomp_given = Some(s.seccomp.clone());
                drop(p);
                s.seccomp_seen = SECCOMP_GIVEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
            }
            Ok(0)
        }
        2 => {
            if flags != 0 {
                return Err(EINVAL);
            }
            let action = m.read_u32(args).map_err(|_| EFAULT)?;
            if known(action) { Ok(0) } else { Err(libc::EOPNOTSUPP as u64) }
        }
        // The sizes of what a listener reads and writes, and of what a filter reads.
        3 => {
            if flags != 0 {
                return Err(EINVAL);
            }
            let sizes: Vec<u8> = [80u16, 24, 64].iter().flat_map(|n| n.to_le_bytes()).collect();
            m.write_bytes(args, &sizes).map_err(|_| EFAULT)?;
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

/// `prctl(PR_GET_SECCOMP)`: the guest's filters, or the host's mode.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn seccomp_mode(s: &Sys) -> u64 {
    if !s.seccomp.filters.is_empty() {
        return 2;
    }
    host_seccomp_mode()
}

/// The mode of seccomp the host's kernel has r64m's process in.
fn host_seccomp_mode() -> u64 {
    #[cfg(target_os = "linux")]
    return unsafe { libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) }.max(0) as u64;
    #[cfg(not(target_os = "linux"))]
    0
}

/// Has the process been told it gains no privileges (`PR_SET_NO_NEW_PRIVS`)?
fn no_new_privileges() -> bool {
    #[cfg(target_os = "linux")]
    return unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) } == 1;
    #[cfg(not(target_os = "linux"))]
    false
}

/// Has the thread the capability CAP_SYS_ADMIN, in effect?
#[cfg(not(target_os = "linux"))]
fn may_administer() -> bool {
    true
}

#[cfg(target_os = "linux")]
fn may_administer() -> bool {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    let header = Header { version: 0x2008_0522, pid: 0 };
    let mut data = [0u32; 6];
    unsafe { libc::syscall(libc::SYS_capget, &header as *const Header, data.as_mut_ptr()) == 0 && data[0] >> 21 & 1 != 0 }
}

/// The process is about to end, by its own doing (`exit_group`, a fault nothing
/// handles, a signal it sends itself that ends it): what the kernel would do for
/// each of its threads as it ends is done here first (R133: the robust lists).
/// A process ended from outside ends without this: it runs nothing more.
pub fn process_ends(m: &mut Mem, s: &Sys) {
    #[cfg(target_os = "linux")]
    linux::process_ends(m, s);
    #[cfg(not(target_os = "linux"))]
    let _ = (m, s);
}

/// Enters the guest's handlers for the signals that wait. A frame that cannot be
/// written ends the process as a fault on its stack does.
pub fn deliver(c: &mut Cpu, m: &mut Mem, s: &mut Sys) {
    #[cfg(target_os = "linux")]
    if !signal::deliver(c, m, s) {
        process_ends(m, s);
        signal::die_of(libc::SIGSEGV);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (m, s);
        c.kick = 0;
    }
}

/// A fault of the guest's own: true if its handler for it was entered.
pub fn fault(c: &mut Cpu, m: &mut Mem, s: &mut Sys, stop: &crate::cpu::Stop) -> bool {
    if vsyscall(c, m, s, stop) {
        return true;
    }
    #[cfg(target_os = "linux")]
    return signal::fault(c, m, s, stop) == Some(true);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (c, m, s, stop);
        false
    }
}

/// The vsyscall page (R167): x86-64 Linux keeps three entries at
/// 0xffffffffff600000, gettimeofday, time and getcpu, 1 KiB apart, for programs
/// older than the vDSO. The page is not the guest's to read (the kernel maps it to
/// be executed only); a call to one of the three is taken where it faults, as the
/// kernel takes it (`emulate_vsyscall`): the call is made, and the guest returns to
/// the address on its stack. True if it was one.
fn vsyscall(c: &mut Cpu, m: &mut Mem, s: &mut Sys, stop: &crate::cpu::Stop) -> bool {
    const PAGE_AT: u64 = 0xffff_ffff_ff60_0000;
    let crate::cpu::Stop::Fault(f) = stop else { return false };
    if f.access != crate::mem::Access::Fetch || f.addr != c.rip {
        return false;
    }
    let number = match c.rip.wrapping_sub(PAGE_AT) {
        0 => 96,
        0x400 => 201,
        0x800 => 309,
        _ => return false,
    };
    let rsp = c.reg[crate::cpu::RSP];
    let Ok(back) = m.read_u64(rsp) else { return false };
    // A signal that waits is delivered at the address the guest returns to, not
    // before the call: none of the three waits.
    let kick = std::mem::replace(&mut c.kick, 0);
    c.reg[RAX] = number;
    c.rip = back;
    c.reg[crate::cpu::RSP] = rsp + 8;
    let ended = call(c, m, s);
    c.kick |= kick;
    debug_assert!(ended.is_none());
    true
}

/// The process ends for a fault of the guest's that nothing handles: as the signal
/// ends one where there are signals, and with r64m's own code where there are not.
/// What r64m itself lacks (an instruction not written) is r64m's code everywhere.
pub fn die_of(stop: &crate::cpu::Stop) -> ! {
    #[cfg(target_os = "linux")]
    if !matches!(stop, crate::cpu::Stop::NotWritten(_)) {
        signal::die_of(signal::signal_of(stop));
    }
    let _ = stop;
    std::process::exit(2)
}

/// What the kernel's own error for a refused mapping would be.
fn map_errno(e: MapError) -> u64 {
    match e {
        MapError::Range => EINVAL,
        _ => ENOMEM,
    }
}

/// Whether r64m says nothing of its own on the program's standard error (`--quiet`;
/// and so whenever it is started by the kernel, where its words would be taken for
/// the program's): a call that is not known is then answered and not named.
pub static QUIET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether each system call is said on standard error (`--calls`): a tool for finding
/// what a program that stops or waits was doing.
pub static SAY_CALLS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn thread_number() -> i64 {
    #[cfg(target_os = "linux")]
    return unsafe { libc::syscall(libc::SYS_gettid) } as i64;
    #[cfg(not(target_os = "linux"))]
    0
}

/// Answers the call the registers describe. `Some` is the end of the thread or of
/// the process.
pub fn call(c: &mut Cpu, m: &mut Mem, s: &mut Sys) -> Option<Exit> {
    // A signal that arrived since the last look is delivered before the call is
    // made, not after it: the call may wait, and the signal was to cut that short.
    // The guest comes back to its SYSCALL instruction when the handler is done.
    // (Between this look and the kernel taking the call a signal can still slip in
    // and wait out the call: a few instructions wide, and not closed yet.)
    if c.kick != 0 {
        c.rip = c.rip.wrapping_sub(2);
        return None;
    }
    #[cfg(target_os = "linux")]
    trace::gone_on();
    // A tracer's stop at the call's entry (R140), before the filters as the kernel's
    // is: the tracer may change the call and its arguments, or make it none (-1).
    #[allow(unused_mut)]
    let mut number = c.reg[RAX];
    #[cfg(target_os = "linux")]
    let at_calls = trace::at_calls();
    #[cfg(target_os = "linux")]
    if at_calls {
        let args = [c.reg[RDI], c.reg[RSI], c.reg[RDX], c.reg[R10], c.reg[R8], c.reg[R9]];
        number = trace::entry_stop(c, m, s, number, args);
        if number == u64::MAX {
            if trace::at_calls() {
                trace::exit_stop(c, m, s, number);
            }
            return None;
        }
    }
    let (a, b, d) = (c.reg[RDI], c.reg[RSI], c.reg[RDX]);
    let (e, f, g) = (c.reg[R10], c.reg[R8], c.reg[R9]);
    // The guest's filters of calls first, as the kernel's come before the call.
    if s.seccomp.on() || SECCOMP_GIVEN.load(std::sync::atomic::Ordering::Acquire) != s.seccomp_seen {
        if let Some(done) = filtered(c, m, s, number, [a, b, d, e, f, g]) {
            return done;
        }
    }
    // `--calls`: each call as it is made and, on a line of its own, what it answered
    // (a call that waits is seen waiting).
    let said = SAY_CALLS.load(std::sync::atomic::Ordering::Relaxed);
    if said {
        eprintln!("r64m: call {} {number}({a:#x}, {b:#x}, {d:#x}, {e:#x}, {f:#x}, {g:#x}) at {:#x}", thread_number(), c.rip);
    }
    let result: Result<u64, u64> = match number {
        // Of /proc/self/mem (R155): the guest's addresses.
        #[cfg(target_os = "linux")]
        0 | 1 | 8 | 17 | 18 if !s.proc().mem_fds.is_empty() && s.proc().mem_fds.contains_key(&(a as i32)) => linux::proc_mem(m, s, number, a, b, d, e),
        #[cfg(target_os = "linux")]
        3 if s.proc().mem_fds.remove(&(a as i32)).is_some() => linux::call(c, m, s, 3, [a, 0, 0, 0, 0, 0]).unwrap_or(Ok(0)),
        1 => write(m, s, a, b, d),
        9 => mmap(m, s, a, b, d, e, f, g),
        10 => mprotect(m, s, a, b, d),
        // pkey_mprotect with no key (R134).
        329 if e as i32 == -1 => mprotect(m, s, a, b, d),
        11 => munmap(m, s, a, b),
        12 => Ok(brk(m, s, a)),
        13 => sigaction(m, s, a, b, d, e),
        14 => {
            let done = sigprocmask(m, s, a, b, d, e);
            #[cfg(target_os = "linux")]
            signal::look_again(c, s);
            done
        }
        // rt_sigreturn: the registers are the frame's, the A register among them.
        #[cfg(target_os = "linux")]
        15 => match signal::sigreturn(c, m, s) {
            Ok(()) => return None,
            Err(e) => Err(e),
        },
        131 => sigaltstack(m, s, a, b, c.reg[crate::cpu::RSP]),
        20 => writev(m, s, a, b, d),
        25 => mremap(m, s, a, b, d, e, f),
        #[cfg(target_os = "linux")]
        30 => shmat(m, s, a, b, d),
        #[cfg(target_os = "linux")]
        67 => shmdt(m, s, a),
        317 => seccomp_call(m, s, a, b, d),
        #[cfg(target_os = "linux")]
        101 => trace::request(m, s, c, a, b, d, e),
        #[cfg(target_os = "linux")]
        206 => io_setup(m, s, a, b),
        #[cfg(target_os = "linux")]
        207 => io_destroy(m, s, a),
        60 | 231 => {
            // The tracer's stop before the thread ends, if it asked (R186).
            #[cfg(target_os = "linux")]
            trace::ending(c, m, s, number, (a & 0xff) << 8);
            let code = (a & 0xff) as i32;
            return Some(if number == 60 { Exit::Thread(code) } else { Exit::Group(code) });
        }
        158 => arch_prctl(c, m, a, b),
        218 => {
            s.clear_tid = a;
            Ok(unsafe { libc::getpid() } as u64)
        }
        _ => match handed_on(c, m, s, number, [a, b, d, e, f, g]) {
            Some(result) => result,
            None => {
                if s.proc().named.insert(number) && !QUIET.load(std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("r64m: system call {number} is not known: answered ENOSYS");
                }
                Err(ENOSYS)
            }
        },
    };
    // A call that waits and was not made, a signal having been noted for the thread
    // since the look above (R066): the guest comes back to its SYSCALL instruction
    // after the signal's handler, as if the signal had come first.
    #[cfg(target_os = "linux")]
    if result == Err(linux::NOT_MADE) {
        c.rip = c.rip.wrapping_sub(2);
        return None;
    }
    // A sleep cut short, started again as the kernel does (R189): the A register
    // is set already, and a stop before it is shows it.
    #[cfg(target_os = "linux")]
    if result == Err(linux::AGAIN) {
        c.rip = c.rip.wrapping_sub(2);
        return None;
    }
    // A call that a signal cut short is started again after the signal's handler,
    // if the handler asked for that and the call is one that can be: the guest comes
    // back to the SYSCALL instruction with the call's number in the A register.
    #[cfg(target_os = "linux")]
    // The calls that wait for a signal's handler (the kernel's ERESTARTNOHAND: poll,
    // select, pause, pselect6, ppoll) are started again only if no handler is to be
    // entered: when the signal was a tracer's, which stopped the thread (R187: a
    // program in pause() that gdb took and let go ended).
    #[cfg(target_os = "linux")]
    if result == Err(EINTR)
        && match number {
            35 | 128 | 130 | 219 | 230 | 232 | 281 => false,
            7 | 23 | 34 | 270 | 271 => signal::restarts_unhandled(s),
            _ => signal::restarts(s),
        }
    {
        c.rip = c.rip.wrapping_sub(2);
        trace::cut_short(number);
        return None;
    }
    c.reg[RAX] = match result {
        Ok(v) => v,
        Err(errno) => errno.wrapping_neg(),
    };
    if said {
        eprintln!("r64m: call {} {number} = {:#x}", thread_number(), c.reg[RAX] as i64);
    }
    // And at its exit, if the tracer went on from its entry to stop there.
    #[cfg(target_os = "linux")]
    if at_calls && trace::at_calls() {
        trace::exit_stop(c, m, s, number);
    }
    #[cfg(target_os = "linux")]
    if let Some(during) = s.waited_with.take() {
        if !signal::deliver_after_wait(c, m, s, during) {
            process_ends(m, s);
            signal::die_of(libc::SIGSEGV);
        }
    }
    None
}

// ---- memory -----------------------------------------------------------------------------------

/// A limit of the host's, soft and hard: where r64m's own start from (R159).
fn host_limit(resource: i32) -> (u64, u64) {
    let mut l = libc::rlimit { rlim_cur: u64::MAX as _, rlim_max: u64::MAX as _ };
    unsafe { libc::getrlimit(resource as _, &mut l) };
    (l.rlim_cur as u64, l.rlim_max as u64)
}

/// What the guest has mapped, and of it its data (writable, but the first
/// thread's stack: as the kernel counts against RLIMIT_DATA, but that a writable
/// shared mapping is counted too, r64m's list not saying which are shared), less
/// what of each lies in `[from, to)` (which is to be mapped over).
pub(crate) fn guest_vm(m: &mut Mem, from: u64, to: u64) -> (u64, u64) {
    m.sync();
    let stack_top = m.size() - PAGE;
    let stack = (stack_top - crate::elf::STACK_SIZE, stack_top);
    let (mut all, mut data) = (0, 0);
    for r in m.regions() {
        let len = (r.end - r.start) - (r.end.min(to).saturating_sub(r.start.max(from)));
        all += len;
        if r.prot & crate::mem::W != 0 && !(r.start >= stack.0 && r.end <= stack.1) {
            data += len;
        }
    }
    (all, data)
}

/// Whether `size` bytes more at `[at, at + size)`, writable or not, are within
/// RLIMIT_AS and RLIMIT_DATA (R159).
fn within_limits(m: &mut Mem, p: &Proc, at: u64, size: u64, data: bool) -> bool {
    let [(data_limit, _), (as_limit, _)] = p.limits;
    if data_limit == u64::MAX && as_limit == u64::MAX {
        return true;
    }
    let (all, data_now) = guest_vm(m, at, at.saturating_add(size));
    all.saturating_add(size) <= as_limit && (!data || data_now.saturating_add(size) <= data_limit)
}

/// Sets the end of the program's own memory, if it can be set there, and says where
/// it is now.
fn brk(m: &mut Mem, s: &mut Sys, to: u64) -> u64 {
    let proc = s.proc.clone();
    let mut p = proc.lock().unwrap_or_else(|e| e.into_inner());
    if to < p.brk_start {
        return p.brk;
    }
    let (old, new) = (p.brk.next_multiple_of(PAGE), to.next_multiple_of(PAGE));
    let done = if new > old {
        // Not into what is mapped: the break stays, as Linux leaves it (R095).
        m.sync();
        if m.mapped_in(old, new) {
            return p.brk;
        }
        // Nor past RLIMIT_AS or RLIMIT_DATA (R159).
        if !within_limits(m, &p, old, new - old, true) {
            return p.brk;
        }
        m.map(old, new - old, crate::mem::R | crate::mem::W)
    } else if new < old {
        s.change(new, old);
        m.unmap(new, old - new)
    } else {
        Ok(())
    };
    if done.is_ok() {
        p.brk = to;
    }
    p.brk
}

/// How far above the heap's end mappings without an address keep, that the heap may
/// grow; and where the room above the interpreter begins, which is used when there
/// is none below (a reservation of terabytes: R095, MariaDB's).
const HEAP_ROOM: u64 = 1 << 30;
const HIGH: u64 = 1 << 39;
const EEXIST: u64 = 17;

/// Where a mapping of `size` bytes with no address asked is put: the highest free
/// room under the first place and above the heap, or else the lowest above the
/// interpreter and under the stack. Never where something is (R095: they went one
/// under the other and never back, and after 146 GB in all the next was put over
/// the program). The process's lock is to be held from here until it is mapped, so
/// that no other thread is given the same room.
fn place(m: &mut Mem, p: &Proc, size: u64) -> Result<u64, u64> {
    m.sync();
    let floor = p.brk.next_multiple_of(PAGE) + HEAP_ROOM;
    let under_stack = m.size().saturating_sub(crate::elf::STACK_SIZE + (256 << 20));
    m.free_under(floor, p.mmap_top, size).or_else(|| m.free_above(HIGH, under_stack, size)).ok_or(ENOMEM)
}

/// The guest's mappings as the kernel's `/proc/self/maps` would say them of an
/// x86-64 process (R097): each of the guest's regions with its own protection, at the
/// guest's addresses. `host` is r64m's own list from the kernel, in which the guest's
/// memory lies from `base` for `size` bytes: a file mapped there gives its offset,
/// device, number and path; nothing else of r64m's is said. `heap` is the program's
/// break as it began and as it is, `stack` the last byte of the first thread's stack.
/// (PHP finds its stack's limits here, and the JVM and glibc theirs: told r64m's own
/// list, PHP took its stack for full before it ran a line.)
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn maps_text(regions: &[crate::mem::Region], host: &str, base: u64, size: u64, heap: (u64, u64), stack: u64, names: &std::collections::BTreeMap<u64, (u64, String)>) -> String {
    // The host's lines that lie in the guest's memory, at the guest's addresses.
    let mut lines: Vec<(u64, u64, bool, u64, &str, &str, &str)> = Vec::new();
    for line in host.lines() {
        let mut fields = line.splitn(6, ' ');
        let (Some(range), Some(perms), Some(offset), Some(device), Some(number)) = (fields.next(), fields.next(), fields.next(), fields.next(), fields.next()) else { continue };
        let name = fields.next().unwrap_or("").trim_start();
        let Some((from, to)) = range.split_once('-') else { continue };
        let (Ok(from), Ok(to), Ok(offset)) = (u64::from_str_radix(from, 16), u64::from_str_radix(to, 16), u64::from_str_radix(offset, 16)) else { continue };
        if to <= base || from >= base + size {
            continue;
        }
        // A piece of the host's line may lie outside: its offset moves with its start.
        let start = from.max(base);
        lines.push((start - base, to.min(base + size) - base, perms.ends_with('s'), offset + (start - from), device, number, name));
    }
    // Each region cut where the host's lines change, and pieces that are one mapping
    // to the guest (the same file running on, or no file) put together again.
    let mut pieces: Vec<(u64, u64, u8, bool, u64, &str, &str, &str)> = Vec::new();
    for r in regions {
        let mut at = r.start;
        for &(from, to, shared, offset, device, number, name) in lines.iter().filter(|l| l.0 < r.end && l.1 > r.start) {
            let (a, b) = (from.max(at), to.min(r.end));
            if a > at {
                pieces.push((at, a, r.prot, false, 0, "00:00", "0", ""));
            }
            let file = name.starts_with('/');
            // A name given by PR_SET_VMA (R153) is the guest's too.
            let named = if name.starts_with("[anon:") || name.starts_with("[anon_shmem:") { name } else { "" };
            let piece = if file { (a, b, r.prot, shared, offset + (a - from), device, number, name) } else { (a, b, r.prot, shared, 0, "00:00", "0", named) };
            match pieces.last_mut() {
                Some(last) if last.1 == a && (last.2, last.3, last.5, last.6, last.7) == (piece.2, piece.3, piece.5, piece.6, piece.7) && (!file || last.4 + (last.1 - last.0) == piece.4) => last.1 = b,
                _ => pieces.push(piece),
            }
            at = b;
        }
        if at < r.end {
            pieces.push((at, r.end, r.prot, false, 0, "00:00", "0", ""));
        }
    }
    // Memory without a file cut where a name given by PR_SET_VMA begins or ends,
    // and the name said (R153).
    let mut named: Vec<(u64, u64, u8, bool, u64, &str, &str, &str, Option<String>)> = Vec::new();
    for (from, to, prot, shared, offset, device, number, name) in pieces {
        if !name.is_empty() || names.is_empty() {
            named.push((from, to, prot, shared, offset, device, number, name, None));
            continue;
        }
        let mut at = from;
        while at < to {
            // (The names do not overlap: the one begun at or before here, if it
            // has not ended.)
            let given = names.range(..=at).next_back().filter(|(_, (end, _))| *end > at);
            let (until, label) = match given {
                Some((_, (end, label))) => ((*end).min(to), Some(format!("[{}:{label}]", if shared { "anon_shmem" } else { "anon" }))),
                None => (names.range(at + 1..to).next().map_or(to, |(&start, _)| start), None),
            };
            named.push((at, until, prot, shared, offset, device, number, name, label));
            at = until;
        }
    }
    let mut text = String::new();
    for (from, to, prot, shared, offset, device, number, name, label) in named {
        let name = if let Some(label) = &label {
            label.as_str()
        } else if !name.is_empty() {
            name
        } else if from < heap.1.next_multiple_of(PAGE) && to > heap.0 && heap.1 > heap.0 {
            "[heap]"
        } else if from <= stack && stack < to {
            "[stack]"
        } else if from == crate::vdso::VDSO_AT && prot == crate::mem::R | crate::mem::X {
            // The vDSO's page (R168), as the kernel names its own.
            "[vdso]"
        } else {
            ""
        };
        let said = format!(
            "{from:08x}-{to:08x} {}{}{}{} {offset:08x} {device} {number}",
            if prot & crate::mem::R != 0 { 'r' } else { '-' },
            if prot & crate::mem::W != 0 { 'w' } else { '-' },
            if prot & crate::mem::X != 0 { 'x' } else { '-' },
            if shared { 's' } else { 'p' },
        );
        // The kernel's own form: the name begins at the 74th column.
        text += &if name.is_empty() { format!("{said} \n") } else { format!("{said:<72} {name}\n") };
    }
    text
}

const MAP_SHARED: u64 = 1;
/// Shared, private, or shared and every flag known (MAP_SHARED_VALIDATE).
const MAP_TYPE: u64 = 0x0f;
const MAP_FIXED: u64 = 0x10;
const MAP_ANONYMOUS: u64 = 0x20;
const MAP_32BIT: u64 = 0x40;
const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;
const EPERM: u64 = 1;
/// The lowest place a mapping may be put: the kernel's `vm.mmap_min_addr` as the
/// real machine has it (hal's, which is Debian's and Ubuntu's: 64 KB), whatever the
/// host's is (R142).
const LOWEST: u64 = 0x1_0000;
/// The end of what an x86-64 program may have (the kernel's TASK_SIZE): the last
/// page under 2^47 is no program's.
const HIGHEST: u64 = (1 << 47) - PAGE;

/// The guest's protection bits are r64m's own: read 1, write 2, run 4.
fn prot_of(prot: u64) -> Result<u8, u64> {
    if prot & !7 != 0 { Err(EINVAL) } else { Ok(prot as u8) }
}

#[allow(clippy::too_many_arguments)]
/// A file mapped privately is copied even where it could be mapped (`--copy-files`:
/// to measure what the mapping saves, and to tell the two apart when one fails).
pub static COPY_FILES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn mmap(m: &mut Mem, s: &mut Sys, addr: u64, len: u64, prot: u64, flags: u64, fd: u64, offset: u64) -> Result<u64, u64> {
    let prot = prot_of(prot)?;
    if len == 0 || offset % PAGE != 0 {
        return Err(EINVAL);
    }
    // Longer than a program may have: ENOMEM, as the kernel says it (R142).
    let size = len.checked_next_multiple_of(PAGE).filter(|&s| s <= HIGHEST).ok_or(ENOMEM)?;
    if !matches!(flags & MAP_TYPE, 1..=3) {
        return Err(EINVAL);
    }
    let file = flags & MAP_ANONYMOUS == 0;
    // Shared: the host's own shared mapping at the place, where that can be (Linux:
    // R048). Elsewhere a shared mapping is the private copy it was before, but
    // for one of a file that is to be written, which a copy cannot be.
    let shared = flags & MAP_SHARED != 0 && cfg!(target_os = "linux");
    if file && flags & MAP_SHARED != 0 && prot & crate::mem::W != 0 && !shared {
        return Err(ENOSYS);
    }
    // Held until the mapping is made, so that no other thread is given the same room.
    let proc = s.proc.clone();
    let held = proc.lock().unwrap_or_else(|e| e.into_inner());
    let at = if flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0 {
        if addr % PAGE != 0 {
            return Err(EINVAL);
        }
        // Past the end of what a program may have, or under the lowest place.
        if addr > HIGHEST - size {
            return Err(ENOMEM);
        }
        if addr < LOWEST {
            return Err(EPERM);
        }
        // "Not over anything": refused where something is, as Linux refuses it.
        if flags & MAP_FIXED_NOREPLACE != 0 {
            m.sync();
            if m.mapped_in(addr, addr.saturating_add(size)) {
                return Err(EEXIST);
            }
        }
        addr
    } else if let Some(asked) = asked_for(m, addr, size) {
        // A place asked for, without MAP_FIXED, is the place given if it is free
        // and may be had (R142: it was never heeded).
        asked
    } else if flags & MAP_32BIT != 0 {
        // Within the second gigabyte, as x86-64's kernel puts it: code that is to
        // be reached by a jump of 32 bits (R142: it was put anywhere).
        m.sync();
        m.free_under(1 << 30, 1 << 31, size).ok_or(ENOMEM)?
    } else {
        place(m, &held, size)?
    };
    // Within RLIMIT_AS, and RLIMIT_DATA if it is private and writable (R159).
    if !within_limits(m, &held, at, size, flags & MAP_SHARED == 0 && prot & crate::mem::W != 0) {
        return Err(ENOMEM);
    }
    if shared {
        m.map_shared(at, size, prot, file.then_some((fd as i32, offset))).map_err(map_errno)?;
        s.change(at, at + size);
    } else if file {
        // The host's own private mapping of the file where that can be (R053): the
        // kernel's one copy of the file's pages, until they are written. Elsewhere
        // the file's bytes are read into memory of the guest's own: the same to a
        // program that maps privately, which is what a loader and a compiler do.
        match if COPY_FILES.load(std::sync::atomic::Ordering::Relaxed) { Err(MapError::Range) } else { m.map_file(at, size, prot, fd as i32, offset) } {
            Ok(()) => s.change(at, at + size),
            Err(MapError::Range) => {
                m.map(at, size, crate::mem::R | crate::mem::W).map_err(map_errno)?;
                s.change(at, at + size);
                read_file_into(m, fd, at, len, offset)?;
                m.protect(at, size, prot).map_err(map_errno)?;
            }
            // The host's own reason: a descriptor that is none, or cannot be mapped.
            Err(MapError::Host(e)) => return Err(e.raw_os_error().map_or(ENOMEM, |n| n as u64)),
            Err(e) => return Err(map_errno(e)),
        }
    } else {
        m.map(at, size, prot).map_err(map_errno)?;
        s.change(at, at + size);
    }
    Ok(at)
}

/// The place asked for by a mapping that is not fixed, if it is to be given: on a
/// page, free, and within what a program may have.
fn asked_for(m: &mut Mem, addr: u64, size: u64) -> Option<u64> {
    let at = addr.checked_next_multiple_of(PAGE)?;
    if addr == 0 || at < LOWEST || at > HIGHEST - size {
        return None;
    }
    m.sync();
    (!m.mapped_in(at, at + size)).then_some(at)
}

#[cfg(target_os = "linux")]
fn read_file_into(m: &mut Mem, fd: u64, at: u64, len: u64, offset: u64) -> Result<(), u64> {
    let mut done = 0;
    while done < len {
        let n = unsafe {
            libc::pread(fd as i32, m.base().add((at + done) as usize) as *mut libc::c_void, (len - done) as usize, (offset + done) as i64)
        };
        match n {
            // The file ends before the mapping does: the rest reads as zero.
            0 => break,
            n if n < 0 => return Err(errno()),
            n => done += n as u64,
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn read_file_into(_m: &mut Mem, _fd: u64, _at: u64, _len: u64, _offset: u64) -> Result<(), u64> {
    Err(ENOSYS)
}

/// The names PR_SET_VMA gave memory from `start` to `end`, taken away (R153); or,
/// with `name`, that name given to it.
fn name_memory(p: &mut Proc, start: u64, end: u64, name: Option<String>) {
    let cut: Vec<(u64, (u64, String))> = p.names.range(..end).filter(|(_, (e, _))| *e > start).map(|(&s, v)| (s, v.clone())).collect();
    for (s, (e, n)) in cut {
        p.names.remove(&s);
        if s < start {
            p.names.insert(s, (start, n.clone()));
        }
        if e > end {
            p.names.insert(end, (e, n));
        }
    }
    if let Some(name) = name {
        p.names.insert(start, (end, name));
    }
}

fn munmap(m: &mut Mem, s: &mut Sys, addr: u64, len: u64) -> Result<u64, u64> {
    if !s.proc().names.is_empty() {
        let p = &mut s.proc();
        name_memory(p, addr, addr.saturating_add(len.next_multiple_of(PAGE)), None);
    }
    m.unmap(addr, len).map_err(map_errno)?;
    s.change(addr, addr + len.next_multiple_of(PAGE));
    Ok(0)
}

fn mprotect(m: &mut Mem, s: &mut Sys, addr: u64, len: u64, prot: u64) -> Result<u64, u64> {
    let prot = prot_of(prot)?;
    if len == 0 {
        return Ok(0);
    }
    m.protect(addr, len, prot).map_err(map_errno)?;
    s.change(addr, addr + len.next_multiple_of(PAGE));
    Ok(0)
}

/// `mremap`: a mapping made smaller where it is; or larger where it is, or moved (if
/// it may be) to a place of r64m's or one asked for, by the host's own `mremap`
/// where the host's page is the guest's (R150), so that it is the same mapping
/// after (a file's, a shared one); elsewhere by copying it to a new place.
fn mremap(m: &mut Mem, s: &mut Sys, old: u64, old_len: u64, new_len: u64, flags: u64, asked: u64) -> Result<u64, u64> {
    const MAYMOVE: u64 = 1;
    const FIXED: u64 = 2;
    const DONTUNMAP: u64 = 4;
    if old % PAGE != 0 || new_len == 0 || flags & !7 != 0 || flags & (FIXED | DONTUNMAP) != 0 && flags & MAYMOVE == 0 {
        return Err(EINVAL);
    }
    // (A length of nothing, which copies a shared mapping, is not written.)
    if old_len == 0 {
        return Err(EINVAL);
    }
    let (Some(was), Some(now)) = (old_len.checked_next_multiple_of(PAGE), new_len.checked_next_multiple_of(PAGE)) else {
        return Err(EINVAL);
    };
    if flags & DONTUNMAP != 0 && was != now {
        return Err(EINVAL);
    }
    // A place asked for: on a page, within what a program may have, and not over
    // what is moved.
    if flags & FIXED != 0 && (asked % PAGE != 0 || now > HIGHEST || asked > HIGHEST - now || asked < old + was && old < asked + now) {
        return Err(EINVAL);
    }
    // Of an address that is not mapped the answer is EFAULT whatever else is asked:
    // musl finds the end of the first thread's stack by asking to grow one page
    // after another, downwards, until that is the answer (R047: Node went on asking
    // for ever).
    let Some(prot) = m.regions().iter().find(|r| r.start <= old && old < r.end).map(|r| r.prot & 7) else {
        return Err(EFAULT);
    };
    if flags & (FIXED | DONTUNMAP) == 0 && now <= was {
        if now < was {
            m.unmap(old + now, was - now).map_err(map_errno)?;
            s.change(old + now, old + was);
        }
        return Ok(old);
    }
    #[cfg(target_os = "linux")]
    if m.host_page() == PAGE {
        return mremap_by_host(m, s, old, was, now, flags, asked, prot);
    }
    if flags & MAYMOVE == 0 {
        return Err(ENOMEM);
    }
    if flags & (FIXED | DONTUNMAP) != 0 {
        return Err(EINVAL);
    }
    let proc = s.proc.clone();
    let held = proc.lock().unwrap_or_else(|e| e.into_inner());
    let to = place(m, &held, now)?;
    m.map(to, now, crate::mem::R | crate::mem::W).map_err(map_errno)?;
    drop(held);
    let mut held = vec![0u8; was as usize];
    m.read_bytes(old, &mut held).map_err(|_| EFAULT)?;
    m.write_bytes(to, &held).map_err(|_| EFAULT)?;
    m.protect(to, now, prot).map_err(map_errno)?;
    m.unmap(old, was).map_err(map_errno)?;
    s.change(old, old + was);
    s.change(to, to + now);
    Ok(to)
}

/// `mremap` by the host's own (R150): the guest's mapping is the host's, at the base
/// and the guest's address. Larger where it is if nothing of the guest's is after
/// it (the host's reservation there let go first, which the host's mapping then
/// grows over); else, if it may move, moved by the host to a place of r64m's or
/// the one asked for, and where it was reserved again (or left, with
/// MREMAP_DONTUNMAP, as the host leaves it). The host's errors are the guest's.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn mremap_by_host(m: &mut Mem, s: &mut Sys, old: u64, was: u64, now: u64, flags: u64, asked: u64, prot: u8) -> Result<u64, u64> {
    const MAYMOVE: u64 = 1;
    const FIXED: u64 = 2;
    const DONTUNMAP: u64 = 4;
    let host_errno = |e: MapError| match e {
        MapError::Host(e) => e.raw_os_error().map_or(ENOMEM, |n| n as u64),
        e => map_errno(e),
    };
    let from = m.base() as usize + old as usize;
    // Reserved again at once, in the same act as what left it empty: between the
    // two, nothing of r64m's may be put there by the host (R150's first run: r64m's
    // own list, made longer right after, was put by the host where the mapping had
    // been, and then reserved over).
    let reserve = |at: usize, len: u64| unsafe {
        libc::mmap(at as *mut libc::c_void, len as usize, libc::PROT_NONE, libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE | libc::MAP_FIXED, -1, 0);
    };
    let proc = s.proc.clone();
    let held = proc.lock().unwrap_or_else(|e| e.into_inner());
    // More than it was: within RLIMIT_AS, and RLIMIT_DATA if writable (R159).
    if now > was && !within_limits(m, &held, old + was, now - was, prot & crate::mem::W != 0) {
        return Err(ENOMEM);
    }
    if flags & (FIXED | DONTUNMAP) == 0 {
        m.sync();
        let room = old + now <= HIGHEST && !m.mapped_in(old + was, old + now);
        if room {
            let grown = m.adopt(old + was, now - was, prot, |after| {
                if unsafe { libc::munmap(after as *mut libc::c_void, (now - was) as usize) } != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let got = unsafe { libc::mremap(from as *mut libc::c_void, was as usize, now as usize, 0) };
                if got == libc::MAP_FAILED {
                    let e = std::io::Error::last_os_error();
                    reserve(after as usize, now - was);
                    return Err(e);
                }
                Ok(())
            });
            match grown.map_err(host_errno) {
                Ok(()) => {
                    drop(held);
                    s.change(old, old + now);
                    return Ok(old);
                }
                // No room in the host's mapping where it is: moved, if it may be.
                Err(ENOMEM) if flags & MAYMOVE != 0 => {}
                Err(e) => return Err(e),
            }
        } else if flags & MAYMOVE == 0 {
            return Err(ENOMEM);
        }
    }
    let to = if flags & FIXED != 0 { asked } else { place(m, &held, now)? };
    let how = libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED | if flags & DONTUNMAP != 0 { 4 } else { 0 };
    m.adopt(to, now, prot, |host| {
        let got = unsafe { libc::mremap(from as *mut libc::c_void, was as usize, now as usize, how, host as *mut libc::c_void) };
        if got == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        if flags & DONTUNMAP == 0 {
            reserve(from, was);
        }
        Ok(())
    })
    .map_err(host_errno)?;
    // Where it was: reserved again, as nothing of the guest's; or, kept, its
    // translations forgotten all the same (its pages are new).
    if flags & DONTUNMAP == 0 {
        m.unmap(old, was).map_err(map_errno)?;
    }
    s.change(old, old + was);
    // The host's protection where it is now, as the guest's (a page of translated
    // code was kept from writes where it was).
    m.protect(to, now, prot).map_err(map_errno)?;
    drop(held);
    s.change(to, to + now);
    Ok(to)
}

/// `shmat`: a System V segment attached at a place in the guest's memory (R048). The
/// host's kernel puts it there (in place of what the reservation had: SHM_REMAP), so
/// it is the same memory in every process that attaches it, and in a child.
#[cfg(target_os = "linux")]
fn shmat(m: &mut Mem, s: &mut Sys, id: u64, addr: u64, flags: u64) -> Result<u64, u64> {
    const READ_ONLY: u64 = 0x1000;
    // How long it is: the sixth word of what IPC_STAT says of it.
    let mut about = [0u64; 16];
    if unsafe { libc::shmctl(id as i32, libc::IPC_STAT, about.as_mut_ptr() as *mut libc::shmid_ds) } != 0 {
        return Err(errno());
    }
    let size = about[6].next_multiple_of(PAGE);
    if size == 0 || addr % PAGE != 0 {
        return Err(EINVAL);
    }
    let proc = s.proc.clone();
    let mut held = proc.lock().unwrap_or_else(|e| e.into_inner());
    let at = if addr != 0 { addr } else { place(m, &held, size)? };
    let prot = if flags & READ_ONLY != 0 { crate::mem::R } else { crate::mem::R | crate::mem::W };
    m.adopt(at, size, prot, |host| {
        let got = unsafe { libc::shmat(id as i32, host as *const libc::c_void, (flags & READ_ONLY) as i32 | libc::SHM_REMAP) };
        if got as isize == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
    })
    .map_err(map_errno)?;
    // (By the lock that is held: asked for again here, the thread waited for itself.)
    held.segments.insert(at, size);
    if flags & READ_ONLY == 0 {
        m.note_written_by_others();
    }
    s.change(at, at + size);
    Ok(at)
}

/// `io_setup` (R138): a context of the kernel's asynchronous I/O. Its number is
/// where the kernel put the context's ring in the process's memory, and a C library
/// reads the ring there: so the ring is moved into the guest's memory (the kernel
/// lets it be moved, and its number is then where it lies), and the guest is told
/// that place.
#[cfg(target_os = "linux")]
fn io_setup(m: &mut Mem, s: &mut Sys, events: u64, into: u64) -> Result<u64, u64> {
    let mut host_ring = m.read_u64(into).map_err(|_| EFAULT)?;
    let r = unsafe { libc::syscall(libc::SYS_io_setup, events as libc::c_long, &mut host_ring as *mut u64) };
    if r != 0 {
        return Err(errno());
    }
    let destroy = || unsafe { libc::syscall(libc::SYS_io_destroy, host_ring) };
    // How long the ring is: the kernel's line for it in the list of mappings.
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
    let Some(size) = maps.lines().find_map(|line| {
        let (start, end) = line.split_whitespace().next()?.split_once('-')?;
        (u64::from_str_radix(start, 16).ok()? == host_ring).then(|| u64::from_str_radix(end, 16).ok().map(|end| end - host_ring))?
    }) else {
        destroy();
        return Err(ENOMEM);
    };
    let proc = s.proc.clone();
    let mut held = proc.lock().unwrap_or_else(|e| e.into_inner());
    let at = match place(m, &held, size) {
        Ok(at) => at,
        Err(e) => {
            destroy();
            return Err(e);
        }
    };
    let moved = m.adopt(at, size, crate::mem::R | crate::mem::W, |host| {
        let got = unsafe { libc::mremap(host_ring as *mut libc::c_void, size as usize, size as usize, libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED, host as *mut libc::c_void) };
        if got == libc::MAP_FAILED { Err(std::io::Error::last_os_error()) } else { Ok(()) }
    });
    if let Err(e) = moved {
        destroy();
        return Err(map_errno(e));
    }
    held.rings.insert(at, size);
    drop(held);
    s.change(at, at + size);
    m.write_u64(into, at).map_err(|_| EFAULT)?;
    Ok(0)
}

/// `io_destroy`: the kernel waits for what is in flight and unmaps the ring, which
/// r64m's list is then told.
#[cfg(target_os = "linux")]
fn io_destroy(m: &mut Mem, s: &mut Sys, context: u64) -> Result<u64, u64> {
    let host = if context < m.size() { m.base() as u64 + context } else { context };
    if unsafe { libc::syscall(libc::SYS_io_destroy, host) } != 0 {
        return Err(errno());
    }
    let size = s.proc().rings.remove(&context);
    if let Some(size) = size {
        m.unmap(context, size).map_err(map_errno)?;
        s.change(context, context + size);
    }
    Ok(0)
}

/// `shmdt`: the place is unmapped, which is how the kernel knows it detached.
#[cfg(target_os = "linux")]
fn shmdt(m: &mut Mem, s: &mut Sys, addr: u64) -> Result<u64, u64> {
    let Some(size) = s.proc().segments.remove(&addr) else {
        return Err(EINVAL);
    };
    m.unmap(addr, size).map_err(map_errno)?;
    s.change(addr, addr + size);
    Ok(0)
}

// ---- the CPU ------------------------------------------------------------------------------------

fn arch_prctl(c: &mut Cpu, m: &mut Mem, what: u64, value: u64) -> Result<u64, u64> {
    match what {
        0x1001 => c.gs_base = value,
        0x1002 => c.fs_base = value,
        0x1003 => m.write_u64(value, c.fs_base).map_err(|_| EFAULT)?,
        0x1004 => m.write_u64(value, c.gs_base).map_err(|_| EFAULT)?,
        // ARCH_GET_CPUID: CPUID does not fault (R153). Making it fault is not
        // written (ARCH_SET_CPUID: ENODEV, as where the CPU cannot).
        0x1011 => return Ok(1),
        0x1012 if value != 0 => {}
        0x1012 => return Err(19),
        // ARCH_GET_XCOMP_SUPP, ARCH_GET_XCOMP_PERM: the parts of the state XSAVE
        // keeps that the CPU r64m is has: x87, SSE, and AVX but for `--cpu=v1`.
        0x1021 | 0x1022 => m.write_u64(value, if crate::cpu::v1() { 3 } else { 7 }).map_err(|_| EFAULT)?,
        _ => return Err(EINVAL),
    }
    Ok(0)
}

// ---- handed to the host's kernel --------------------------------------------------------------

#[cfg(target_os = "linux")]
use linux::errno;

/// The calls handed to the host's kernel, where the host is Linux.
#[cfg(target_os = "linux")]
fn handed_on(c: &mut Cpu, m: &mut Mem, s: &mut Sys, number: u64, a: [u64; 6]) -> Option<Result<u64, u64>> {
    linux::call(c, m, s, number, a)
}

#[cfg(not(target_os = "linux"))]
fn handed_on(_c: &mut Cpu, _m: &mut Mem, _s: &mut Sys, _number: u64, _a: [u64; 6]) -> Option<Result<u64, u64>> {
    None
}

/// The host's address of `[at, at + len)` of the guest's memory, if the guest may do
/// `access` to all of it.
#[cfg(target_os = "linux")]
fn host(m: &Mem, at: u64, len: u64, access: Access) -> Result<*mut libc::c_void, u64> {
    m.check(at, len, access).map_err(|_| EFAULT)?;
    Ok(unsafe { m.base().add(at as usize) } as *mut libc::c_void)
}

#[cfg(target_os = "linux")]
fn write(m: &Mem, s: &Sys, fd: u64, at: u64, len: u64) -> Result<u64, u64> {
    // No more at once than Linux writes at once.
    let len = len.min(0x7fff_f000);
    let from = host(m, at, len, Access::Read)?;
    if s.out == Output::Nowhere && (fd == 1 || fd == 2) {
        return Ok(len);
    }
    match unsafe { libc::write(fd as i32, from, len as usize) } {
        n if n < 0 => Err(errno()),
        n => Ok(n as u64),
    }
}

#[cfg(not(target_os = "linux"))]
fn write(m: &Mem, s: &Sys, fd: u64, at: u64, len: u64) -> Result<u64, u64> {
    if fd != 1 && fd != 2 {
        return Err(EBADF);
    }
    // No more at once than Linux writes at once.
    let len = len.min(0x7fff_f000);
    let mut bytes = vec![0u8; len as usize];
    m.read_bytes(at, &mut bytes).map_err(|_| EFAULT)?;
    if s.out == Output::Host {
        let done = if fd == 1 {
            std::io::stdout().write_all(&bytes)
        } else {
            std::io::stderr().write_all(&bytes)
        };
        done.map_err(|e| e.raw_os_error().unwrap_or(5) as u64)?;
    }
    Ok(len)
}

/// `writev`: each piece in turn, as one `write` each; what was written before a piece
/// that could not be is the answer, as the kernel's is.
fn writev(m: &Mem, s: &Sys, fd: u64, vector: u64, count: u64) -> Result<u64, u64> {
    if count > 1024 {
        return Err(EINVAL);
    }
    let mut total = 0;
    for i in 0..count {
        let at = m.read_u64(vector + 16 * i).map_err(|_| EFAULT)?;
        let len = m.read_u64(vector + 16 * i + 8).map_err(|_| EFAULT)?;
        if len == 0 {
            continue;
        }
        match write(m, s, fd, at, len) {
            Ok(n) => {
                total += n;
                if n < len {
                    break;
                }
            }
            Err(e) if total == 0 => return Err(e),
            Err(_) => break,
        }
    }
    Ok(total)
}


// ---- signals, as far as they go without being delivered ---------------------------------------

/// `rt_sigaction`: what was asked for is kept and what was asked before is given
/// back. The structure is the kernel's for x86-64: handler, flags, restorer, mask.
fn sigaction(m: &mut Mem, s: &mut Sys, signal: u64, new: u64, old: u64, size: u64) -> Result<u64, u64> {
    // Not for no signal, nor for the two that cannot be caught.
    if size != 8 || signal == 0 || signal > 64 || (new != 0 && (signal == 9 || signal == 19)) {
        return Err(EINVAL);
    }
    let was = s.proc().actions[signal as usize];
    if new != 0 {
        let mut asked = [0; 4];
        for (i, word) in asked.iter_mut().enumerate() {
            *word = m.read_u64(new + 8 * i as u64).map_err(|_| EFAULT)?;
        }
        s.proc().actions[signal as usize] = asked;
        #[cfg(target_os = "linux")]
        signal::disposition(signal, asked[0]);
    }
    if old != 0 {
        for (i, word) in was.iter().enumerate() {
            m.write_u64(old + 8 * i as u64, *word).map_err(|_| EFAULT)?;
        }
    }
    Ok(0)
}

/// `sigaltstack`: the stack for handlers that ask for another, kept and given back.
/// The structure: where it begins, its state (2: there is none), its size.
fn sigaltstack(m: &mut Mem, s: &mut Sys, new: u64, old: u64, rsp: u64) -> Result<u64, u64> {
    const SS_ONSTACK: u32 = 1;
    let (was_sp, was_size) = s.alt_stack;
    // On it now (a handler that runs there): it may not be changed, and is said so
    // (R154).
    let on = was_size != 0 && rsp.wrapping_sub(was_sp) < was_size;
    if new != 0 && on {
        return Err(1);
    }
    if new != 0 {
        let sp = m.read_u64(new).map_err(|_| EFAULT)?;
        let state = m.read_u32(new + 8).map_err(|_| EFAULT)?;
        let size = m.read_u64(new + 16).map_err(|_| EFAULT)?;
        s.alt_stack = if state & 2 != 0 { (0, 0) } else { (sp, size) };
    }
    if old != 0 {
        m.write_u64(old, was_sp).map_err(|_| EFAULT)?;
        m.write_u32(old + 8, if was_size == 0 { 2 } else if on { SS_ONSTACK } else { 0 }).map_err(|_| EFAULT)?;
        m.write_u64(old + 16, was_size).map_err(|_| EFAULT)?;
    }
    Ok(0)
}

/// `rt_sigprocmask`: the program's own set of blocked signals, which is also the
/// host's but for the two signals r64m needs for itself.
fn sigprocmask(m: &mut Mem, s: &mut Sys, how: u64, new: u64, old: u64, size: u64) -> Result<u64, u64> {
    if size != 8 {
        return Err(EINVAL);
    }
    let was = s.blocked;
    if new != 0 {
        let set = m.read_u64(new).map_err(|_| EFAULT)?;
        s.blocked = match how {
            0 => was | set,
            1 => was & !set,
            2 => set,
            _ => return Err(EINVAL),
        };
        // SIGKILL and SIGSTOP are never blocked.
        s.blocked &= !(1 << 8 | 1 << 18);
        // A signal that waits and will end the process the moment it is let in:
        // the robust lists are walked now, nothing of r64m running after (R133:
        // musl's `abort` sends its signal with signals blocked and then lets it in).
        #[cfg(target_os = "linux")]
        if was & !s.blocked != 0 {
            linux::about_to_let_in(m, s, was & !s.blocked);
        }
        block_on_host(s.blocked);
    }
    if old != 0 {
        m.write_u64(old, was).map_err(|_| EFAULT)?;
    }
    Ok(0)
}

/// Blocks on the host what the guest has blocked, without SIGBUS (7) and SIGSEGV
/// (11): a fault in generated code must arrive (ADR 0014, point 7). A signal's bit is
/// its number less one, on both.
///
/// And the real-time signals r64m has noted and not yet taken, which its handler
/// kept blocked (R154): the host's kernel keeps the next of each in its queue until
/// the one noted is taken.
#[cfg(target_os = "linux")]
fn block_on_host(blocked: u64) {
    signal::host_mask(libc::SIG_SETMASK, (blocked | signal::noted() & !0u64 << 31) & !(1 << 6 | 1 << 10));
}

#[cfg(not(target_os = "linux"))]
fn block_on_host(_blocked: u64) {}

/// The flags of `open` from x86-64's numbers to arm64's (`to_host`) or back. Four
/// differ: O_DIRECT, O_LARGEFILE, O_DIRECTORY and O_NOFOLLOW are 4000h, 8000h, 10000h
/// and 20000h on x86-64, and 10000h, 20000h, 4000h and 8000h on arm64.
#[cfg(any(target_os = "linux", test))]
fn open_flags(flags: u64, to_host: bool) -> u64 {
    const PAIRS: [(u64, u64); 4] = [(0x4000, 0x1_0000), (0x8000, 0x2_0000), (0x1_0000, 0x4000), (0x2_0000, 0x8000)];
    let mut out = flags & !0x3_c000;
    for (guest, host) in PAIRS {
        let (from, to) = if to_host { (guest, host) } else { (host, guest) };
        if flags & from != 0 {
            out |= to;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mem::{R, W};

    fn guest() -> (Cpu, Mem, Sys) {
        let mut m = Mem::reserve().unwrap();
        m.map(0x10_0000, 4096, R | W).unwrap();
        (Cpu::new(0, 0), m, Sys::new(Output::Nowhere, 0x20_0000))
    }

    /// One call with up to six arguments; what it left in RAX.
    fn ask(c: &mut Cpu, m: &mut Mem, s: &mut Sys, number: u64, args: &[u64]) -> u64 {
        c.reg[RAX] = number;
        for (reg, value) in [RDI, RSI, RDX, R10, R8, R9].into_iter().zip(args) {
            c.reg[reg] = *value;
        }
        assert_eq!(call(c, m, s), None);
        c.reg[RAX]
    }

    #[test]
    fn brk_grows_and_shrinks_the_programs_own_memory() {
        let (mut c, mut m, mut s) = guest();
        assert_eq!(ask(&mut c, &mut m, &mut s, 12, &[0]), 0x20_0000);
        assert_eq!(ask(&mut c, &mut m, &mut s, 12, &[0x20_1234]), 0x20_1234);
        m.write_u64(0x20_1ff8, 7).unwrap();
        assert!(m.write_u64(0x20_2000, 7).is_err());
        // Under where it began: refused, and where it is comes back.
        assert_eq!(ask(&mut c, &mut m, &mut s, 12, &[0x1f_0000]), 0x20_1234);
        // Shrunk to its beginning: the page is gone, and said to have changed.
        s.changed = None;
        assert_eq!(ask(&mut c, &mut m, &mut s, 12, &[0x20_0000]), 0x20_0000);
        assert!(m.read_u64(0x20_1ff8).is_err());
        assert_eq!(s.changed, Some((0x20_0000, 0x20_2000)));
    }

    #[test]
    fn mmap_gives_memory_downwards_and_where_asked() {
        let (mut c, mut m, mut s) = guest();
        // Private and anonymous, to be read and written, twice: one under the other.
        let first = ask(&mut c, &mut m, &mut s, 9, &[0, 5000, 3, 0x22, u64::MAX, 0]);
        let second = ask(&mut c, &mut m, &mut s, 9, &[0, 4096, 3, 0x22, u64::MAX, 0]);
        assert_eq!((first % 4096, first - second), (0, 4096));
        assert!(first < INTERP_AT);
        m.write_u64(first + 8184, 1).unwrap();
        assert_eq!(m.read_u64(second), Ok(0));
        // At an address of the program's choosing, over what is there.
        m.write_u64(0x10_0000, 9).unwrap();
        assert_eq!(ask(&mut c, &mut m, &mut s, 9, &[0x10_0000, 4096, 1, 0x32, u64::MAX, 0]), 0x10_0000);
        assert_eq!(m.read_u64(0x10_0000), Ok(0));
        assert!(m.write_u64(0x10_0000, 1).is_err());
        // mprotect lets it be written; munmap takes it away. Each says what changed.
        s.changed = None;
        assert_eq!(ask(&mut c, &mut m, &mut s, 10, &[0x10_0000, 4096, 3]), 0);
        assert_eq!(s.changed.take(), Some((0x10_0000, 0x10_1000)));
        m.write_u64(0x10_0000, 1).unwrap();
        assert_eq!(ask(&mut c, &mut m, &mut s, 11, &[0x10_0000, 4096]), 0);
        assert!(m.read_u64(0x10_0000).is_err());
        // Refused: no length, an address off a page, a protection that is not one,
        // and protecting what is not mapped.
        assert_eq!(ask(&mut c, &mut m, &mut s, 9, &[0, 0, 3, 0x22, u64::MAX, 0]), EINVAL.wrapping_neg());
        assert_eq!(ask(&mut c, &mut m, &mut s, 9, &[0x10_0800, 4096, 3, 0x32, u64::MAX, 0]), EINVAL.wrapping_neg());
        assert_eq!(ask(&mut c, &mut m, &mut s, 9, &[0, 4096, 8, 0x22, u64::MAX, 0]), EINVAL.wrapping_neg());
        assert_eq!(ask(&mut c, &mut m, &mut s, 10, &[0x10_0000, 4096, 3]), ENOMEM.wrapping_neg());
    }

    #[test]
    fn a_mapping_is_put_in_free_room_and_never_over_what_is_there() {
        let (mut c, mut m, mut s) = guest();
        let map = |c: &mut Cpu, m: &mut Mem, s: &mut Sys, len: u64| ask(c, m, s, 9, &[0, len, 3, 0x22, u64::MAX, 0]);
        // Room that was unmapped is used again: the same place for the same size.
        let (a, b) = (map(&mut c, &mut m, &mut s, 1 << 20), map(&mut c, &mut m, &mut s, 4096));
        assert_eq!(ask(&mut c, &mut m, &mut s, 11, &[a, 1 << 20]), 0);
        assert_eq!(map(&mut c, &mut m, &mut s, 1 << 20), a);
        // What does not fit there goes under what is mapped, not over it.
        assert_eq!(ask(&mut c, &mut m, &mut s, 11, &[a, 1 << 20]), 0);
        let wide = map(&mut c, &mut m, &mut s, 2 << 20);
        assert_eq!(wide + (2 << 20), b);
        m.write_u64(b, 7).unwrap();
        // Mapped and unmapped a thousand times, a gigabyte each (R095: after 146 GB
        // in all the next one was put over the program): always the same place.
        let first = map(&mut c, &mut m, &mut s, 1 << 30);
        for _ in 0..1000 {
            assert_eq!(ask(&mut c, &mut m, &mut s, 11, &[first, 1 << 30]), 0);
            assert_eq!(map(&mut c, &mut m, &mut s, 1 << 30), first);
        }
        assert_eq!(m.read_u64(b), Ok(7));
        // More than there is under the interpreter (InnoDB's reservation): above it,
        // where the reservation has the room; and refused where it has not.
        let huge = m.size() / 4;
        let got = map(&mut c, &mut m, &mut s, huge);
        if huge > INTERP_AT {
            assert!(got >= HIGH && got + huge < m.size(), "{got:#x}");
        }
        let all = m.size();
        assert_eq!(map(&mut c, &mut m, &mut s, all), ENOMEM.wrapping_neg());
        // "Not over anything" (MAP_FIXED_NOREPLACE) is refused where something is.
        assert_eq!(ask(&mut c, &mut m, &mut s, 9, &[b, 4096, 3, 0x10_0022, u64::MAX, 0]), EEXIST.wrapping_neg());
        assert_eq!(m.read_u64(b), Ok(7));
    }

    #[test]
    fn the_guests_own_mappings_are_said_as_the_kernel_says_them() {
        use crate::mem::{Region, R, W, X};
        // The guest's memory from 0x1000_0000_0000 in the host, 2^40 bytes. A program
        // of three segments (the host has it as two lines: it does not run the
        // guest's code, so the first two are one to it), its heap, an anonymous
        // mapping, the stack; and r64m's own lines before and after.
        let (base, size) = (0x1000_0000_0000u64, 1u64 << 40);
        let host = "\
00200000-00229000 r--p 00000000 00:23 591                                /r/r64m
100000400000-100000403000 r--p 00000000 fe:01 77                         /usr/bin/prog
100000403000-100000404000 rw-p 00003000 fe:01 77                         /usr/bin/prog
100000404000-100000407000 rw-p 00000000 00:00 0                          [heap]
100007f00000-100007f02000 rw-p 00000000 00:00 0 
10ffffff7000-10fffffff000 rw-p 00000000 00:00 0 
ffffc3101000-ffffc3122000 rw-p 00000000 00:00 0                          [stack]
";
        let regions = [
            Region { start: 0x40_0000, end: 0x40_1000, prot: R },
            Region { start: 0x40_1000, end: 0x40_3000, prot: R | X },
            Region { start: 0x40_3000, end: 0x40_4000, prot: R | W },
            Region { start: 0x40_4000, end: 0x40_6000, prot: R | W },
            Region { start: 0x7f0_0000, end: 0x7f0_1000, prot: 0 },
            Region { start: 0x7f0_1000, end: 0x7f0_2000, prot: R | W },
            Region { start: 0xff_ffff_7000, end: 0xff_ffff_f000, prot: R | W },
        ];
        let text = maps_text(&regions, host, base, size, (0x40_4000, 0x40_5800), 0xff_ffff_efff, &Default::default());
        assert_eq!(
            text,
            "\
00400000-00401000 r--p 00000000 fe:01 77                                 /usr/bin/prog
00401000-00403000 r-xp 00001000 fe:01 77                                 /usr/bin/prog
00403000-00404000 rw-p 00003000 fe:01 77                                 /usr/bin/prog
00404000-00406000 rw-p 00000000 00:00 0                                  [heap]
07f00000-07f01000 ---p 00000000 00:00 0 
07f01000-07f02000 rw-p 00000000 00:00 0 
ffffff7000-fffffff000 rw-p 00000000 00:00 0                              [stack]
"
        );
    }

    #[test]
    fn the_heap_does_not_grow_into_what_is_mapped() {
        let (mut c, mut m, mut s) = guest();
        let brk = ask(&mut c, &mut m, &mut s, 12, &[0]);
        let next = brk.next_multiple_of(4096) + 2 * 4096;
        // Something mapped two pages above the heap's end, at an address asked for.
        assert_eq!(ask(&mut c, &mut m, &mut s, 9, &[next, 4096, 3, 0x32, u64::MAX, 0]), next);
        m.write_u64(next, 5).unwrap();
        // Up to it the heap grows; into it, the break stays where it was.
        assert_eq!(ask(&mut c, &mut m, &mut s, 12, &[next]), next);
        assert_eq!(ask(&mut c, &mut m, &mut s, 12, &[next + 4096]), next);
        assert_eq!(m.read_u64(next), Ok(5));
    }

    #[test]
    fn mremap_shrinks_in_place_and_grows_by_moving() {
        let (mut c, mut m, mut s) = guest();
        let at = ask(&mut c, &mut m, &mut s, 9, &[0, 3 * 4096, 3, 0x22, u64::MAX, 0]);
        m.write_u64(at, 0x1111).unwrap();
        m.write_u64(at + 4096, 0x2222).unwrap();
        // Smaller: where it is, the rest gone.
        assert_eq!(ask(&mut c, &mut m, &mut s, 25, &[at, 3 * 4096, 2 * 4096, 0]), at);
        assert!(m.read_u64(at + 2 * 4096).is_err());
        // Of what is not mapped: EFAULT, whether or not it may move.
        assert_eq!(ask(&mut c, &mut m, &mut s, 25, &[at + 2 * 4096, 4096, 2 * 4096, 0]), EFAULT.wrapping_neg());
        assert_eq!(ask(&mut c, &mut m, &mut s, 25, &[at + 2 * 4096, 4096, 2 * 4096, 1]), EFAULT.wrapping_neg());
        // Larger, with something just after it and not allowed to move: refused
        // (with room it grows where it is, by the host's own on Linux: R150).
        // Allowed: somewhere else, with what it held, and the old place gone.
        assert_eq!(ask(&mut c, &mut m, &mut s, 9, &[at + 2 * 4096, 4096, 1, 0x32, u64::MAX, 0]), at + 2 * 4096);
        assert_eq!(ask(&mut c, &mut m, &mut s, 25, &[at, 2 * 4096, 5 * 4096, 0]), ENOMEM.wrapping_neg());
        let to = ask(&mut c, &mut m, &mut s, 25, &[at, 2 * 4096, 5 * 4096, 1]);
        assert!(to != at && to % 4096 == 0);
        assert_eq!((m.read_u64(to), m.read_u64(to + 4096), m.read_u64(to + 4 * 4096)), (Ok(0x1111), Ok(0x2222), Ok(0)));
        m.write_u64(to + 4 * 4096, 1).unwrap();
        assert!(m.read_u64(at).is_err());
        assert_eq!(ask(&mut c, &mut m, &mut s, 25, &[at + 1, 4096, 8192, 1]), EINVAL.wrapping_neg());
    }

    #[test]
    fn fs_and_gs_are_set_and_read_by_arch_prctl() {
        let (mut c, mut m, mut s) = guest();
        assert_eq!(ask(&mut c, &mut m, &mut s, 158, &[0x1002, 0x1234_5000]), 0);
        assert_eq!(ask(&mut c, &mut m, &mut s, 158, &[0x1001, 0x77]), 0);
        assert_eq!((c.fs_base, c.gs_base), (0x1234_5000, 0x77));
        assert_eq!(ask(&mut c, &mut m, &mut s, 158, &[0x1003, 0x10_0000]), 0);
        assert_eq!(m.read_u64(0x10_0000), Ok(0x1234_5000));
        assert_eq!(ask(&mut c, &mut m, &mut s, 158, &[0x1003, 0x30_0000]), EFAULT.wrapping_neg());
        assert_eq!(ask(&mut c, &mut m, &mut s, 158, &[0x3001, 0]), EINVAL.wrapping_neg());
    }

    #[test]
    fn what_a_signal_is_to_do_is_kept_and_given_back() {
        let (mut c, mut m, mut s) = guest();
        for (i, word) in [0x40_1000u64, 0x0400_0004, 0x40_2000, 0xff].into_iter().enumerate() {
            m.write_u64(0x10_0000 + 8 * i as u64, word).unwrap();
        }
        // Signal 2: set, with nothing asked back; then asked back while set again.
        assert_eq!(ask(&mut c, &mut m, &mut s, 13, &[2, 0x10_0000, 0, 8]), 0);
        m.write_u64(0x10_0000, 1).unwrap();
        assert_eq!(ask(&mut c, &mut m, &mut s, 13, &[2, 0x10_0000, 0x10_0100, 8]), 0);
        assert_eq!((m.read_u64(0x10_0100), m.read_u64(0x10_0118)), (Ok(0x40_1000), Ok(0xff)));
        // SIGKILL cannot be given a handler, though what it does can be read.
        assert_eq!(ask(&mut c, &mut m, &mut s, 13, &[9, 0x10_0000, 0, 8]), EINVAL.wrapping_neg());
        assert_eq!(ask(&mut c, &mut m, &mut s, 13, &[9, 0, 0x10_0100, 8]), 0);
        assert_eq!(ask(&mut c, &mut m, &mut s, 13, &[2, 0, 0, 16]), EINVAL.wrapping_neg());
    }

    #[test]
    fn the_blocked_signals_are_the_programs_own_set() {
        let (mut c, mut m, mut s) = guest();
        // Block 2, 11 and 9; then unblock 2; the old set comes back each time.
        m.write_u64(0x10_0000, 1 << 1 | 1 << 10 | 1 << 8).unwrap();
        assert_eq!(ask(&mut c, &mut m, &mut s, 14, &[0, 0x10_0000, 0x10_0008, 8]), 0);
        assert_eq!(m.read_u64(0x10_0008), Ok(0));
        m.write_u64(0x10_0000, 1 << 1).unwrap();
        assert_eq!(ask(&mut c, &mut m, &mut s, 14, &[1, 0x10_0000, 0x10_0008, 8]), 0);
        // SIGKILL was never in it; SIGSEGV is, to the program.
        assert_eq!(m.read_u64(0x10_0008), Ok(1 << 1 | 1 << 10));
        assert_eq!(s.blocked, 1 << 10);
        assert_eq!(ask(&mut c, &mut m, &mut s, 14, &[5, 0x10_0000, 0, 8]), EINVAL.wrapping_neg());
        // Put back, so that this test's thread is as it was.
        m.write_u64(0x10_0000, 0).unwrap();
        assert_eq!(ask(&mut c, &mut m, &mut s, 14, &[2, 0x10_0000, 0, 8]), 0);
    }

    #[test]
    fn the_flags_of_open_are_renumbered_both_ways() {
        // O_RDWR, O_CREAT and O_CLOEXEC are the same; the four that differ change
        // places and come back.
        assert_eq!(open_flags(0x8_0042, true), 0x8_0042);
        for (guest, host) in [(0x4000u64, 0x1_0000u64), (0x8000, 0x2_0000), (0x1_0000, 0x4000), (0x2_0000, 0x8000)] {
            assert_eq!(open_flags(guest | 0x241, true), host | 0x241);
            assert_eq!(open_flags(host | 0x241, false), guest | 0x241);
        }
        assert_eq!(open_flags(open_flags(0x3_c000, true), false), 0x3_c000);
    }

    #[test]
    fn a_call_that_is_not_known_is_refused_and_writev_writes_each_piece() {
        let (mut c, mut m, mut s) = guest();
        assert_eq!(ask(&mut c, &mut m, &mut s, 9999, &[]), ENOSYS.wrapping_neg());
        // Two pieces of 3 and 4 bytes and an empty one, to the standard output, which
        // goes nowhere here: seven written.
        for (i, word) in [0x10_0800u64, 3, 0x10_0900, 0, 0x10_0a00, 4].into_iter().enumerate() {
            m.write_u64(0x10_0000 + 8 * i as u64, word).unwrap();
        }
        assert_eq!(ask(&mut c, &mut m, &mut s, 20, &[1, 0x10_0000, 3]), 7);
        // A piece that is not the program's to read.
        m.write_u64(0x10_0000, 0x30_0000).unwrap();
        assert_eq!(ask(&mut c, &mut m, &mut s, 20, &[1, 0x10_0000, 3]), EFAULT.wrapping_neg());
        // The exit's code is its low byte.
        c.reg[RAX] = 231;
        c.reg[RDI] = 0x1_02;
        assert_eq!(call(&mut c, &mut m, &mut s), Some(Exit::Group(2)));
        // And `exit` is the thread's.
        c.reg[RAX] = 60;
        c.reg[RDI] = 7;
        assert_eq!(call(&mut c, &mut m, &mut s), Some(Exit::Thread(7)));
    }
}
