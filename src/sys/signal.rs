//! Signals delivered to the guest's handlers (ADR 0019, point 2). For a Linux host.
//!
//! The kernel does what is a kernel's: it chooses the thread, it holds a signal back
//! while the thread blocks it, it cuts a waiting call short. r64m gives the host's
//! signal a handler of its own that only notes it for the thread it arrived on and
//! sets a word that every block looks at. Between blocks and between the
//! interpreter's instructions the guest's handler is then entered as Linux enters one
//! on x86-64: a frame on the guest's stack with what the signal was and every
//! register, floating point's too, and the guest's restorer as the address to return
//! to. `rt_sigreturn` puts the registers back from the frame.

use super::{block_on_host, Sys, EFAULT};
use crate::cpu::{self, Cpu, Stop, RAX, RDI, RDX, RSI, RSP};
use crate::mem::{Access, Mem};
use std::cell::{Cell, UnsafeCell};
use std::sync::atomic::{AtomicU64, Ordering};

const SA_ONSTACK: u64 = 0x0800_0000;
const SA_RESTART: u64 = 0x1000_0000;
const SA_NODEFER: u64 = 0x4000_0000;
const SA_RESETHAND: u64 = 0x8000_0000;
/// The flags a handler may change by what it leaves in its frame: the six of
/// arithmetic and the direction.
const FLAGS_OF_THE_PROGRAM: u64 = 0xcd5;

/// What has arrived for one thread and waits to be delivered: a bit for each signal,
/// what the kernel said of each, and where the thread's "look" word is.
struct Waiting {
    pending: AtomicU64,
    info: UnsafeCell<[[u8; 128]; 65]>,
    kick: Cell<*mut u32>,
}

thread_local! {
    static WAITING: Waiting = const {
        Waiting { pending: AtomicU64::new(0), info: UnsafeCell::new([[0; 128]; 65]), kick: Cell::new(std::ptr::null_mut()) }
    };
}

/// A call of the host's kernel that is not made if a signal has been noted for the
/// thread: the thread's word is looked at and the call entered in one stretch of
/// code, and the handler, finding the thread in that stretch with the call not yet
/// entered, sends it on to the ending that answers "not made" (`NOT_MADE`). So a
/// signal that comes after r64m's own look and before the kernel has the call is not
/// slept through: on Linux a signal that is there before a call waits is taken
/// first (R066: a thread that had just said it was ready and went to wait for a
/// semaphore was sent a signal in that moment, and waited for ever).
///
/// `word` is the thread's "look" word; `a` the call's six arguments.
#[unsafe(naked)]
pub unsafe extern "C" fn call_unless_noted(word: *const u32, number: u64, a: *const [u64; 6]) -> i64 {
    core::arch::naked_asm!(
        "mov x9, x0",
        "mov x8, x1",
        "mov x10, x2",
        "ldp x0, x1, [x10]",
        "ldp x2, x3, [x10, #16]",
        "ldp x4, x5, [x10, #32]",
        // The stretch: from here to the call itself.
        "ldr w11, [x9]",
        "cbnz w11, 2f",
        "svc #0",
        "ret",
        "2: mov x0, #-0x8000000000000000",
        "ret",
    )
}

/// What `call_unless_noted` answers when it did not make the call.
pub const NOT_MADE: i64 = i64::MIN;

/// Where the stretch begins and where the call is, from the routine's start, and
/// where its other ending is.
const STRETCH: std::ops::RangeInclusive<usize> = 24..=32;
const OTHER_ENDING: usize = 40;

/// The thread's "look" word, or a word that is always nothing before the thread
/// has one.
pub fn look_word() -> *const u32 {
    static NOTHING: u32 = 0;
    WAITING.with(|w| if w.kick.get().is_null() { &NOTHING as *const u32 } else { w.kick.get() as *const u32 })
}

/// The host's handler: the signal is noted for this thread, and its blocks are told
/// to leave. Nothing else is done here.
pub(crate) extern "C" fn arrived(signal: libc::c_int, info: *mut libc::siginfo_t, context: *mut libc::c_void) {
    // A thread that was running generated code, or was about to, is told by the top
    // bit of its count of instructions, which its blocks test (R039).
    let registers = unsafe { &mut (*(context as *mut libc::ucontext_t)).uc_mcontext };
    // And by its table of blocks, which becomes the one with every place empty
    // (R224): a block that ends in a return or a jump through an operand has no
    // test, and goes out to r64m by its lookup's miss.
    if crate::jit::runs_blocks(registers.pc as usize) {
        registers.regs[27] |= 1 << 63;
        let none = unsafe { ((registers.regs[19] as *const u8).add(std::mem::offset_of!(Cpu, no_table)) as *const u64).read() };
        if none != 0 {
            registers.regs[28] = none;
        }
    }
    // About to make a call that waits, and not yet in it: the call is not made.
    let routine = call_unless_noted as *const () as usize;
    if STRETCH.contains(&(registers.pc as usize).wrapping_sub(routine)) {
        registers.pc = (routine + OTHER_ENDING) as u64;
    }
    // A real-time signal is kept blocked on the host from here until r64m has taken
    // it (`sys::block_on_host`), that the host's kernel keeps the next of the same
    // in its queue: r64m notes one of each (R154: three sent, one delivered).
    if (32..=64).contains(&signal) {
        unsafe { *(&mut (*(context as *mut libc::ucontext_t)).uc_sigmask as *mut libc::sigset_t as *mut u64) |= 1 << (signal - 1) };
    }
    // A signal its tracer's r64m carried here (R186): the one it carries.
    #[cfg(target_os = "linux")]
    if !info.is_null() {
        // Or a tracer's asking (R187): done between two instructions.
        if super::trace::asking(signal, unsafe { &*(info as *const [u8; 128]) }) {
            WAITING.with(|w| {
                let kick = w.kick.get();
                if !kick.is_null() {
                    unsafe { kick.write_volatile(1) };
                }
            });
            return;
        }
        let carried = super::trace::forwarded(signal, unsafe { &*(info as *const [u8; 128]) });
        if let Some((real, said)) = carried {
            WAITING.with(|w| {
                unsafe { (*w.info.get())[real] = said };
                w.pending.fetch_or(1 << (real - 1), Ordering::AcqRel);
                let kick = w.kick.get();
                if !kick.is_null() {
                    unsafe { kick.write_volatile(1) };
                }
            });
            return;
        }
    }
    WAITING.with(|w| {
        if (1..=64).contains(&signal) {
            if !info.is_null() {
                unsafe { std::ptr::copy_nonoverlapping(info as *const u8, (*w.info.get())[signal as usize].as_mut_ptr(), 128) };
            }
            w.pending.fetch_or(1 << (signal - 1), Ordering::AcqRel);
        }
        let kick = w.kick.get();
        if !kick.is_null() {
            unsafe { kick.write_volatile(1) };
        }
    });
}

/// From now this thread's signals set `c.kick`: the `Cpu` must stay where it is for
/// as long as the thread runs the guest.
pub fn attend(c: &mut Cpu) {
    WAITING.with(|w| {
        w.kick.set(&mut c.kick);
        if w.pending.load(Ordering::Acquire) != 0 {
            c.kick = 1;
        }
    });
}

/// The guest gave `signal` a handler (or took it away): the host's signal gets
/// r64m's, or is ignored or left to the kernel as the guest asked. Not the two a
/// fault in generated code arrives by: those are r64m's, and the guest's handlers for
/// them are entered for the guest's own faults (`fault`).
pub fn disposition(signal: u64, handler: u64) {
    if signal == libc::SIGSEGV as u64 || signal == libc::SIGBUS as u64 {
        return;
    }
    // No restart by the kernel: a call cut short comes back, the handler is
    // entered, and r64m starts the call again if the guest asked for that
    // (`restarts`). While r64m's handler runs nothing else arrives.
    let (handler, flags, mask) = match handler {
        0 => (libc::SIG_DFL, 0, 0),
        1 => (libc::SIG_IGN, 0, 0),
        _ => (arrived as *const () as usize, libc::SA_SIGINFO as u64, !0u64),
    };
    host_action(signal, handler, flags, mask);
}

/// The host's kernel asked directly, not through the C library r64m is built with:
/// that library keeps the signals 32 to 34 for itself (its own cancelling of threads
/// and its timers) and refuses to give them handlers or to block them. They are the
/// guest's C library's for the same uses, and r64m uses none of them (R065: a thread
/// cancelled by `pthread_cancel` ended the whole process, by signal 33 with musl
/// and 32 with glibc, which had no handler on the host).
///
/// What the kernel takes for a handler on arm64: the handler, the flags, a restorer
/// (none: the kernel's own is used), the signals blocked while it runs.
pub fn host_action(signal: u64, handler: usize, flags: u64, mask: u64) {
    let act: [u64; 4] = [handler as u64, flags, 0, mask];
    unsafe { libc::syscall(libc::SYS_rt_sigaction, signal, act.as_ptr(), 0usize, 8usize) };
}

/// The thread's set of blocked signals, by the kernel's own call: `how` as
/// `sigprocmask` has it, a bit for each signal (its number less one).
pub fn host_mask(how: i32, mask: u64) {
    unsafe { libc::syscall(libc::SYS_rt_sigprocmask, how, &mask as *const u64, 0usize, 8usize) };
}

/// One of the signals in `set` that has been noted for this thread and not yet
/// delivered, taken: its number and what the kernel said of it. For
/// `rt_sigtimedwait`, which takes a signal without a handler being entered.
pub fn take_noted(set: u64) -> Option<(u64, [u8; 128])> {
    WAITING.with(|w| {
        let pending = w.pending.load(Ordering::Acquire) & set;
        if pending == 0 {
            return None;
        }
        let signal = pending.trailing_zeros() as u64 + 1;
        w.pending.fetch_and(!(1 << (signal - 1)), Ordering::AcqRel);
        Some((signal, unsafe { (*w.info.get())[signal as usize] }))
    })
}

/// Is a call a signal cut short to be started again? If a handler is to be
/// entered, as it asked (SA_RESTART); if none is, as the kernel starts it again
/// for a signal that stops the thread or is ignored (R186: a traced thread's
/// signals arrive by r64m's handler, whatever the guest's action, and a read
/// cut short by a debugger's SIGSTOP came back EINTR).
pub fn restarts(s: &Sys) -> bool {
    let pending = WAITING.with(|w| w.pending.load(Ordering::Acquire));
    let actions = s.proc().actions;
    let handled: Vec<usize> = (1..=64).filter(|&signal| pending >> (signal - 1) & 1 != 0 && actions[signal][0] > 1).collect();
    if handled.is_empty() {
        return super::trace::traced() || super::trace::is_asked();
    }
    handled.iter().any(|&signal| actions[signal][1] & SA_RESTART != 0)
}

/// The same for a call that is started again only if no handler is to be entered.
pub fn restarts_unhandled(s: &Sys) -> bool {
    let pending = WAITING.with(|w| w.pending.load(Ordering::Acquire));
    let actions = s.proc().actions;
    (1..=64).all(|signal| pending >> (signal - 1) & 1 == 0 || actions[signal][0] <= 1) && (super::trace::traced() || super::trace::is_asked())
}

/// What a sleep cut short is to the guest (R189).
pub enum Cut {
    /// A handler is to be entered: the sleep ends, EINTR.
    Handler,
    /// The thread is to stop for its tracer (seen), or its tracer takes it
    /// unseen (SEIZE): the sleep is started again after.
    Stop(bool),
    /// None of the guest's: a signal of r64m's own.
    Nothing,
}

/// What a sleep a signal cut short is to the guest (R189).
pub fn after_cut(s: &Sys) -> Cut {
    let pending = WAITING.with(|w| w.pending.load(Ordering::Acquire));
    let actions = s.proc().actions;
    if (1..=64).any(|signal| pending >> (signal - 1) & 1 != 0 && actions[signal][0] > 1) {
        return Cut::Handler;
    }
    if super::trace::traced() && pending & !s.blocked != 0 || super::trace::asks_a_stop() {
        return Cut::Stop(true);
    }
    if super::trace::is_asked() {
        return Cut::Stop(false);
    }
    Cut::Nothing
}

/// The signals noted for this thread and not yet delivered.
pub fn noted() -> u64 {
    WAITING.with(|w| w.pending.load(Ordering::Acquire))
}

/// Sets the look word again if something waits that is no longer blocked: after the
/// set of blocked signals has changed.
pub fn look_again(c: &mut Cpu, s: &Sys) {
    if WAITING.with(|w| w.pending.load(Ordering::Acquire)) & !s.blocked != 0 {
        unsafe { (&mut c.kick as *mut u32).write_volatile(1) };
    }
}

/// Enters the guest's handlers for what waits. To be called between instructions,
/// with the flags worked out. False if a frame could not be written: the guest's
/// stack is not there, which ends it.
pub fn deliver(c: &mut Cpu, m: &mut Mem, s: &mut Sys) -> bool {
    deliver_with(c, m, s, None)
}

/// The same, just after a call that waited with another set of blocked signals for
/// its duration (`rt_sigsuspend`, `ppoll`, `pselect6`, `epoll_pwait`): what arrived
/// meanwhile is delivered by that set, and the first handler's frame holds the set
/// the thread had before, which `rt_sigreturn` puts back: as the kernel does it. A
/// program that keeps a signal blocked but for such a call is counting on this.
pub fn deliver_after_wait(c: &mut Cpu, m: &mut Mem, s: &mut Sys, during: u64) -> bool {
    deliver_with(c, m, s, Some(during & !(1 << 8 | 1 << 18)))
}

fn deliver_with(c: &mut Cpu, m: &mut Mem, s: &mut Sys, during: Option<u64>) -> bool {
    unsafe { (&mut c.kick as *mut u32).write_volatile(0) };
    // What a tracer asked of the thread first (R187).
    super::trace::asked(c, m, s);
    let waiting = WAITING.with(|w| w.pending.swap(0, Ordering::AcqRel));
    // The set to put back after the first handler; then each saves what it finds.
    let mut before = during.map(|set| std::mem::replace(&mut s.blocked, set));
    for signal in 1..=64usize {
        if waiting >> (signal - 1) & 1 == 0 {
            continue;
        }
        // Blocked (by the thread, or by a handler just entered for another): it waits.
        if s.blocked >> (signal - 1) & 1 != 0 {
            WAITING.with(|w| w.pending.fetch_or(1 << (signal - 1), Ordering::AcqRel));
            continue;
        }
        let action = s.proc().actions[signal];
        // (A traced thread's tracer sees every signal, whatever its action, R186.)
        if action[0] <= 1 && !super::trace::traced() {
            // SIGBUS and SIGSEGV sent, not faults (R176): the host's are r64m's
            // own, so their default, the end of the process, is r64m's to make.
            if action[0] == 0 && matches!(signal, 7 | 11) {
                super::process_ends(m, s);
                die_of(signal as i32);
            }
            continue;
        }
        let info = WAITING.with(|w| unsafe { (*w.info.get())[signal] });
        // A tracer sees it first (R140).
        let Some((to, info)) = told(c, m, s, signal as u64, &info) else { continue };
        let (signal, action) = (to as usize, s.proc().actions[to as usize]);
        // SIGCHLD of a child stopped or gone on, to a handler that said SA_NOCLDSTOP:
        // none (R154). (CLD_TRAPPED 4, CLD_STOPPED 5, CLD_CONTINUED 6.)
        if signal == 17 && action[1] & 1 != 0 && matches!(u32::from_le_bytes(info[8..12].try_into().unwrap()), 4..=6) {
            continue;
        }
        if action[0] <= 1 {
            // Made one whose action is the default: the end of the process, for
            // those whose default that is; and for a traced thread a stop (R186),
            // the host's kernel's.
            if action[0] == 0 && !matches!(signal, 17..=23 | 28) {
                super::process_ends(m, s);
                die_of(signal as i32);
            }
            #[cfg(target_os = "linux")]
            if action[0] == 0 && matches!(signal, 19..=22) && super::trace::traced() {
                super::trace::as_the_kernel(signal as i32);
            }
            continue;
        }
        let saved = before.take().unwrap_or(s.blocked);
        // A handler is entered: the thread is no longer in the call it cut short.
        super::trace::gone_on();
        if !enter(c, m, s, signal as u64, &info, action, [0; 3], saved) {
            return false;
        }
    }
    // No handler was entered: the thread's own set again.
    if let Some(old) = before {
        s.blocked = old;
    }
    // The host's set as the guest's, but for real-time signals still noted: those
    // taken are let in on the host again (R154).
    block_on_host(s.blocked);
    look_again(c, s);
    true
}

/// The size of the XSAVE area of a machine with AVX and no more, and the two marks
/// the kernel puts in a frame that holds one ("FPXS", "FPXE").
const XSTATE: u64 = 832;
const MARK_BEFORE: u32 = 0x4650_5853;
const MARK_AFTER: u32 = 0x4650_5845;

/// The frame, and the handler's first instruction. `trap` is what a fault adds to
/// the saved registers: its kind, its error code and the address.
#[allow(clippy::too_many_arguments)]
fn enter(c: &mut Cpu, m: &mut Mem, s: &mut Sys, signal: u64, info: &[u8; 128], action: [u64; 4], trap: [u64; 3], saved_blocked: u64) -> bool {
    let [handler, flags, restorer, mask] = action;
    let (alt_sp, alt_size) = s.alt_stack;
    let on_alt = alt_size != 0 && c.reg[RSP].wrapping_sub(alt_sp) < alt_size;
    let mut sp = if flags & SA_ONSTACK != 0 && alt_size != 0 && !on_alt {
        alt_sp + alt_size
    } else {
        // Past what the function interrupted may keep under its stack pointer.
        c.reg[RSP].wrapping_sub(128)
    };
    // Floating point's state on a line of 64, as the kernel of a machine with AVX
    // lays it out (hal's frame, R115): FXSAVE's 512 bytes; a header of 64 whose
    // first word says which parts are in use (the x87 and SSE always said to be);
    // the sixteen upper halves; and a mark after them. In the bytes of FXSAVE's
    // area that no instruction writes, from 464: a mark, the size of all of this,
    // the parts there are, and the size without the last mark.
    sp = sp.wrapping_sub(XSTATE + 4) & !63;
    let fp = sp;
    let mut image = [0u8; XSTATE as usize + 4];
    image[..416].copy_from_slice(&cpu::fx_image(c));
    image[464..468].copy_from_slice(&MARK_BEFORE.to_le_bytes());
    image[468..472].copy_from_slice(&(XSTATE as u32 + 4).to_le_bytes());
    image[472..480].copy_from_slice(&7u64.to_le_bytes());
    image[480..484].copy_from_slice(&(XSTATE as u32).to_le_bytes());
    let in_use = (c.in_use | (c.in_use & 4) >> 1 | 3) as u64;
    image[512..520].copy_from_slice(&in_use.to_le_bytes());
    for (i, word) in c.ymm.iter().enumerate() {
        image[576 + 8 * i..584 + 8 * i].copy_from_slice(&word.to_le_bytes());
    }
    image[XSTATE as usize..].copy_from_slice(&MARK_AFTER.to_le_bytes());
    // The return address, the context (304 bytes), what the signal was (128).
    sp = (sp.wrapping_sub(8 + 304 + 128) & !15).wrapping_sub(8);
    let (context, about) = (sp + 8, sp + 8 + 304);
    let mut frame = [0u64; 39];
    frame[0] = restorer;
    // The context: flags (floating point's area is the long one; SS is kept in the
    // frame and looked at on the way back), link, the alternate stack (where, its
    // state, its size).
    frame[1] = 7;
    frame[3] = alt_sp;
    frame[4] = if alt_size == 0 { 2 } else { on_alt as u64 };
    frame[5] = alt_size;
    // The registers, in the kernel's order.
    let r = &c.reg;
    let saved = [r[8], r[9], r[10], r[11], r[12], r[13], r[14], r[15], r[7], r[6], r[5], r[3], r[2], r[0], r[1], r[4], c.rip, c.rflags];
    frame[6..24].copy_from_slice(&saved);
    // The segments (CS for 64-bit code, SS), the fault's error code and kind, the
    // set of blocked signals as it was (twice: the old place and the new), the
    // fault's address, and where floating point's state is.
    frame[24] = 0x33 | 0x2b << 48;
    frame[25] = trap[1];
    frame[26] = trap[0];
    frame[27] = saved_blocked;
    frame[28] = trap[2];
    frame[29] = fp;
    frame[38] = saved_blocked;
    let mut bytes = [0u8; 39 * 8];
    for (i, word) in frame.iter().enumerate() {
        bytes[8 * i..8 * i + 8].copy_from_slice(&word.to_le_bytes());
    }
    if m.write_bytes(fp, &image).is_err() || m.write_bytes(sp, &bytes).is_err() || m.write_bytes(about, info).is_err() {
        return false;
    }
    // The handler begins with floating point's state as a new program has it: the
    // kernel keeps what was there in the frame and clears the registers (every XMM
    // register is zero at a handler's first instruction on hal, R119).
    c.floats_as_new();
    c.reg[RDI] = signal;
    c.reg[RSI] = about;
    c.reg[RDX] = context;
    c.reg[RAX] = 0;
    c.reg[RSP] = sp;
    c.rip = handler;
    c.rflags &= !(cpu::DF | 0x100);
    // While it runs: what it asked to have blocked, and itself unless it said not.
    s.blocked |= mask | if flags & SA_NODEFER == 0 { 1 << (signal - 1) } else { 0 };
    s.blocked &= !(1 << 8 | 1 << 18);
    block_on_host(s.blocked);
    if flags & SA_RESETHAND != 0 {
        s.proc().actions[signal as usize][0] = 0;
        disposition(signal, 0);
    }
    true
}

/// `rt_sigreturn`: the registers, the flags, floating point's state and the set of
/// blocked signals as the frame at the stack pointer has them (a handler may have
/// changed them there).
pub fn sigreturn(c: &mut Cpu, m: &mut Mem, s: &mut Sys) -> Result<(), u64> {
    let context = c.reg[RSP];
    let word = |i: u64| m.read_u64(context + 8 * i).map_err(|_| EFAULT);
    let mut saved = [0u64; 18];
    for (i, w) in saved.iter_mut().enumerate() {
        *w = word(5 + i as u64)?;
    }
    let (fp, blocked) = (word(28)?, word(37)?);
    let mut image = [0u8; 416];
    if fp != 0 {
        m.read_bytes(fp, &mut image).map_err(|_| EFAULT)?;
        cpu::fx_take(c, &image);
        c.in_use |= 3;
        // The upper halves, if the frame is the long one (the mark in FXSAVE's area
        // and the mark after): those of the frame where the header says they are
        // in use, else as a new program has them.
        let mut long = [0u8; XSTATE as usize + 4];
        if m.read_bytes(fp, &mut long).is_ok() && long[464..468] == MARK_BEFORE.to_le_bytes() && long[XSTATE as usize..] == MARK_AFTER.to_le_bytes() {
            let kept = long[512] & 4 != 0;
            for (i, word) in c.ymm.iter_mut().enumerate() {
                *word = if kept { u64::from_le_bytes(long[576 + 8 * i..584 + 8 * i].try_into().unwrap()) } else { 0 };
            }
            c.in_use = c.in_use & !4 | long[512] & 4;
        }
    }
    let order = [8, 9, 10, 11, 12, 13, 14, 15, 7, 6, 5, 3, 2, 0, 1, 4];
    for (i, reg) in order.into_iter().enumerate() {
        c.reg[reg] = saved[i];
    }
    c.rip = saved[16];
    c.rflags = c.rflags & !FLAGS_OF_THE_PROGRAM | saved[17] & FLAGS_OF_THE_PROGRAM;
    s.blocked = blocked & !(1 << 8 | 1 << 18);
    block_on_host(s.blocked);
    look_again(c, s);
    Ok(())
}

/// A fault of the guest's own: the signal x86-64 Linux makes of it, for the guest's
/// handler if it has one that may be entered; else the process ends as that signal
/// ends one. `None` for what is not the guest's fault but r64m's lack.
pub fn fault(c: &mut Cpu, m: &mut Mem, s: &mut Sys, stop: &Stop) -> Option<bool> {
    // (the signal, its code, the address, the kind of trap, the trap's error code)
    let (signal, code, addr, trap, error) = match stop {
        // An address that is not canonical (bits 63 to 47 not all the same) is no
        // page's: the CPU's general protection, which the kernel says as SI_KERNEL
        // with no address (R142).
        Stop::Fault(f) if ((f.addr as i64) << 16 >> 16) as u64 != f.addr => (libc::SIGSEGV as u64, 0x80, 0, 13, 0),
        // A page that may be had with nothing there (R151): SIGBUS, BUS_ADRERR.
        Stop::Fault(f) if f.bus => (libc::SIGBUS as u64, 2, f.addr, 14, 4 | (f.access == Access::Write) as u64 * 2 | 1),
        Stop::Fault(f) => {
            // Where nothing is mapped, SEGV_MAPERR; where something is and the access
            // is not allowed, PROT_NONE too, SEGV_ACCERR (R142: PROT_NONE was said
            // to be MAPERR). The trap's error code: a page that may be read is
            // present; a write; from a program.
            let regions = m.regions();
            let mapped = regions.get(regions.partition_point(|r| r.end <= f.addr)).is_some_and(|r| r.start <= f.addr);
            let present = m.check(f.addr, 1, Access::Read).is_ok();
            (libc::SIGSEGV as u64, if mapped { 2 } else { 1 }, f.addr, 14, 4 | (f.access == Access::Write) as u64 * 2 | present as u64)
        }
        Stop::Divide => (libc::SIGFPE as u64, 1, c.rip, 0, 0),
        // SIMD's floating-point exception (R164): trap 19, at the instruction.
        Stop::Simd(code) => (libc::SIGFPE as u64, *code as u64, c.rip, 19, 0),
        // The x87's floating-point error (R166): trap 16, at the instruction that
        // waited.
        Stop::X87(code) => (libc::SIGFPE as u64, *code as u64, c.rip, 16, 0),
        Stop::Undefined => (libc::SIGILL as u64, 2, c.rip, 6, 0),
        Stop::Protection => (libc::SIGSEGV as u64, 0x80, 0, 13, 0),
        // SIGTRAP, from the kernel (SI_KERNEL), of a breakpoint.
        Stop::Breakpoint => (libc::SIGTRAP as u64, 0x80, 0, 3, 0),
        Stop::NotWritten(_) | Stop::Again => return None,
    };
    let mut info = [0u8; 128];
    info[0..4].copy_from_slice(&(signal as u32).to_le_bytes());
    info[8..12].copy_from_slice(&(code as u32).to_le_bytes());
    info[16..24].copy_from_slice(&addr.to_le_bytes());
    // A tracer sees it first (R140): it may keep it back, or make it another.
    let (signal, info) = match told(c, m, s, signal, &info) {
        Some(it) => it,
        None => return Some(true),
    };
    let action = s.proc().actions[signal as usize];
    if action[0] > 1 && s.blocked >> (signal - 1) & 1 == 0 {
        let cr2 = if trap == 14 { addr } else { 0 };
        let blocked = s.blocked;
        if enter(c, m, s, signal, &info, action, [trap, error, cr2], blocked) {
            return Some(true);
        }
    }
    Some(false)
}

/// A filter of calls answered TRAP (R139): SIGSYS, as the kernel forces it, with
/// what it says of the call: which (and of which architecture), from where, and the
/// filter's datum. For the guest's handler if it has one and has not blocked the
/// signal; `false` if it has not, and then the process is to end by the signal.
pub fn seccomp_trap(c: &mut Cpu, m: &mut Mem, s: &mut Sys, number: u64, datum: u32) -> bool {
    let signal = libc::SIGSYS as u64;
    let action = s.proc().actions[signal as usize];
    if action[0] <= 1 || s.blocked >> (signal - 1) & 1 != 0 {
        return false;
    }
    let mut info = [0u8; 128];
    info[0..4].copy_from_slice(&(signal as u32).to_le_bytes());
    info[4..8].copy_from_slice(&datum.to_le_bytes());
    // SYS_SECCOMP.
    info[8..12].copy_from_slice(&1u32.to_le_bytes());
    info[16..24].copy_from_slice(&c.rip.to_le_bytes());
    info[24..28].copy_from_slice(&(number as u32).to_le_bytes());
    info[28..32].copy_from_slice(&super::seccomp::ARCH_X86_64.to_le_bytes());
    let blocked = s.blocked;
    enter(c, m, s, signal, &info, action, [0, 0, 0], blocked)
}

/// A signal about to be delivered, shown first to the thread's tracer if it has one
/// (R140): the signal to deliver and what to say of it, or none (kept back). A
/// signal the tracer made another is said to be the tracer's own, unless it said
/// what it is.
fn told(c: &mut Cpu, m: &mut Mem, s: &mut Sys, signal: u64, info: &[u8; 128]) -> Option<(u64, [u8; 128])> {
    if !super::trace::traced() {
        return Some((signal, *info));
    }
    let (to, mut said, _) = super::trace::stop(c, m, s, super::trace::SIGNAL, signal as u32, info, u64::MAX);
    if to == 0 {
        return None;
    }
    if to as u64 != signal && said == *info {
        said = [0u8; 128];
        said[0..4].copy_from_slice(&to.to_le_bytes());
    }
    Some((to as u64, said))
}

/// The process ends as `signal` ends one that does nothing about it.
pub fn die_of(signal: i32) -> ! {
    unsafe {
        host_action(signal as u64, libc::SIG_DFL, 0, 0);
        host_mask(libc::SIG_UNBLOCK, 1 << (signal - 1));
        // A traced thread's, marked so that its tracer lets it through (R186).
        #[cfg(target_os = "linux")]
        if super::trace::traced() {
            super::trace::as_the_kernel(signal);
        }
        libc::syscall(libc::SYS_tgkill, libc::getpid(), libc::syscall(libc::SYS_gettid), signal);
    }
    std::process::exit(128 + signal)
}

/// The signal a stop is, for `die_of`.
pub fn signal_of(stop: &Stop) -> i32 {
    match stop {
        Stop::Divide | Stop::Simd(_) | Stop::X87(_) => libc::SIGFPE,
        Stop::Undefined => libc::SIGILL,
        Stop::Breakpoint => libc::SIGTRAP,
        Stop::Fault(f) if f.bus => libc::SIGBUS,
        _ => libc::SIGSEGV,
    }
}
