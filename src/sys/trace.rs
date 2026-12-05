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
/// An event of `fork`, `vfork` or `clone` (R186): the new one's number in `signo`,
/// the event in `call`'s first word.
const NEW: u32 = 7;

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
const DEBUG: u32 = 16;

/// The word a stop's siginfo carries (in its errno), so that the tracer knows it.
const MAGIC: u32 = 0x7236_346d;
/// The codes (`si_code`) of two more signals that carry it (R186): a signal of
/// the host's to a tracee, carried to its r64m as SIGBUS, and one its r64m
/// sends itself after its tracer has seen it, which the tracer lets through.
const FORWARD: i32 = -0x7236;
const PASS: i32 = -0x7237;
/// And one the tracer's r64m sends a thread it has taken by ATTACH or SEIZE, or
/// tells to stop by INTERRUPT (R187): its word 24 says which (`ASKED_*`).
const ASKS: i32 = -0x7238;
const ASKED_ATTACH: u32 = 1;
const ASKED_SEIZE: u32 = 2;
const ASKED_INTERRUPT: u32 = 3;
const EVENT_STOP: u32 = 128;

/// A tracee's block: what the tracer may ask of it at a stop, and how it is to go
/// on. One for each thread, where it stays; the tracer's r64m is the same program,
/// and reads and writes it at its own offsets.
#[repr(C)]
pub struct Block {
    magic: u64,
    kind: u32,
    signo: u32,
    /// Where the guest's memory begins in the tracee's host process, and how much
    /// of it there is.
    base: u64,
    size: u64,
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
    /// The guest's auxiliary vector and its program's name, where they are in the
    /// tracee's host process (R186).
    auxv: u64,
    auxv_len: u64,
    program: u64,
    program_len: u64,
    /// The debug registers, DR0 to DR7 (R186).
    debug: [u64; 8],
    /// The guest's tracer's options (R186): what new threads and processes are to
    /// be traced.
    options: u64,
    /// The siginfo of a signal of the host's carried to the tracee (R186).
    forwarded: [u8; 128],
}

thread_local! {
    static BLOCK: Cell<*mut Block> = const { Cell::new(std::ptr::null_mut()) };
    static TRACED: Cell<bool> = const { Cell::new(false) };
    static MODE: Cell<u32> = const { Cell::new(CONT) };
    static IN_VFORK: Cell<bool> = const { Cell::new(false) };
    /// A child of `vfork` that asked to be traced, which the host traces from its
    /// `execve` (R187).
    static TRACED_FROM_EXEC: Cell<bool> = const { Cell::new(false) };
    /// The thread's debug registers (R186), and the bytes each watched place held
    /// when the thread last went on.
    static DEBUG_REGS: Cell<[u64; 8]> = const { Cell::new([0; 8]) };
    static WATCHED: Cell<[u64; 4]> = const { Cell::new([0; 4]) };
    /// A new thread or process traced from its start: it stops first (SIGSTOP).
    static BEGINS_STOPPED: Cell<bool> = const { Cell::new(false) };
    /// What a tracer that took this thread by ATTACH or SEIZE asked of it (R187),
    /// set by the host's handler and done between two instructions: a bit for
    /// each `ASKED_*`, since a tracer may ask twice before either is done (R189:
    /// SEIZE, then INTERRUPT with no wait between).
    static ASKED: Cell<u32> = const { Cell::new(0) };
    /// A call a signal cut short, which is to be started again (R187): a stop
    /// before it is, shows the thread in it, as the kernel's does. The number
    /// shown in `orig_rax`, the error shown in the A register, and the number the
    /// A register has again when the thread goes on (R189: restart_syscall's).
    static CUT_SHORT: Cell<Option<(u64, u64, u64)>> = const { Cell::new(None) };
}

/// The call `number` was cut short and is to be started again: the thread is back
/// at its SYSCALL instruction (R187), and a stop shows it with -ERESTARTSYS.
pub fn cut_short(number: u64) {
    cut_short_as(number, ERESTARTSYS, number);
}

pub const ERESTARTSYS: u64 = 512;
pub const ERESTARTNOHAND: u64 = 514;
pub const ERESTART_RESTARTBLOCK: u64 = 516;

/// The same, shown as the call `number` cut short with the error `error` (one of
/// the kernel's -ERESTART...), the thread going on with `again` in the A
/// register: the call itself, or restart_syscall (219) for -ERESTART_RESTARTBLOCK
/// (R189).
pub fn cut_short_as(number: u64, error: u64, again: u64) {
    CUT_SHORT.with(|c| c.set(Some((number, error, again))));
}

/// Does a tracer's asking wait that stops the thread (ATTACH, INTERRUPT), not
/// only takes it unseen (SEIZE)? (R189: SEIZE cuts no sleep short.)
pub fn asks_a_stop() -> bool {
    ASKED.with(|a| a.get()) & (1 << ASKED_ATTACH | 1 << ASKED_INTERRUPT) != 0
}

/// The thread has gone on from where the call was cut short.
pub fn gone_on() {
    CUT_SHORT.with(|c| c.set(None));
}

/// The options of PTRACE_SETOPTIONS that follow new ones, and their events.
const TRACEFORK: u64 = 2;
const TRACEVFORK: u64 = 4;
const TRACECLONE: u64 = 8;
/// Not the kernel's: a mark among the options that the tracer took the thread by
/// PTRACE_SEIZE, which the new ones it follows have too, and which makes their
/// first stop PTRACE_EVENT_STOP, not SIGSTOP (R187).
const SEIZED: u64 = 1 << 63;
pub const EVENT_FORK: u32 = 1;
pub const EVENT_VFORK: u32 = 2;
pub const EVENT_CLONE: u32 = 3;

/// Whether a new one, made with the event `event`, is to be traced as this thread
/// is (its tracer asked for it): the options it will have.
pub fn follows(event: u32) -> Option<u64> {
    if !traced() {
        return None;
    }
    let options = block().options;
    let asked = match event {
        EVENT_FORK => TRACEFORK,
        EVENT_VFORK => TRACEVFORK,
        _ => TRACECLONE,
    };
    (options & asked != 0).then_some(options)
}

/// In a new thread or process that is traced from its start: it is, with the
/// options its maker had, and stops first.
pub fn begins_followed(options: u64) {
    TRACED.with(|t| t.set(true));
    MODE.with(|m| m.set(CONT));
    block().options = options;
    BEGINS_STOPPED.with(|b| b.set(true));
}

/// The first stop of a new one traced from its start, as the kernel's: SIGSTOP, or
/// PTRACE_EVENT_STOP if its tracer took its maker by SEIZE.
pub fn begun(c: &mut Cpu, m: &mut Mem, s: &mut Sys) {
    if !BEGINS_STOPPED.with(|b| b.replace(false)) {
        return;
    }
    // Its tracer takes it when it is told of its maker's event (R187): until then,
    // which may be as long as the tracer waits for another, it waits.
    // A tracer gone meanwhile never comes: after a while it goes on, untraced.
    let since = std::time::Instant::now();
    while tracer() == 0 {
        if since.elapsed() > std::time::Duration::from_secs(30) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    if block().options & SEIZED != 0 {
        made(c, m, s, EVENT_STOP, 0, u64::MAX);
        return;
    }
    let mut info = [0u8; 128];
    info[0..4].copy_from_slice(&19u32.to_le_bytes());
    stop(c, m, s, SIGNAL, 19, &info, u64::MAX);
}

/// A signal carried to this thread by its tracer's r64m (R186), as the host's
/// handler finds it: the signal and its siginfo. From a handler: nothing is made.
pub fn forwarded(signal: i32, info: &[u8; 128]) -> Option<(usize, [u8; 128])> {
    let word = |at: usize| u32::from_le_bytes(info[at..at + 4].try_into().expect("four"));
    if signal != libc::SIGBUS || word(4) != MAGIC || word(8) as i32 != FORWARD {
        return None;
    }
    let b = BLOCK.with(|b| b.get());
    if b.is_null() {
        return None;
    }
    let real = word(24) as usize;
    (1..=64).contains(&real).then(|| (real, unsafe { (*b).forwarded }))
}

/// A tracer's asking (R187), as the host's handler finds it: noted, to be done
/// between two instructions (`asked`). From a handler: nothing is made.
pub fn asking(signal: i32, info: &[u8; 128]) -> bool {
    let word = |at: usize| u32::from_le_bytes(info[at..at + 4].try_into().expect("four"));
    if signal != libc::SIGBUS || word(4) != MAGIC || word(8) as i32 != ASKS {
        return false;
    }
    let what = word(24);
    if what < 32 {
        ASKED.with(|a| a.set(a.get() | 1 << what));
    }
    true
}

/// What a tracer asked of this thread, done (R187). Taken by ATTACH or SEIZE, it
/// is traced from here and says where its block is, unseen; ATTACH stops it then
/// for SIGSTOP, as the kernel's does. INTERRUPT stops it (PTRACE_EVENT_STOP).
pub fn asked(c: &mut Cpu, m: &mut Mem, s: &mut Sys) {
    let asked = ASKED.with(|a| a.replace(0));
    if asked == 0 {
        return;
    }
    if asked & (1 << ASKED_ATTACH | 1 << ASKED_SEIZE) != 0 {
        TRACED.with(|t| t.set(true));
        MODE.with(|m| m.set(CONT));
        stop(c, m, s, ANNOUNCE, 0, &[0; 128], u64::MAX);
    }
    if asked & 1 << ASKED_ATTACH != 0 {
        let mut info = [0u8; 128];
        info[0..4].copy_from_slice(&19u32.to_le_bytes());
        info[16..20].copy_from_slice(&(tracer() as u32).to_le_bytes());
        let (to, said, _) = stop(c, m, s, SIGNAL, 19, &info, u64::MAX);
        let _ = said;
        if to == 19 {
            as_the_kernel(19);
        }
    } else if asked & 1 << ASKED_INTERRUPT != 0 {
        made(c, m, s, EVENT_STOP, 0, u64::MAX);
    }
}

/// Is a tracer's asking waiting to be done (R187)? A call it cut short is started
/// again.
pub fn is_asked() -> bool {
    ASKED.with(|a| a.get()) != 0
}

/// Sends a thread of another process the tracer's asking (R187).
fn ask(tid: i32, what: u32) -> Result<(), u64> {
    let status = std::fs::read_to_string(format!("/proc/{tid}/status")).map_err(|_| libc::ESRCH as u64)?;
    let tgid: i32 = status.lines().find_map(|l| l.strip_prefix("Tgid:")).and_then(|v| v.trim().parse().ok()).ok_or(libc::ESRCH as u64)?;
    let mut si = [0u8; 128];
    si[0..4].copy_from_slice(&(libc::SIGBUS as u32).to_le_bytes());
    si[4..8].copy_from_slice(&MAGIC.to_le_bytes());
    si[8..12].copy_from_slice(&ASKS.to_le_bytes());
    si[16..20].copy_from_slice(&unsafe { libc::getpid() }.to_le_bytes());
    si[24..28].copy_from_slice(&what.to_le_bytes());
    if unsafe { libc::syscall(libc::SYS_rt_tgsigqueueinfo, tgid, tid, libc::SIGBUS, si.as_ptr()) } != 0 {
        return Err(super::errno());
    }
    Ok(())
}

/// ATTACH and SEIZE (R187): the host's SEIZE makes the relation, and the thread
/// is asked to say where its block is (and, by ATTACH, to stop).
fn take(tid: i32, seize: bool, addr: u64, options: u64) -> Result<u64, u64> {
    if seize && (addr != 0 || options & !(0x7f | EXITKILL | 1 << 21) != 0) {
        return Err(libc::EIO as u64);
    }
    let options = if seize { options | SEIZED } else { 0 };
    let host = libc::PTRACE_O_TRACEEXEC as u64 | options & EXITKILL;
    host_ptrace(libc::PTRACE_SEIZE as libc::c_long, tid, 0, host)?;
    tracees().insert(tid, Tracee { options, ..Default::default() });
    if let Err(e) = ask(tid, if seize { ASKED_SEIZE } else { ASKED_ATTACH }) {
        tracees().remove(&tid);
        let _ = host_ptrace(libc::PTRACE_DETACH as libc::c_long, tid, 0, 0);
        return Err(e);
    }
    Ok(0)
}

/// A signal whose action is the default one, seen by the tracer and let be: what
/// the kernel does with it is done by the host's, the signal sent to this thread
/// again so marked that the tracer lets it through.
pub fn as_the_kernel(signal: i32) {
    let mut si = [0u8; 128];
    si[0..4].copy_from_slice(&signal.to_le_bytes());
    si[4..8].copy_from_slice(&MAGIC.to_le_bytes());
    si[8..12].copy_from_slice(&PASS.to_le_bytes());
    si[16..20].copy_from_slice(&unsafe { libc::getpid() }.to_le_bytes());
    unsafe {
        let open = 1u64 << (signal - 1);
        libc::syscall(libc::SYS_rt_sigprocmask, libc::SIG_UNBLOCK, &open as *const u64, 0usize, 8usize);
        libc::syscall(libc::SYS_rt_tgsigqueueinfo, libc::getpid(), libc::gettid(), signal, si.as_ptr());
    }
}

/// A thread about to end by `exit` or `exit_group`: the event of it, if the
/// tracer asked (TRACEEXIT), its message the status the end will be.
pub fn ending(c: &mut Cpu, m: &mut Mem, s: &mut Sys, number: u64, status: u64) {
    if traced() && block().options & 0x40 != 0 {
        made(c, m, s, 6, status as i32, number);
    }
}

/// The parent of `vfork` goes on, its child having started a program or ended:
/// the event of it, if the tracer asked (TRACEVFORKDONE).
pub fn vfork_done(c: &mut Cpu, m: &mut Mem, s: &mut Sys, new: i32) {
    if traced() && block().options & 0x20 != 0 {
        made(c, m, s, 5, new, 58);
    }
}

/// The event of the maker of a new one, as the kernel's: the new one's number is
/// the event's message.
pub fn made(c: &mut Cpu, m: &mut Mem, s: &mut Sys, event: u32, new: i32, number: u64) {
    let b = block();
    b.call[0] = event as u64;
    let mut info = [0u8; 128];
    info[0..4].copy_from_slice(&5u32.to_le_bytes());
    info[8..12].copy_from_slice(&((event as i32) << 8 | 5).to_le_bytes());
    stop(c, m, s, NEW, new as u32, &info, number);
}

/// The places DR7 enables: for each of DR0 to DR3, what it watches (0 its
/// execution, 1 writes, 3 reads and writes) and how many bytes, if enabled.
fn enabled(dr: &[u64; 8]) -> impl Iterator<Item = (usize, u64, u64)> + '_ {
    (0..4).filter(move |i| dr[7] >> (2 * i) & 3 != 0).map(move |i| {
        let rw = dr[7] >> (16 + 4 * i) & 3;
        let len = [1, 2, 8, 4][(dr[7] >> (18 + 4 * i) & 3) as usize];
        (i, rw, len)
    })
}

/// Is a place watched or a breakpoint set by the debug registers? The thread then
/// goes by the interpreter, one instruction at a time, and is looked at after each.
pub fn watching() -> bool {
    traced() && DEBUG_REGS.with(|d| d.get()[7] & 0xff != 0)
}

/// The bytes a watched place holds, as a word.
fn held(m: &Mem, at: u64, len: u64) -> u64 {
    let mut b = [0u8; 8];
    let _ = m.read_bytes(at, &mut b[..len as usize]);
    u64::from_le_bytes(b)
}

/// What each watched place holds now: the thread goes on from here.
fn note_watched(m: &Mem) {
    let dr = DEBUG_REGS.with(|d| d.get());
    let mut w = [0u64; 4];
    for (i, rw, len) in enabled(&dr) {
        if rw != 0 {
            w[i] = held(m, dr[i], len);
        }
    }
    WATCHED.with(|x| x.set(w));
}

/// After an instruction, with the debug registers in use: a place written (its
/// bytes changed: what `watch` asks of a write) stops the thread after the
/// instruction, and a breakpoint stops it before the next one, each as the
/// kernel stops it (SIGTRAP, TRAP_HWBKPT, the register's bit in DR6). After a
/// call, what it wrote is no write of the program's (nor is it on x86-64).
pub fn after_instruction(c: &mut Cpu, m: &mut Mem, s: &mut Sys, call: bool) -> bool {
    let mut dr = DEBUG_REGS.with(|d| d.get());
    let was = WATCHED.with(|x| x.get());
    let mut hit = 0u64;
    for (i, rw, len) in enabled(&dr) {
        match rw {
            0 if c.rip == dr[i] => hit |= 1 << i,
            1 | 3 if !call && held(m, dr[i], len) != was[i] => hit |= 1 << i,
            _ => {}
        }
    }
    if hit != 0 {
        dr[6] |= hit;
        DEBUG_REGS.with(|d| d.set(dr));
        let mut info = [0u8; 128];
        info[0..4].copy_from_slice(&5u32.to_le_bytes());
        info[8..12].copy_from_slice(&4u32.to_le_bytes());
        info[16..24].copy_from_slice(&c.rip.to_le_bytes());
        stop(c, m, s, SIGNAL, 5, &info, u64::MAX);
    }
    note_watched(m);
    hit != 0
}

/// This thread is a child of `vfork`, whose parent waits until it has started a
/// program or ended (R186).
pub fn in_vfork_child() {
    IN_VFORK.with(|v| v.set(true));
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

/// A process made by `fork`: traced only if its tracer says so (R186: by the
/// options that follow a `fork`, with which it stops first).
pub fn forked(follow: Option<u64>) {
    TRACED.with(|t| t.set(false));
    MODE.with(|m| m.set(CONT));
    tracees().clear();
    if let Some(options) = follow {
        begins_followed(options);
    }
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
    b.size = m.size();
    m.sync();
    b.regions = m.regions().as_ptr() as u64;
    b.regions_len = m.regions().len() as u64;
    {
        let p = s.proc();
        b.auxv = p.auxv.as_ptr() as u64;
        b.auxv_len = p.auxv.len() as u64;
    }
    b.program = s.program.as_ptr() as u64;
    b.program_len = s.program.len() as u64;
    b.debug = DEBUG_REGS.with(|d| d.get());
    // In a call cut short, as the kernel shows it: past the SYSCALL instruction,
    // the A register -ERESTARTSYS, the call's number in `orig_rax` (R187).
    let cut = CUT_SHORT.with(|x| x.get()).filter(|_| orig_rax == u64::MAX);
    b.regs = regs_of(c, cut.map_or(orig_rax, |(number, ..)| number));
    if let Some((_, error, _)) = cut {
        b.regs[16] = c.rip.wrapping_add(2);
        b.regs[10] = error.wrapping_neg();
        if error == ERESTART_RESTARTBLOCK && kind != ANNOUNCE {
            super::linux::sleep_seen(m);
        }
    }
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
        // Still in the call cut short, as it was shown: it is started again.
        if let Some((number, error, again)) = cut {
            if b.regs[16] == c.rip && b.regs[10] == error.wrapping_neg() {
                c.rip = c.rip.wrapping_sub(2);
                c.reg[0] = if b.regs[15] == number { again } else { b.regs[15] };
            } else {
                CUT_SHORT.with(|x| x.set(None));
            }
        }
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
    if b.dirty & DEBUG != 0 {
        DEBUG_REGS.with(|d| d.set(b.debug));
    }
    for i in 0..(b.poked as usize).min(16) {
        let [start, end] = b.pokes[i];
        s.change(start & !(crate::mem::PAGE - 1), end.next_multiple_of(crate::mem::PAGE));
    }
    if watching() {
        note_watched(m);
    }
    let b = block();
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
/// the tracer is told where the block is, unseen by the guest. Not by a child of
/// `vfork`, whose tracer waits for it and could not let it go on (R186): it is
/// told at the stop after the child's `execve`.
pub fn trace_me(c: &mut Cpu, m: &mut Mem, s: &mut Sys) -> Result<u64, u64> {
    // A child of `vfork` is traced by the host from its `execve` on (R187): its
    // tracer waits for it until then, and a fault of r64m's own meanwhile (the
    // JIT's, on the CI) stopped it for that tracer, the two waiting for each other.
    if IN_VFORK.with(|v| v.get()) {
        if tracer() != 0 || TRACED_FROM_EXEC.with(|t| t.get()) {
            return Err(libc::EPERM as u64);
        }
        // (Untraced till then: a signal meanwhile is its own, as no tracer could
        // be told of it.)
        TRACED_FROM_EXEC.with(|t| t.set(true));
        return Ok(0);
    }
    if unsafe { libc::syscall(libc::SYS_ptrace, libc::PTRACE_TRACEME, 0, 0, 0) } != 0 {
        return Err(super::errno());
    }
    TRACED.with(|t| t.set(true));
    if !IN_VFORK.with(|v| v.get()) {
        stop(c, m, s, ANNOUNCE, 0, &[0; 128], u64::MAX);
    }
    Ok(0)
}

/// Just before an `execve`: the host's tracing of a child of `vfork` that asked.
/// Whether the program is started traced.
pub fn before_exec() -> bool {
    if TRACED_FROM_EXEC.with(|t| t.replace(false)) {
        return unsafe { libc::syscall(libc::SYS_ptrace, libc::PTRACE_TRACEME, 0, 0, 0) } == 0;
    }
    traced()
}

/// What an `execve` hands on to the r64m it starts of this thread's tracing
/// (R186): the tracer's options, and whether it stops at calls.
pub fn carried() -> String {
    format!("{},{}", block().options, at_calls() as u8)
}

/// A program r64m was started for by a traced `execve`: the stop after it, as the
/// kernel's (SIGTRAP; the A register 0 and the call's number in `orig_rax`). With
/// TRACEEXEC it is an event, after which the call's exit stops if the tracer
/// asked; without, the call's exit is first (R186: strace counts on the order).
pub fn exec_stop(c: &mut Cpu, m: &mut Mem, s: &mut Sys, carried: &str) {
    if tracer() == 0 {
        return;
    }
    TRACED.with(|t| t.set(true));
    let mut parts = carried.split(',');
    let options: u64 = parts.next().and_then(|o| o.parse().ok()).unwrap_or(0);
    let calls = parts.next() == Some("1");
    block().options = options;
    if calls {
        MODE.with(|m| m.set(SYSCALL));
    }
    let mut info = [0u8; 128];
    info[0..4].copy_from_slice(&5u32.to_le_bytes());
    info[16..20].copy_from_slice(&unsafe { libc::getpid() }.to_le_bytes());
    c.reg[0] = 0;
    if options & TRACEEXEC == 0 && calls {
        exit_stop(c, m, s, 59);
        c.reg[0] = 0;
        stop(c, m, s, EXEC, 5, &info, 59);
        return;
    }
    stop(c, m, s, EXEC, 5, &info, 59);
    if at_calls() {
        c.reg[0] = 0;
        exit_stop(c, m, s, 59);
    }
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
    /// How the tracer let it go on while it was held (`held`): for when its r64m
    /// says where its block is.
    pending: Option<(u32, u32)>,
    /// INTERRUPT asked for while it was held: asked of it when its r64m says where
    /// its block is (R190). A tracer's askings go by SIGBUS, of which the kernel
    /// keeps one: sent while SEIZE's was still to be taken, it was lost.
    interrupt: bool,
}

static TRACEES: Mutex<BTreeMap<i32, Tracee>> = Mutex::new(BTreeMap::new());

fn tracees() -> std::sync::MutexGuard<'static, BTreeMap<i32, Tracee>> {
    TRACEES.lock().unwrap_or_else(|e| e.into_inner())
}

/// The list of tracees, held while `fork` copies the process (R190: a thread of
/// a program that forks again and again waited for its children, which takes the
/// list as each ends; a child copied meanwhile found it taken for ever, in
/// `forked`).
pub fn tracees_held() -> impl Drop {
    tracees()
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
    // An event of the host's own: r64m's `execve` of itself, or its making of a
    // thread or process (the guest's are told by the r64m that makes them, R186).
    if status >> 16 != 0 {
        // But a SEIZE of one stopped by a signal stops it so at once, as the
        // kernel's does (strace's start: its child stops itself to be taken).
        if status >> 16 == EVENT_STOP as i32 {
            if is_held(tid) {
                return Some(status);
            }
        }
        let _ = host_ptrace(libc::PTRACE_CONT as libc::c_long, tid, 0, 0);
        return None;
    }
    let mut si = [0u8; 128];
    if host_ptrace(libc::PTRACE_GETSIGINFO as libc::c_long, tid, 0, si.as_mut_ptr() as u64).is_err() {
        // A group-stop, or a child not traced: as it is.
        return Some(status);
    }
    let word = |at: usize| u32::from_le_bytes(si[at..at + 4].try_into().expect("four"));
    // The SIGSTOP the kernel starts a thread or process with that it traced from
    // its start (by the host's options): none of the guest's (R186). Its own first
    // stop, if the guest's tracer follows it, is its r64m's.
    if sig == 19 && word(8) == 0 && word(16) == 0 {
        let _ = host_ptrace(libc::PTRACE_CONT as libc::c_long, tid, 0, 0);
        return None;
    }
    if sig == 5 && word(4) == MAGIC && word(8) as i32 == -1 {
        let block = u64::from_le_bytes(si[24..32].try_into().expect("eight"));
        let kind = read_u32(tid, block, offset_of!(Block, kind)).unwrap_or(0);
        let signo = read_u32(tid, block, offset_of!(Block, signo)).unwrap_or(0);
        let mut all = tracees();
        let t = all.entry(tid).or_default();
        t.block = block;
        if kind == ANNOUNCE {
            // Its later `execve`s are events, which are let go on unseen. The options
            // a SEIZE gave are its block's too (R187).
            let _ = host_ptrace(libc::PTRACE_SETOPTIONS as libc::c_long, tid, 0, libc::PTRACE_O_TRACEEXEC as u64 | t.options & EXITKILL);
            let _ = write_field(tid, block, offset_of!(Block, options), &t.options.to_le_bytes());
            if let Some((mode, signal)) = t.pending.take() {
                let _ = write_field(tid, block, offset_of!(Block, resume), &mode.to_le_bytes());
                let _ = write_field(tid, block, offset_of!(Block, resume_signal), &signal.to_le_bytes());
            }
            let interrupt = std::mem::take(&mut t.interrupt);
            drop(all);
            if interrupt {
                let _ = ask(tid, ASKED_INTERRUPT);
            }
            let _ = host_ptrace(libc::PTRACE_CONT as libc::c_long, tid, 0, 0);
            return None;
        }
        t.stopped = true;
        t.kind = kind;
        let mut new_one = None;
        let stop = match kind {
            EXEC if t.options & TRACEEXEC != 0 => {
                t.message = tid as u64;
                5 | EVENT_EXEC << 8
            }
            NEW => {
                // The new one has the maker's options, as the kernel gives them.
                let event = read_u64(tid, block, offset_of!(Block, call)).unwrap_or(0) as i32;
                t.message = signo as u64;
                if matches!(event as u32, EVENT_FORK | EVENT_VFORK | EVENT_CLONE) {
                    new_one = Some((signo as i32, t.options));
                }
                5 | event << 8
            }
            ENTRY | EXIT => 5 | if t.options & TRACESYSGOOD != 0 { 0x80 } else { 0 },
            SIGNAL => signo as i32,
            _ => 5,
        };
        if let Some((new, options)) = new_one {
            all.entry(new).or_default().options = options;
            // Taken here: it waits for its tracer before its first stop.
            let _ = host_ptrace(libc::PTRACE_SEIZE as libc::c_long, new, 0, libc::PTRACE_O_TRACEEXEC as u64 | options & EXITKILL);
        }
        return Some(stop << 8 | 0x7f);
    }
    // The SIGTRAP the kernel sends a traced process after its `execve`, when the
    // host had no option for it: r64m's own, and dropped.
    let code = word(8) as i32;
    let to_itself = sig == 5 && code == 0 && i32::from_le_bytes(si[16..20].try_into().expect("four")) == tid;
    // A signal to a thread the guest's tracer traces (R186), but a fault of r64m's
    // own and one its r64m has shown the tracer already: carried to its r64m as
    // SIGBUS, whose handler is always r64m's, the signal and its siginfo said in
    // its block; there it is shown to the tracer and delivered, at a place between
    // two instructions. (The host's kernel would act on a signal whose action is
    // the default one, and on SIGSTOP, with no r64m between.)
    let fault = matches!(sig, 4 | 5 | 7 | 8 | 11) && code > 0;
    // (A carrier itself, seen again: the host put it back while the thread had it
    // blocked, and stops for it once more when it is delivered. R187: on the CI
    // it was carried again, the guest shown a SIGBUS; what had SIGBUS blocked
    // there is not known.)
    let passes = word(4) == MAGIC && (code == PASS || code == ASKS || code == FORWARD);
    // One held (R188): shown as it is, as the host's kernel stopped it, before its
    // r64m can be told of it (a SIGCONT to one seized while stopped).
    if !passes && !fault && !to_itself && is_held(tid) {
        return Some(status);
    }
    let block = tracees().get(&tid).map_or(0, |t| t.block);
    if !to_itself && !fault && !passes && block != 0 && write_field(tid, block, offset_of!(Block, forwarded), &si).is_ok() {
        let mut carrier = [0u8; 128];
        carrier[0..4].copy_from_slice(&(libc::SIGBUS as u32).to_le_bytes());
        carrier[4..8].copy_from_slice(&MAGIC.to_le_bytes());
        carrier[8..12].copy_from_slice(&FORWARD.to_le_bytes());
        carrier[24..28].copy_from_slice(&(sig as u32).to_le_bytes());
        if host_ptrace(libc::PTRACE_SETSIGINFO as libc::c_long, tid, 0, carrier.as_ptr() as u64).is_ok() {
            let _ = host_ptrace(libc::PTRACE_CONT as libc::c_long, tid, 0, libc::SIGBUS as u64);
            return None;
        }
    }
    // Else a signal on its way to the tracee's r64m, which delivers it to the
    // guest (and stops there): let it go on with it.
    let _ = host_ptrace(libc::PTRACE_CONT as libc::c_long, tid, 0, if to_itself { 0 } else { sig as u64 });
    None
}

/// Is it held: taken by SEIZE, and its r64m has not yet said where its block is
/// (R187)? The host's kernel's ptrace is the guest's then.
fn is_held(tid: i32) -> bool {
    tracees().get(&tid).is_some_and(|t| t.block == 0 && t.options & SEIZED != 0)
}

/// A tracee is gone.
pub fn gone(tid: i32) {
    tracees().remove(&tid);
}

/// Is the process (or thread) one this one traces for the guest?
pub fn is_tracee(tid: i32) -> bool {
    let all = tracees();
    all.contains_key(&tid) || all.keys().any(|&t| std::path::Path::new(&format!("/proc/{tid}/task/{t}")).exists())
}

/// A tracee's guest's memory as its r64m has it at its last stop (R186): where it
/// begins in the host's process, how much there is and what is mapped.
pub struct Memory {
    pub base: u64,
    pub size: u64,
    regions: Vec<crate::mem::Region>,
}

impl Memory {
    pub fn mapped_in(&self, start: u64, end: u64) -> bool {
        self.regions.iter().any(|r| r.start < end && start < r.end)
    }
}

/// The tracee (a thread of it) whose block says the process's memory.
fn some_stopped(pid: i32) -> Option<(i32, u64)> {
    let all = tracees();
    if let Some(t) = all.get(&pid).filter(|t| t.stopped) {
        return Some((pid, t.block));
    }
    all.iter().find(|(tid, t)| t.stopped && std::path::Path::new(&format!("/proc/{pid}/task/{tid}")).exists()).map(|(tid, t)| (*tid, t.block))
}

pub fn memory_of(pid: i32) -> Option<Memory> {
    let (tid, block) = some_stopped(pid)?;
    let base = read_u64(tid, block, offset_of!(Block, base)).ok()?;
    let size = read_u64(tid, block, offset_of!(Block, size)).ok()?;
    let list = read_u64(tid, block, offset_of!(Block, regions)).ok()?;
    let len = read_u64(tid, block, offset_of!(Block, regions_len)).ok()?;
    let one = std::mem::size_of::<crate::mem::Region>();
    let mut bytes = vec![0u8; one * len.min(1 << 16) as usize];
    across(tid, list, &mut bytes, false).ok()?;
    let regions = bytes.chunks(one).map(|r| unsafe { std::ptr::read_unaligned(r.as_ptr() as *const crate::mem::Region) }).collect();
    Some(Memory { base, size, regions })
}

/// The tracer wrote `[start, end)` of a tracee's memory: it forgets what it made of
/// the place when it goes on. Past sixteen places, one from the least to the most.
fn note_poke(tid: i32, block: u64, start: u64, end: u64) -> Result<(), u64> {
    let n = read_u32(tid, block, offset_of!(Block, poked))?;
    if n < 16 {
        write_field(tid, block, offset_of!(Block, pokes) + 16 * n as usize, &[start.to_le_bytes(), end.to_le_bytes()].concat())?;
        write_field(tid, block, offset_of!(Block, poked), &(n + 1).to_le_bytes())
    } else {
        let mut b = [0u8; 16];
        read_field(tid, block, offset_of!(Block, pokes) + 15 * 16, &mut b)?;
        let least = u64::from_le_bytes(b[..8].try_into().expect("eight")).min(start);
        let most = u64::from_le_bytes(b[8..].try_into().expect("eight")).max(end);
        write_field(tid, block, offset_of!(Block, pokes) + 15 * 16, &[least.to_le_bytes(), most.to_le_bytes()].concat())
    }
}

/// Bytes of a stopped tracee's r64m whose place and length its block says.
fn said_by_block(pid: i32, at: usize, len: usize) -> Option<Vec<u8>> {
    let (tid, block) = some_stopped(pid)?;
    let from = read_u64(tid, block, at).ok()?;
    let n = read_u64(tid, block, len).ok()?.min(1 << 20) as usize;
    let mut bytes = vec![0u8; n];
    across(tid, from, &mut bytes, false).ok()?;
    Some(bytes)
}

/// A tracee's guest's auxiliary vector.
pub fn auxv_of(pid: i32) -> Option<Vec<u8>> {
    said_by_block(pid, offset_of!(Block, auxv), offset_of!(Block, auxv_len))
}

/// The path of a tracee's guest's program.
pub fn program_of(pid: i32) -> Option<Vec<u8>> {
    said_by_block(pid, offset_of!(Block, program), offset_of!(Block, program_len))
}

/// Of /proc/PID/mem written by the tracer.
pub fn poked(pid: i32, start: u64, end: u64) {
    if let Some((tid, block)) = some_stopped(pid) {
        let _ = note_poke(tid, block, start, end);
    }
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
        // ATTACH and SEIZE (R187); the rest as the kernel says of one not traced.
        return match req {
            16 => take(tid, false, 0, 0),
            0x4206 => take(tid, true, addr, data),
            _ => Err(ESRCH),
        };
    };
    // Taken already.
    if matches!(req, 16 | 0x4206) {
        return Err(libc::EPERM as u64);
    }
    // INTERRUPT (R187): it stops where it is, between two instructions. Held,
    // when its r64m says where its block is (R190).
    if req == 0x4207 {
        if is_held(tid) {
            if let Some(t) = tracees().get_mut(&tid) {
                t.interrupt = true;
            }
            return Ok(0);
        }
        return ask(tid, ASKED_INTERRUPT).map(|()| 0);
    }
    // Held (R187, R188): the host's requests, the way it is to go on kept for
    // when its block is known.
    if is_held(tid) {
        match req {
            // LISTEN: the thread stays stopped for the signal until a SIGCONT,
            // which the host's kernel stops it for again (strace waits so).
            0x4208 => return host_ptrace(0x4208, tid, 0, 0),
            // GETSIGINFO: the host's says what the guest's would.
            0x4202 => {
                let mut si = [0u8; 128];
                host_ptrace(libc::PTRACE_GETSIGINFO as libc::c_long, tid, 0, si.as_mut_ptr() as u64)?;
                m.write_bytes(data, &si).map_err(|_| EFAULT)?;
                return Ok(0);
            }
            _ => {}
        }
        let mode = match req {
            7 => CONT,
            24 => SYSCALL,
            9 => SINGLESTEP,
            _ => return Err(ESRCH),
        };
        if data > 64 {
            return Err(EIO);
        }
        // The signal, one its r64m was stopped for by the host, goes on to it.
        host_ptrace(libc::PTRACE_CONT as libc::c_long, tid, 0, data)?;
        if let Some(t) = tracees().get_mut(&tid) {
            t.pending = Some((mode, 0));
        }
        return Ok(0);
    }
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
        // PEEKUSER: a word of `struct user` by its offset; the debug registers at
        // 848 (`u_debugreg`).
        3 => {
            stopped(&t)?;
            if addr % 8 != 0 || addr >= 912 {
                return Err(EIO);
            }
            let word = match addr {
                0..216 => regs()?[addr as usize / 8],
                848.. => read_u64(tid, block, offset_of!(Block, debug) + (addr as usize - 848))?,
                _ => 0,
            };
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
            note_poke(tid, block, addr, addr + 8)?;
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
            } else if addr >= 848 {
                // The debug registers (R186), as the kernel takes them: DR4 and
                // DR5 are none; an address past the user's half is refused; in
                // DR7 a breakpoint of more than a byte, or of I/O, is.
                let n = (addr - 848) / 8;
                let fine = match n {
                    0..4 => data < 0x7fff_ffff_f000 - 7,
                    4 | 5 => false,
                    6 => true,
                    _ => (0..4).all(|i| {
                        let (rw, len) = (data >> (16 + 4 * i) & 3, data >> (18 + 4 * i) & 3);
                        data >> (2 * i) & 3 == 0 || (rw != 2 && (rw != 0 || len == 0))
                    }),
                };
                if !fine {
                    return Err(EIO);
                }
                write_field(tid, block, offset_of!(Block, debug) + 8 * n as usize, &data.to_le_bytes())?;
                mark_dirty(tid, block, DEBUG)?;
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
            let data = data | t.options & SEIZED;
            if let Some(t) = tracees().get_mut(&tid) {
                t.options = data;
            }
            // The host's: its `execve`s. The threads and processes it makes that the
            // guest's tracer follows are taken by the tracer when it is told of them
            // (`classify`), not by the host's options: a thread the host traced from
            // its start would wait, stopped, for a tracer waiting for another (R187).
            let host = libc::PTRACE_O_TRACEEXEC as u64 | data & EXITKILL;
            host_ptrace(libc::PTRACE_SETOPTIONS as libc::c_long, tid, 0, host)?;
            write_field(tid, block, offset_of!(Block, options), &data.to_le_bytes())?;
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
