//! seccomp (R139): what a guest's filters say of each of its system calls.
//!
//! A filter is a program of classic BPF that the kernel runs over a description of
//! the call (its number as x86-64 numbers its calls, the architecture, where the
//! call was made from, its six arguments) before the call is made. To hand the
//! guest's filters to the host's kernel would be to hold r64m's own calls to them,
//! read as arm64's numbers. So r64m keeps the guest's filters itself and runs them
//! over each of the guest's calls, as the kernel does: with the kernel's rules for
//! what a filter may be, and its order among the answers of several.

use std::sync::Arc;

/// One instruction of classic BPF: what it does, where it jumps if true and if
/// false, and its constant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Insn {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

/// A thread's filters, the newest last, and whether it is in the strict mode.
/// Shared with the threads and the processes it makes, which have them too.
#[derive(Clone, Debug, Default)]
pub struct Seccomp {
    pub strict: bool,
    pub filters: Arc<Vec<Arc<Vec<Insn>>>>,
}

pub const RET_KILL_PROCESS: u32 = 0x8000_0000;
pub const RET_KILL_THREAD: u32 = 0;
pub const RET_TRAP: u32 = 0x0003_0000;
pub const RET_ERRNO: u32 = 0x0005_0000;
pub const RET_USER_NOTIF: u32 = 0x7fc0_0000;
pub const RET_TRACE: u32 = 0x7ff0_0000;
pub const RET_LOG: u32 = 0x7ffc_0000;
pub const RET_ALLOW: u32 = 0x7fff_0000;
/// The part of an answer that says which action; the rest is its data.
const ACTION: u32 = 0xffff_0000;
/// The architecture a filter is told of: x86-64's, as the kernel's audit names it.
pub const ARCH_X86_64: u32 = 0xc000_003e;
/// The most instructions a filter may have, and all of a thread's together (each
/// counted with four more, as the kernel counts them).
const MOST: usize = 4096;
const MOST_IN_ALL: usize = 32768;

// The parts of an instruction's code.
const LD: u16 = 0x00;
const LDX: u16 = 0x01;
const ST: u16 = 0x02;
const STX: u16 = 0x03;
const ALU: u16 = 0x04;
const JMP: u16 = 0x05;
const RET: u16 = 0x06;
const MISC: u16 = 0x07;
const W: u16 = 0x00;
const IMM: u16 = 0x00;
const ABS: u16 = 0x20;
const MEM: u16 = 0x60;
const LEN: u16 = 0x80;
const K: u16 = 0x00;
const X: u16 = 0x08;
const A: u16 = 0x10;
const TAX: u16 = 0x00;
const TXA: u16 = 0x80;
const JA: u16 = 0x00;
const JEQ: u16 = 0x10;
const JGT: u16 = 0x20;
const JGE: u16 = 0x30;
const JSET: u16 = 0x40;
const ADD: u16 = 0x00;
const SUB: u16 = 0x10;
const MUL: u16 = 0x20;
const DIV: u16 = 0x30;
const OR: u16 = 0x40;
const AND: u16 = 0x50;
const LSH: u16 = 0x60;
const RSH: u16 = 0x70;
const NEG: u16 = 0x80;
const XOR: u16 = 0xa0;

/// How long what a filter reads is: `struct seccomp_data`.
const DATA: u32 = 64;

impl Seccomp {
    /// Is anything to be looked at for a call?
    pub fn on(&self) -> bool {
        self.strict || !self.filters.is_empty()
    }

    /// What the filters answer for a call: each run, the newest first, and of their
    /// answers the one whose action comes first in the kernel's order (the lower
    /// action as a signed number); of two of one action, the newer's.
    pub fn answer(&self, data: &[u8; 64]) -> u32 {
        let mut answer = RET_ALLOW;
        for filter in self.filters.iter().rev() {
            let this = run(filter, data);
            if ((this & ACTION) as i32) < ((answer & ACTION) as i32) {
                answer = this;
            }
        }
        answer
    }

    /// One more filter, if the thread's may have it.
    pub fn add(&mut self, filter: Vec<Insn>) -> Result<(), u64> {
        let in_all: usize = self.filters.iter().map(|f| f.len() + 4).sum::<usize>() + filter.len() + 4;
        if in_all > MOST_IN_ALL {
            return Err(libc::ENOMEM as u64);
        }
        let mut filters = (*self.filters).clone();
        filters.push(Arc::new(filter));
        self.filters = Arc::new(filters);
        Ok(())
    }

    /// As words for another r64m that a program is started in (`execve`): "s" for
    /// the strict mode; each filter its instructions in hexadecimal, sixteen digits
    /// each, the filters apart by a comma.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn to_text(&self) -> String {
        let mut text = if self.strict { "s".to_string() } else { String::new() };
        for (i, filter) in self.filters.iter().enumerate() {
            if i > 0 || self.strict {
                text.push(',');
            }
            for insn in filter.iter() {
                let word = (insn.code as u64) | (insn.jt as u64) << 16 | (insn.jf as u64) << 24 | (insn.k as u64) << 32;
                text.push_str(&format!("{word:016x}"));
            }
        }
        text
    }

    pub fn from_text(text: &str) -> Option<Seccomp> {
        let mut s = Seccomp::default();
        let mut filters = Vec::new();
        for part in text.split(',').filter(|p| !p.is_empty()) {
            if part == "s" {
                s.strict = true;
                continue;
            }
            if part.len() % 16 != 0 {
                return None;
            }
            let filter = (0..part.len() / 16)
                .map(|i| {
                    let word = u64::from_str_radix(&part[16 * i..16 * i + 16], 16).ok()?;
                    Some(Insn { code: word as u16, jt: (word >> 16) as u8, jf: (word >> 24) as u8, k: (word >> 32) as u32 })
                })
                .collect::<Option<Vec<_>>>()?;
            filters.push(Arc::new(filter));
        }
        s.filters = Arc::new(filters);
        Some(s)
    }
}

/// Is a filter one the kernel takes: of a length it allows, every instruction one
/// a filter of calls may have, every jump within it, the last a return, every word
/// of memory read only where every way to it has written it, every load from what
/// a call is said to be within it and of whole words. (The kernel's own checks:
/// `bpf_check_classic`, `check_load_and_stores`, `seccomp_check_filter`. Each
/// failure is EINVAL.)
pub fn check(filter: &[Insn]) -> bool {
    let len = filter.len();
    if len == 0 || len > MOST {
        return false;
    }
    for (pc, insn) in filter.iter().enumerate() {
        let target = |by: u32| pc + 1 + by as usize;
        let ok = match insn.code {
            c if c == LD | W | ABS => insn.k < DATA && insn.k % 4 == 0,
            c if c == LD | W | LEN || c == LDX | W | LEN => true,
            c if c == LD | IMM || c == LDX | IMM || c == MISC | TAX || c == MISC | TXA => true,
            c if c == LD | MEM || c == LDX | MEM || c == ST || c == STX => insn.k < 16,
            c if c == ALU | DIV | K => insn.k != 0,
            c if c & 0x07 == ALU => matches!(c & !0x07 & !X, ADD | SUB | MUL | DIV | OR | AND | LSH | RSH | XOR) || c == ALU | NEG,
            c if c == JMP | JA => target(insn.k) < len,
            c if c & 0x07 == JMP && matches!(c & 0xf0, JEQ | JGT | JGE | JSET) && c & !0xf8 == JMP => target(insn.jt as u32) < len && target(insn.jf as u32) < len,
            c if c == RET | K || c == RET | A => true,
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    if !matches!(filter[len - 1].code, c if c == RET | K || c == RET | A) {
        return false;
    }
    // A word of memory read must have been written on every way to the read.
    let mut masks = vec![0xffffu16; len];
    let mut valid: u16 = 0;
    for (pc, insn) in filter.iter().enumerate() {
        valid &= masks[pc];
        match insn.code {
            c if c == ST || c == STX => valid |= 1 << insn.k,
            c if c == LD | MEM || c == LDX | MEM => {
                if valid & (1 << insn.k) == 0 {
                    return false;
                }
            }
            c if c == JMP | JA => {
                masks[pc + 1 + insn.k as usize] &= valid;
                valid = 0xffff;
            }
            c if c & 0x07 == JMP => {
                masks[pc + 1 + insn.jt as usize] &= valid;
                masks[pc + 1 + insn.jf as usize] &= valid;
                valid = 0xffff;
            }
            _ => {}
        }
    }
    true
}

/// Runs a filter that `check` has taken over what a call is said to be. A division
/// by an index register that holds nothing ends it with nothing, as the kernel's
/// does, and nothing is the action of ending the thread.
pub fn run(filter: &[Insn], data: &[u8; 64]) -> u32 {
    let (mut a, mut x) = (0u32, 0u32);
    let mut mem = [0u32; 16];
    let mut pc = 0;
    while pc < filter.len() {
        let insn = filter[pc];
        pc += 1;
        let operand = if insn.code & X != 0 { x } else { insn.k };
        match insn.code {
            c if c == LD | W | ABS => {
                let at = insn.k as usize;
                a = u32::from_le_bytes(data[at..at + 4].try_into().expect("four"));
            }
            c if c == LD | W | LEN => a = DATA,
            c if c == LDX | W | LEN => x = DATA,
            c if c == LD | IMM => a = insn.k,
            c if c == LDX | IMM => x = insn.k,
            c if c == LD | MEM => a = mem[insn.k as usize],
            c if c == LDX | MEM => x = mem[insn.k as usize],
            c if c == ST => mem[insn.k as usize] = a,
            c if c == STX => mem[insn.k as usize] = x,
            c if c == MISC | TAX => x = a,
            c if c == MISC | TXA => a = x,
            c if c == ALU | NEG => a = a.wrapping_neg(),
            c if c & 0x07 == ALU => {
                a = match c & 0xf0 {
                    ADD => a.wrapping_add(operand),
                    SUB => a.wrapping_sub(operand),
                    MUL => a.wrapping_mul(operand),
                    DIV if operand == 0 => return 0,
                    DIV => a / operand,
                    OR => a | operand,
                    AND => a & operand,
                    LSH => a.wrapping_shl(operand & 31),
                    RSH => a.wrapping_shr(operand & 31),
                    _ => a ^ operand,
                }
            }
            c if c == JMP | JA => pc += insn.k as usize,
            c if c & 0x07 == JMP => {
                let taken = match c & 0xf0 {
                    JEQ => a == operand,
                    JGT => a > operand,
                    JGE => a >= operand,
                    _ => a & operand != 0,
                };
                pc += if taken { insn.jt } else { insn.jf } as usize;
            }
            c if c == RET | K => return insn.k,
            c if c == RET | A => return a,
            _ => return 0,
        }
    }
    0
}

/// What a call is said to be, as the kernel lays it out for a filter (`struct
/// seccomp_data`): its number, the architecture, where the call was made from (the
/// instruction after it), its six arguments.
pub fn data(number: u64, from: u64, args: [u64; 6]) -> [u8; 64] {
    let mut d = [0u8; 64];
    d[0..4].copy_from_slice(&(number as u32).to_le_bytes());
    d[4..8].copy_from_slice(&ARCH_X86_64.to_le_bytes());
    d[8..16].copy_from_slice(&from.to_le_bytes());
    for (i, arg) in args.iter().enumerate() {
        d[16 + 8 * i..24 + 8 * i].copy_from_slice(&arg.to_le_bytes());
    }
    d
}

/// The actions there are (`SECCOMP_GET_ACTION_AVAIL`).
pub fn known(action: u32) -> bool {
    matches!(action, RET_KILL_PROCESS | RET_KILL_THREAD | RET_TRAP | RET_ERRNO | RET_USER_NOTIF | RET_TRACE | RET_LOG | RET_ALLOW)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stmt(code: u16, k: u32) -> Insn {
        Insn { code, jt: 0, jf: 0, k }
    }
    fn jump(code: u16, k: u32, jt: u8, jf: u8) -> Insn {
        Insn { code, jt, jf, k }
    }

    #[test]
    fn a_filter_of_one_call() {
        let f = vec![stmt(LD | W | ABS, 0), jump(JMP | JEQ | K, 110, 0, 1), stmt(RET | K, RET_ERRNO | 77), stmt(RET | K, RET_ALLOW)];
        assert!(check(&f));
        assert_eq!(run(&f, &data(110, 0, [0; 6])), RET_ERRNO | 77);
        assert_eq!(run(&f, &data(39, 0, [0; 6])), RET_ALLOW);
        let s = Seccomp { strict: false, filters: Arc::new(vec![Arc::new(f.clone())]) };
        let again = Seccomp::from_text(&s.to_text()).unwrap();
        assert_eq!(*again.filters[0], f);
    }

    #[test]
    fn what_the_kernel_refuses() {
        assert!(!check(&[]));
        assert!(!check(&[jump(JMP | JA, 5, 0, 0), stmt(RET | K, 0)]));
        assert!(!check(&[stmt(LD | W | ABS, 0)]));
        assert!(!check(&[stmt(LD | 0x08 | ABS, 0), stmt(RET | K, 0)]));
        assert!(!check(&[stmt(LD | W | ABS, 64), stmt(RET | K, 0)]));
        assert!(!check(&[stmt(LD | W | ABS, 2), stmt(RET | K, 0)]));
        assert!(!check(&[stmt(ALU | DIV | K, 0), stmt(RET | K, 0)]));
        assert!(!check(&[stmt(LD | MEM, 16), stmt(RET | K, 0)]));
        // The remainder (classic BPF has it; a filter of calls may not).
        assert!(!check(&[stmt(ALU | 0x90 | K, 7), stmt(RET | K, 0)]));
        // A word of memory read where it was not written on one way to it.
        assert!(!check(&[jump(JMP | JEQ | K, 1, 0, 1), stmt(ST, 0), stmt(LD | MEM, 0), stmt(RET | A, 0)]));
        assert!(check(&[stmt(ST, 0), jump(JMP | JEQ | K, 1, 0, 1), stmt(ST, 1), stmt(LD | MEM, 0), stmt(RET | A, 0)]));
    }

    #[test]
    fn the_order_of_answers() {
        let errno = |n| Arc::new(vec![stmt(RET | K, RET_ERRNO | n)]);
        let trap = Arc::new(vec![stmt(RET | K, RET_TRAP)]);
        let s = Seccomp { strict: false, filters: Arc::new(vec![errno(5), errno(9)]) };
        assert_eq!(s.answer(&data(110, 0, [0; 6])), RET_ERRNO | 9);
        let s = Seccomp { strict: false, filters: Arc::new(vec![trap, errno(11)]) };
        assert_eq!(s.answer(&data(110, 0, [0; 6])) & ACTION, RET_TRAP);
        let kill = Arc::new(vec![stmt(RET | K, RET_KILL_PROCESS)]);
        let s = Seccomp { strict: false, filters: Arc::new(vec![errno(1), kill]) };
        assert_eq!(s.answer(&data(0, 0, [0; 6])), RET_KILL_PROCESS);
    }
}
