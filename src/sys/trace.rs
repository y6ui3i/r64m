//! ptrace (R140): a guest's tracer and its tracee, each a process of the host's
//! running r64m.
//!
//! The host's ptrace makes the relation: which process traces which, and the stops
//! the kernel reports to the tracer's `wait`. The guest's own stops are made by the
//! tracee's r64m where its state is whole, between two instructions: at a signal
//! it is about to deliver, after `execve`, at a call's entry and exit, after a
//! single step. There it writes what the tracer may ask (the registers as
//! `user_regs_struct` has them, floating point's state, the set of blocked
//! signals, the siginfo) into a block of its own and sends itself a SIGTRAP that
//! says where the block is (`stop`). The host's kernel stops it there for its
//! tracer, whose r64m knows the stop by that siginfo (`classify`), tells the guest
//! the status a kernel would, and reads and writes the block for the guest's
//! requests (`request`). When the tracee goes on it takes what was changed.

use super::{block_on_host, Sys, EFAULT, EINVAL};
use crate::cpu::{self, Cpu};
use crate::mem::Mem;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::mem::offset_of;
use std::sync::Mutex;

/// What a stop is.
pub const SIGNAL: u32 = 1;
pub const EXEC: u32 = 2;
pub const ENTRY: u32 = 3;
pub const EXIT: u32 = 4;
pub const STEP: u32 = 5;
/// A tracee telling its tracer where its block is, at `PTRACE_TRACEME`: unseen by
/// the guest.
const ANNOUNCE: u32 = 6;

/// How the tracee is to go on.
const CONT: u32 = 0;
const SYSCALL: u32 = 1;
const SINGLESTEP: u32 = 2;
const DETACH: u32 = 3;

/// What `dirty` says the tracer changed.
const REGS: u32 = 1;
const FP: u32 = 2;
const INFO: u32 = 4;
const MASK: u32 = 8;

/// The word a stop's siginfo carries (in its errno), so that the tracer knows it.
const MAGIC: u32 = 0x7236_346d;

/// A tracee's block: what the tracer may ask of it at a stop, and how it is to go
/// on. One for each thread, where it stays; the tracer's r64m is the same program,
/// and reads and writes it at its own offsets.
#[repr(C)]
pub struct Block {
    magic: u64,
    kind: u32,
    signo: u32,
    /// Where the guest's memory begins in the tracee's host process.
    base: u64,
    regs: [u64; 27],
    fp: [u8; 512],
    ymm: [u64; 32],
    in_use: u64,
    info: [u8; 128],
    blocked: u64,
    dirty: u32,
    resume: u32,
    resume_signal: u32,
    poked: u32,
    pokes: [[u64; 2]; 16],
    /// For `PTRACE_GET_SYSCALL_INFO`: the call's number and arguments, or its
    /// answer.
    call: [u64; 8],
    /// The guest's mappings as the tracee's r64m has them: where its list is in the
    /// tracee's host process, and how long. A word of the guest's memory where
    /// nothing is mapped is none, whatever the host has there.
    regions: u64,
    regions_len: u64,
}

thread_local! {
    static BLOCK: Cell<*mut Block> = const { Cell::new(std::ptr::null_mut()) };
    static TRACED: Cell<bool> = const { Cell::new(false) };
    static MODE: Cell<u32> = const { Cell::new(CONT) };
}

fn block() -> &'static mut Block {
    BLOCK.with(|b| {
        if b.get().is_null() {
            let fresh: Box<Block> = Box::new(unsafe { std::mem::zeroed() });
            b.set(Box::into_raw(fresh));
        }
        unsafe { &mut *b.get() }
    })
}

/// Is this thread traced by a guest's tracer?
pub fn traced() -> bool {
    TRACED.with(|t| t.get())
}

/// Is it to stop at each call's entry and exit?
pub fn at_calls() -> bool {
    traced() && MODE.with(|m| m.get()) == SYSCALL
}

/// Is it to stop after each instruction?
pub fn stepping() -> bool {
    traced() && MODE.with(|m| m.get()) == SINGLESTEP
}

/// A process made by `fork`: traced only if its tracer says so, which it has not.
pub fn forked() {
    TRACED.with(|t| t.set(false));
    MODE.with(|m| m.set(CONT));
    tracees().clear();
}

/// The thread's tracer, as the kernel says it: 0 for none.
fn tracer() -> i32 {
    let status = std::fs::read_to_string("/proc/thread-self/status").unwrap_or_default();
    status.lines().find_map(|l| l.strip_prefix("TracerPid:")).and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

/// The registers as `user_regs_struct` has them.
fn regs_of(c: &Cpu, orig_rax: u64) -> [u64; 27] {
    let r = &c.reg;
    [
        r[15], r[14], r[13], r[12], r[5], r[3], r[11], r[10], r[9], r[8], r[0], r[1], r[2], r[6], r[7], orig_rax, c.rip, 0x33, c.rflags | 2, r[4], 0x2b,
        c.fs_base, c.gs_base, 0, 0, 0, 0,
    ]
}

/// The flags a tracer may change (the kernel's FLAG_MASK).
const FLAGS: u64 = 0x1 | 0x4 | 0x10 | 0x40 | 0x80 | 0x100 | 0x400 | 0x800 | 0x4000 | 0x1_0000 | 0x4_0000;

fn set_regs(c: &mut Cpu, regs: &[u64; 27]) {
    let order = [15, 14, 13, 12, 5, 3, 11, 10, 9, 8, 0, 1, 2, 6, 7];
    for (i, &r) in order.iter().enumerate() {
        c.reg[r] = regs[i];
    }
    c.rip = regs[16];
    c.rflags = c.rflags & !FLAGS | regs[18] & FLAGS;
    c.reg[4] = regs[19];
    c.fs_base = regs[21];
    c.gs_base = regs[22];
}

/// A stop of the guest's (see the module's words). What comes back: the signal the
/// tracer said to go on with, the siginfo (as the tracer left it), and `orig_rax`
/// (which a tracer may change at a call's entry).
pub fn stop(c: &mut Cpu, m: &mut Mem, s: &mut Sys, kind: u32, signo: u32, info: &[u8; 128], orig_rax: u64) -> (u32, [u8; 128], u64) {
    if !traced() {
        return (signo, *info, orig_rax);
    }
    if tracer() == 0 {
        TRACED.with(|t| t.set(false));
        MODE.with(|m| m.set(CONT));
        return (signo, *info, orig_rax);
    }
    cpu::settle(c);
    let b = block();
    b.magic = MAGIC as u64;
    b.kind = kind;
    b.signo = signo;
    b.base = m.base() as u64;
    m.sync();
    b.regions = m.regions().as_ptr() as u64;
    b.regions_len = m.regions().len() as u64;
    b.regs = regs_of(c, orig_rax);
    b.fp = [0; 512];
    b.fp[..416].copy_from_slice(&cpu::fx_image(c));
    b.ymm = c.ymm;
    b.in_use = (c.in_use | (c.in_use & 4) >> 1 | 3) as u64;
    b.info = *info;
    b.blocked = s.blocked;
    b.dirty = 0;
    b.resume = CONT;
    b.resume_signal = 0;
    b.poked = 0;
    // The SIGTRAP that stops it: by itself to itself, with the word and the
    // block's place, and let through whatever the guest has blocked.
    let mut si = [0u8; 128];
    si[0..4].copy_from_slice(&5u32.to_le_bytes());
    si[4..8].copy_from_slice(&MAGIC.to_le_bytes());
    si[8..12].copy_from_slice(&(-1i32).to_le_bytes());
    si[16..20].copy_from_slice(&unsafe { libc::getpid() }.to_le_bytes());
    si[24..32].copy_from_slice(&(b as *mut Block as u64).to_le_bytes());
    let mut was = 0u64;
    let open = 1u64 << 4;
    unsafe {
        libc::syscall(libc::SYS_rt_sigprocmask, libc::SIG_UNBLOCK, &open as *const u64, &mut was as *mut u64, 8usize);
        libc::syscall(libc::SYS_rt_tgsigqueueinfo, libc::getpid(), libc::gettid(), 5, si.as_ptr());
        libc::syscall(libc::SYS_rt_sigprocmask, libc::SIG_SETMASK, &was as *const u64, 0usize, 8usize);
    }
    // Gone on: what the tracer changed.
    let b = block();
    if b.dirty & REGS != 0 {
        set_regs(c, &b.regs);
    }
    if b.dirty & FP != 0 {
        let mut image = [0u8; 416];
        image.copy_from_slice(&b.fp[..416]);
        cpu::fx_take(c, &image);
        c.ymm = b.ymm;
    }
    if b.dirty & MASK != 0 {
        s.blocked = b.blocked & !(1 << 8 | 1 << 18);
        block_on_host(s.blocked);
    }
    for i in 0..(b.poked as usize).min(16) {
        let [start, end] = b.pokes[i];
        s.change(start & !(crate::mem::PAGE - 1), end.next_multiple_of(crate::mem::PAGE));
    }
    let mode = b.resume;
    if mode == DETACH {
        TRACED.with(|t| t.set(false));
        MODE.with(|m| m.set(CONT));
    } else {
        MODE.with(|m| m.set(mode));
    }
    let info = if b.dirty & INFO != 0 { b.info } else { *info };
    (b.resume_signal, info, b.regs[15])
}

/// `PTRACE_TRACEME`: the host's, which makes the parent's r64m the tracer; then
/// the tracer is told where the block is, unseen by the guest.
pub fn trace_me(c: &mut Cpu, m: &mut Mem, s: &mut Sys) -> Result<u64, u64> {
    if unsafe { libc::syscall(libc::SYS_ptrace, libc::PTRACE_TRACEME, 0, 0, 0) } != 0 {
        return Err(super::errno());
    }
    TRACED.with(|t| t.set(true));
    stop(c, m, s, ANNOUNCE, 0, &[0; 128], u64::MAX);
    Ok(0)
}

/// A program r64m was started for by a traced `execve`: the stop after it, as the
/// kernel's (SIGTRAP; the A register 0 and the call's number in `orig_rax`).
pub fn exec_stop(c: &mut Cpu, m: &mut Mem, s: &mut Sys) {
    if tracer() == 0 {
        return;
    }
    TRACED.with(|t| t.set(true));
    let mut info = [0u8; 128];
    info[0..4].copy_from_slice(&5u32.to_le_bytes());
    info[16..20].copy_from_slice(&unsafe { libc::getpid() }.to_le_bytes());
    c.reg[0] = 0;
    stop(c, m, s, EXEC, 5, &info, 59);
}

/// A single step's stop: SIGTRAP, TRAP_TRACE.
pub fn step_stop(c: &mut Cpu, m: &mut Mem, s: &mut Sys) {
    let mut info = [0u8; 128];
    info[0..4].copy_from_slice(&5u32.to_le_bytes());
    info[8..12].copy_from_slice(&2u32.to_le_bytes());
    info[16..24].copy_from_slice(&c.rip.to_le_bytes());
    stop(c, m, s, STEP, 5, &info, u64::MAX);
}

/// A call's entry: `orig_rax` its number and the A register -ENOSYS, as the
/// kernel has them there; what comes back is the number to make (or -1, none).
pub fn entry_stop(c: &mut Cpu, m: &mut Mem, s: &mut Sys, number: u64, args: [u64; 6]) -> u64 {
    let b = block();
    b.call = [1, number, args[0], args[1], args[2], args[3], args[4], args[5]];
    c.reg[0] = 38u64.wrapping_neg();
    let mut info = [0u8; 128];
    info[0..4].copy_from_slice(&5u32.to_le_bytes());
    info[8..12].copy_from_slice(&0x85u32.to_le_bytes());
    let (_, _, orig) = stop(c, m, s, ENTRY, 5, &info, number);
    orig
}

/// A call's exit: the A register its answer.
pub fn exit_stop(c: &mut Cpu, m: &mut Mem, s: &mut Sys, number: u64) {
    let b = block();
    let answer = c.reg[0];
    b.call = [2, answer, ((answer as i64) < 0 && (answer as i64) > -4096) as u64, 0, 0, 0, 0, 0];
    let mut info = [0u8; 128];
    info[0..4].copy_from_slice(&5u32.to_le_bytes());
    info[8..12].copy_from_slice(&0x85u32.to_le_bytes());
    stop(c, m, s, EXIT, 5, &info, number);
}

// ---- the tracer's side ---------------------------------------------------------

/// What the tracer's r64m keeps of each tracee: where its block is, the guest's
/// options, the message of its last event, whether it is stopped where the block
/// holds its state.
#[derive(Clone, Copy, Default)]
struct Tracee {
    block: u64,
    options: u64,
    message: u64,
    stopped: bool,
    kind: u32,
}

static TRACEES: Mutex<BTreeMap<i32, Tracee>> = Mutex::new(BTreeMap::new());

fn tracees() -> std::sync::MutexGuard<'static, BTreeMap<i32, Tracee>> {
    TRACEES.lock().unwrap_or_else(|e| e.into_inner())
}

const TRACESYSGOOD: u64 = 1;
const TRACEEXEC: u64 = 0x10;
const EXITKILL: u64 = 1 << 20;
const EVENT_EXEC: i32 = 4;

fn host_ptrace(request: libc::c_long, tid: i32, addr: u64, data: u64) -> Result<u64, u64> {
    let r = unsafe { libc::syscall(libc::SYS_ptrace, request, tid as libc::c_long, addr, data) };
    if r < 0 { Err(super::errno()) } else { Ok(r as u64) }
}

/// Reads or writes the tracee's memory at a host address of its own.
fn across(tid: i32, at: u64, buf: &mut [u8], write: bool) -> Result<(), u64> {
    let local = libc::iovec { iov_base: buf.as_mut_ptr() as *mut libc::c_void, iov_len: buf.len() };
    let remote = libc::iovec { iov_base: at as *mut libc::c_void, iov_len: buf.len() };
    let n = unsafe {
        if write { libc::process_vm_writev(tid, &local, 1, &remote, 1, 0) } else { libc::process_vm_readv(tid, &local, 1, &remote, 1, 0) }
    };
    if n as usize == buf.len() { Ok(()) } else { Err(libc::ESRCH as u64) }
}

fn read_field(tid: i32, block: u64, offset: usize, buf: &mut [u8]) -> Result<(), u64> {
    across(tid, block + offset as u64, buf, false)
}

fn write_field(tid: i32, block: u64, offset: usize, buf: &[u8]) -> Result<(), u64> {
    let mut copy = buf.to_vec();
    across(tid, block + offset as u64, &mut copy, true)
}

fn read_u32(tid: i32, block: u64, offset: usize) -> Result<u32, u64> {
    let mut b = [0u8; 4];
    read_field(tid, block, offset, &mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64(tid: i32, block: u64, offset: usize) -> Result<u64, u64> {
    let mut b = [0u8; 8];
    read_field(tid, block, offset, &mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn mark_dirty(tid: i32, block: u64, what: u32) -> Result<(), u64> {
    let was = read_u32(tid, block, offset_of!(Block, dirty))?;
    write_field(tid, block, offset_of!(Block, dirty), &(was | what).to_le_bytes())
}

/// A stop the host reported to this tracer's `wait`, of a thread it may trace:
/// what the guest is to be told (`Some`, the status), or nothing, the thread
/// having been let go on unseen.
pub fn classify(tid: i32, status: i32) -> Option<i32> {
    let sig = status >> 8 & 0xff;
    // An event of the host's own: r64m's `execve` of itself.
    if status >> 16 != 0 {
        let _ = host_ptrace(libc::PTRACE_CONT as libc::c_long, tid, 0, 0);
        return None;
    }
    let mut si = [0u8; 128];
    if host_ptrace(libc::PTRACE_GETSIGINFO as libc::c_long, tid, 0, si.as_mut_ptr() as u64).is_err() {
        // A group-stop, or a child not traced: as it is.
        return Some(status);
    }
    let word = |at: usize| u32::from_le_bytes(si[at..at + 4].try_into().expect("four"));
    if sig == 5 && word(4) == MAGIC && word(8) as i32 == -1 {
        let block = u64::from_le_bytes(si[24..32].try_into().expect("eight"));
        let kind = read_u32(tid, block, offset_of!(Block, kind)).unwrap_or(0);
        let signo = read_u32(tid, block, offset_of!(Block, signo)).unwrap_or(0);
        let mut all = tracees();
        let t = all.entry(tid).or_default();
        t.block = block;
        if kind == ANNOUNCE {
            // Its later `execve`s are events, which are let go on unseen.
            let _ = host_ptrace(libc::PTRACE_SETOPTIONS as libc::c_long, tid, 0, (libc::PTRACE_O_TRACEEXEC as u64) | if t.options & EXITKILL != 0 { EXITKILL } else { 0 });
            drop(all);
            let _ = host_ptrace(libc::PTRACE_CONT as libc::c_long, tid, 0, 0);
            return None;
        }
        t.stopped = true;
        t.kind = kind;
        let stop = match kind {
            EXEC if t.options & TRACEEXEC != 0 => {
                t.message = tid as u64;
                5 | EVENT_EXEC << 8
            }
            ENTRY | EXIT => 5 | if t.options & TRACESYSGOOD != 0 { 0x80 } else { 0 },
            SIGNAL => signo as i32,
            _ => 5,
        };
        return Some(stop << 8 | 0x7f);
    }
    // A signal on its way to the tracee's r64m, which delivers it to the guest
    // (and stops there): let it go on with it. The SIGTRAP the kernel sends a
    // traced process after its `execve`, when the host had no option for it: r64m's
    // own, and dropped.
    let to_itself = sig == 5 && word(8) == 0 && i32::from_le_bytes(si[16..20].try_into().expect("four")) == tid;
    let _ = host_ptrace(libc::PTRACE_CONT as libc::c_long, tid, 0, if to_itself { 0 } else { sig as u64 });
    None
}

/// A tracee is gone.
pub fn gone(tid: i32) {
    tracees().remove(&tid);
}

/// The guest's `ptrace` on the tracer's side.
pub fn request(m: &mut Mem, s: &mut Sys, c: &mut Cpu, req: u64, pid: u64, addr: u64, data: u64) -> Result<u64, u64> {
    const EIO: u64 = libc::EIO as u64;
    const ESRCH: u64 = libc::ESRCH as u64;
    if req == 0 {
        return trace_me(c, m, s);
    }
    let tid = pid as i32;
    let Some(t) = tracees().get(&tid).copied() else {
        // Of a process r64m does not trace for the guest: ATTACH and SEIZE are not
        // written (R140); the rest as the kernel says of one not traced.
        return Err(if matches!(req, 16 | 0x4206) { libc::EPERM as u64 } else { ESRCH });
    };
    let block = t.block;
    let base = read_u64(tid, block, offset_of!(Block, base))?;
    let size = m.size();
    // Is the word at `at` in what the guest has mapped (by any protection, as the
    // kernel's ptrace reads and writes past protections)?
    let mapped = |at: u64| -> bool {
        let (Ok(list), Ok(len)) = (read_u64(tid, block, offset_of!(Block, regions)), read_u64(tid, block, offset_of!(Block, regions_len))) else { return false };
        let one = std::mem::size_of::<crate::mem::Region>();
        let mut bytes = vec![0u8; one * len.min(1 << 16) as usize];
        if across(tid, list, &mut bytes, false).is_err() {
            return false;
        }
        bytes.chunks(one).any(|r| {
            let region: crate::mem::Region = unsafe { std::ptr::read_unaligned(r.as_ptr() as *const crate::mem::Region) };
            region.start <= at && at + 8 <= region.end
        })
    };
    let stopped = |t: &Tracee| if t.stopped { Ok(()) } else { Err(ESRCH) };
    let go_on = |mode: u32, signal: u64| -> Result<u64, u64> {
        if signal > 64 {
            return Err(EIO);
        }
        write_field(tid, block, offset_of!(Block, resume), &mode.to_le_bytes())?;
        write_field(tid, block, offset_of!(Block, resume_signal), &(signal as u32).to_le_bytes())?;
        if let Some(t) = tracees().get_mut(&tid) {
            t.stopped = false;
        }
        if mode == DETACH {
            tracees().remove(&tid);
            host_ptrace(libc::PTRACE_DETACH as libc::c_long, tid, 0, 0)
        } else {
            host_ptrace(libc::PTRACE_CONT as libc::c_long, tid, 0, 0)
        }
    };
    let regs = || -> Result<[u64; 27], u64> {
        let mut b = [0u8; 216];
        read_field(tid, block, offset_of!(Block, regs), &mut b)?;
        Ok(std::array::from_fn(|i| u64::from_le_bytes(b[8 * i..8 * i + 8].try_into().expect("eight"))))
    };
    let put_regs = |r: &[u64; 27]| -> Result<(), u64> {
        let bytes: Vec<u8> = r.iter().flat_map(|w| w.to_le_bytes()).collect();
        write_field(tid, block, offset_of!(Block, regs), &bytes)?;
        mark_dirty(tid, block, REGS)
    };
    match req {
        // PEEKTEXT, PEEKDATA: a word of the tracee's memory, to where `data` says.
        1 | 2 => {
            stopped(&t)?;
            if addr >= size || size - addr < 8 || !mapped(addr) {
                return Err(EIO);
            }
            let mut word = 0u64;
            host_ptrace(libc::PTRACE_PEEKDATA as libc::c_long, tid, base + addr, &mut word as *mut u64 as u64).map_err(|_| EIO)?;
            m.write_u64(data, word).map_err(|_| EFAULT)?;
            Ok(0)
        }
        // PEEKUSER: a word of `struct user` by its offset.
        3 => {
            stopped(&t)?;
            if addr % 8 != 0 || addr >= 912 {
                return Err(EIO);
            }
            let word = if addr < 216 { regs()?[addr as usize / 8] } else { 0 };
            m.write_u64(data, word).map_err(|_| EFAULT)?;
            Ok(0)
        }
        // POKETEXT, POKEDATA: and the tracee forgets what it made of the place.
        4 | 5 => {
            stopped(&t)?;
            if addr >= size || size - addr < 8 || !mapped(addr) {
                return Err(EIO);
            }
            host_ptrace(libc::PTRACE_POKEDATA as libc::c_long, tid, base + addr, data).map_err(|_| EIO)?;
            let n = read_u32(tid, block, offset_of!(Block, poked))?;
            if n < 16 {
                write_field(tid, block, offset_of!(Block, pokes) + 16 * n as usize, &[addr.to_le_bytes(), (addr + 8).to_le_bytes()].concat())?;
                write_field(tid, block, offset_of!(Block, poked), &(n + 1).to_le_bytes())?;
            }
            Ok(0)
        }
        // POKEUSER: of the general registers; the debug registers only to nothing.
        6 => {
            stopped(&t)?;
            if addr % 8 != 0 || addr >= 912 {
                return Err(EIO);
            }
            if addr < 216 {
                let mut r = regs()?;
                r[addr as usize / 8] = data;
                put_regs(&r)?;
            } else if (848..912).contains(&addr) && data != 0 {
                return Err(EIO);
            }
            Ok(0)
        }
        7 => {
            stopped(&t)?;
            go_on(CONT, data)
        }
        24 => {
            stopped(&t)?;
            go_on(SYSCALL, data)
        }
        9 => {
            stopped(&t)?;
            go_on(SINGLESTEP, data)
        }
        8 => {
            tracees().remove(&tid);
            if unsafe { libc::kill(tid, libc::SIGKILL) } != 0 {
                return Err(super::errno());
            }
            Ok(0)
        }
        17 => {
            stopped(&t)?;
            go_on(DETACH, data)
        }
        // GETREGS, SETREGS.
        12 => {
            stopped(&t)?;
            let bytes: Vec<u8> = regs()?.iter().flat_map(|w| w.to_le_bytes()).collect();
            m.write_bytes(data, &bytes).map_err(|_| EFAULT)?;
            Ok(0)
        }
        13 => {
            stopped(&t)?;
            let mut bytes = [0u8; 216];
            m.read_bytes(data, &mut bytes).map_err(|_| EFAULT)?;
            put_regs(&std::array::from_fn(|i| u64::from_le_bytes(bytes[8 * i..8 * i + 8].try_into().expect("eight"))))?;
            Ok(0)
        }
        // GETFPREGS, SETFPREGS: FXSAVE's area.
        14 => {
            stopped(&t)?;
            let mut fp = [0u8; 512];
            read_field(tid, block, offset_of!(Block, fp), &mut fp)?;
            m.write_bytes(data, &fp).map_err(|_| EFAULT)?;
            Ok(0)
        }
        15 => {
            stopped(&t)?;
            let mut fp = [0u8; 512];
            m.read_bytes(data, &mut fp).map_err(|_| EFAULT)?;
            write_field(tid, block, offset_of!(Block, fp), &fp)?;
            mark_dirty(tid, block, FP)?;
            Ok(0)
        }
        // SETOPTIONS.
        0x4200 => {
            if data & !(0x7f | EXITKILL | 1 << 21) != 0 {
                return Err(EINVAL);
            }
            if let Some(t) = tracees().get_mut(&tid) {
                t.options = data;
            }
            let host = libc::PTRACE_O_TRACEEXEC as u64 | if data & EXITKILL != 0 { EXITKILL } else { 0 };
            host_ptrace(libc::PTRACE_SETOPTIONS as libc::c_long, tid, 0, host)?;
            Ok(0)
        }
        // GETEVENTMSG.
        0x4201 => {
            m.write_u64(data, t.message).map_err(|_| EFAULT)?;
            Ok(0)
        }
        // GETSIGINFO, SETSIGINFO.
        0x4202 => {
            stopped(&t)?;
            let mut info = [0u8; 128];
            read_field(tid, block, offset_of!(Block, info), &mut info)?;
            m.write_bytes(data, &info).map_err(|_| EFAULT)?;
            Ok(0)
        }
        0x4203 => {
            stopped(&t)?;
            let mut info = [0u8; 128];
            m.read_bytes(data, &mut info).map_err(|_| EFAULT)?;
            write_field(tid, block, offset_of!(Block, info), &info)?;
            mark_dirty(tid, block, INFO)?;
            Ok(0)
        }
        // GETREGSET, SETREGSET: the general registers, floating point's (FXSAVE's
        // area), and the XSAVE area of a machine with AVX; by a piece of memory
        // whose length is said back.
        0x4204 | 0x4205 => {
            stopped(&t)?;
            let (at, len) = (m.read_u64(data).map_err(|_| EFAULT)?, m.read_u64(data + 8).map_err(|_| EFAULT)?);
            let mut image = match addr {
                1 => regs()?.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>(),
                2 => {
                    let mut fp = vec![0u8; 512];
                    read_field(tid, block, offset_of!(Block, fp), &mut fp)?;
                    fp
                }
                0x202 => {
                    let mut x = vec![0u8; 832];
                    read_field(tid, block, offset_of!(Block, fp), &mut x[..512])?;
                    let mut ymm = [0u8; 256];
                    read_field(tid, block, offset_of!(Block, ymm), &mut ymm)?;
                    let in_use = read_u64(tid, block, offset_of!(Block, in_use))?;
                    x[512..520].copy_from_slice(&in_use.to_le_bytes());
                    x[576..832].copy_from_slice(&ymm);
                    x
                }
                _ => return Err(EINVAL),
            };
            let n = (len as usize).min(image.len());
            if req == 0x4204 {
                m.write_bytes(at, &image[..n]).map_err(|_| EFAULT)?;
                m.write_u64(data + 8, n as u64).map_err(|_| EFAULT)?;
                return Ok(0);
            }
            m.read_bytes(at, &mut image[..n]).map_err(|_| EFAULT)?;
            match addr {
                1 => {
                    let mut r = regs()?;
                    for (i, w) in r.iter_mut().enumerate().take(n / 8) {
                        *w = u64::from_le_bytes(image[8 * i..8 * i + 8].try_into().expect("eight"));
                    }
                    put_regs(&r)?;
                }
                _ => {
                    write_field(tid, block, offset_of!(Block, fp), &image[..n.min(512)])?;
                    if addr == 0x202 && n >= 832 {
                        write_field(tid, block, offset_of!(Block, ymm), &image[576..832])?;
                    }
                    mark_dirty(tid, block, FP)?;
                }
            }
            Ok(0)
        }
        // GETSIGMASK, SETSIGMASK.
        0x420a | 0x420b => {
            stopped(&t)?;
            if addr != 8 {
                return Err(EINVAL);
            }
            if req == 0x420a {
                let set = read_u64(tid, block, offset_of!(Block, blocked))?;
                m.write_u64(data, set).map_err(|_| EFAULT)?;
            } else {
                let set = m.read_u64(data).map_err(|_| EFAULT)?;
                write_field(tid, block, offset_of!(Block, blocked), &set.to_le_bytes())?;
                mark_dirty(tid, block, MASK)?;
            }
            Ok(0)
        }
        // GET_SYSCALL_INFO: what the stop is, of which architecture, where, and the
        // call's number and arguments or its answer.
        0x420e => {
            stopped(&t)?;
            let mut call = [0u8; 64];
            read_field(tid, block, offset_of!(Block, call), &mut call)?;
            let w = |i: usize| u64::from_le_bytes(call[8 * i..8 * i + 8].try_into().expect("eight"));
            let r = regs()?;
            let op: u8 = match t.kind {
                ENTRY => 1,
                EXIT => 2,
                _ => 0,
            };
            let mut out = vec![0u8; 24];
            out[0] = op;
            out[4..8].copy_from_slice(&super::seccomp::ARCH_X86_64.to_le_bytes());
            out[8..16].copy_from_slice(&r[16].to_le_bytes());
            out[16..24].copy_from_slice(&r[19].to_le_bytes());
            match op {
                1 => {
                    for i in 1..8 {
                        out.extend(w(i).to_le_bytes());
                    }
                }
                2 => {
                    out.extend(w(1).to_le_bytes());
                    out.push(w(2) as u8);
                    out.extend([0u8; 7]);
                }
                _ => {}
            }
            let n = (addr as usize).min(out.len());
            m.write_bytes(data, &out[..n]).map_err(|_| EFAULT)?;
            Ok(out.len() as u64)
        }
        // ARCH_PRCTL: the bases of FS and GS.
        30 => {
            stopped(&t)?;
            let mut r = regs()?;
            match data {
                0x1001 => r[22] = addr,
                0x1002 => r[21] = addr,
                0x1003 => return m.write_u64(addr, r[21]).map(|()| 0).map_err(|_| EFAULT),
                0x1004 => return m.write_u64(addr, r[22]).map(|()| 0).map_err(|_| EFAULT),
                _ => return Err(EINVAL),
            }
            put_regs(&r)?;
            Ok(0)
        }
        _ => Err(EIO),
    }
}
